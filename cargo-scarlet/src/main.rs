mod app;
mod cache;
mod composition;
mod image;
mod inputs;
mod kernel;
mod kernel_external;
mod link_features;
mod metadata;
mod model;
mod source;
mod users;

use composition::*;
use image::*;
use kernel::*;
use metadata::*;
use model::*;
use source::*;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Parser, Debug)]
#[command(name = "cargo-scarlet")]
#[command(bin_name = "cargo-scarlet")]
#[command(about = "Prototype Scarlet build system generator")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Build kernels from read-only inputs in a separate writable directory.
    Kernel {
        #[command(subcommand)]
        command: kernel_external::KernelCommands,
    },
    /// Resolve artifact inputs without building packages or images.
    Resolve {
        #[command(flatten)]
        args: ArtifactArgs,
        #[arg(long)]
        output: PathBuf,
    },
    /// Compose prebuilt inputs; never build packages, fetch during composition, or run hooks.
    Compose {
        #[command(flatten)]
        args: ArtifactArgs,
    },
    App {
        #[command(subcommand)]
        command: app::AppCommands,
    },
    Build {
        #[arg(long)]
        project: Option<PathBuf>,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        release: bool,
        /// Build a loadable Scarlet module (.lsm) instead of a project.
        #[arg(long = "lsm", value_name = "PATH")]
        module: Option<PathBuf>,
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long)]
        locked: bool,
    },
    Check {
        #[arg(long)]
        project: PathBuf,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        release: bool,
    },
    Clippy {
        #[arg(long)]
        project: PathBuf,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        release: bool,
        #[arg(last = true)]
        extra_args: Vec<String>,
    },
    Run {
        #[arg(long)]
        project: PathBuf,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        release: bool,
        #[arg(long)]
        no_image: bool,
        #[arg(long)]
        locked: bool,
        #[arg(last = true)]
        extra_args: Vec<String>,
    },
    Image {
        #[arg(long)]
        project: PathBuf,
        /// Build only this image and its dependencies (can be repeated).
        #[arg(long = "image", value_name = "NAME")]
        images: Vec<String>,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        release: bool,
        #[arg(long)]
        kernel_elf: Option<PathBuf>,
        #[arg(long)]
        no_build: bool,
        #[arg(long)]
        locked: bool,
    },
    New {
        /// Scaffold a loadable Scarlet module (LSM).
        #[arg(long = "lsm", value_name = "NAME")]
        module: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        kernel_path: Option<PathBuf>,
        #[arg(long)]
        kernel_rev: Option<String>,
        #[arg(long)]
        target: Option<String>,
    },
    Update {
        #[arg(long)]
        project: PathBuf,
    },
    /// Inspect and prune project-local caches.
    Cache {
        #[arg(long, global = true, default_value = ".")]
        project: PathBuf,
        #[command(subcommand)]
        command: CacheCommands,
    },
    /// Remove the entire .scarlet directory, including images and guest data.
    Clean {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        /// Show the directory and size without deleting anything.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(clap::Args, Debug)]
struct ArtifactArgs {
    #[arg(long)]
    project: PathBuf,
    /// Writable directory separate from the source project.
    #[arg(long)]
    work_dir: PathBuf,
    #[arg(long)]
    target: Option<String>,
    #[arg(long = "image")]
    images: Vec<String>,
    /// Versioned JSON mapping source identities to materialized local inputs.
    #[arg(long)]
    inputs: Option<PathBuf>,
    /// Supply an external input as IDENTITY=ABSOLUTE_PATH (repeatable).
    #[arg(long = "bind", conflicts_with = "frozen")]
    bindings: Vec<String>,
    #[arg(long)]
    no_fetch: bool,
    /// Require every consumed input in --inputs and leave locks unchanged.
    #[arg(long, requires = "inputs")]
    frozen: bool,
    #[arg(long)]
    kernel_elf: Option<PathBuf>,
    #[arg(long)]
    limine_efi: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
enum CacheCommands {
    /// List .scarlet usage by size, purpose and last use (or estimated mtime).
    List,
    /// Remove isolated Cargo target caches; retain source inputs and images.
    #[command(group(clap::ArgGroup::new("policy").required(true).multiple(true).args(["max_age", "max_size"])))]
    Prune {
        /// Remove target caches unused for more than this many days.
        #[arg(long, value_name = "DAYS")]
        max_age: Option<u64>,
        /// Limit combined isolated target caches, evicting oldest first (e.g. 20GiB).
        #[arg(long, value_name = "SIZE", value_parser = cache::parse_size)]
        max_size: Option<u64>,
        /// Show the deletion plan without deleting anything.
        #[arg(long)]
        dry_run: bool,
    },
}

fn package_lock_to_layer(lock: PackageLock) -> LayerLock {
    match lock.kind.as_str() {
        "script" => LayerLock::Script {
            source: lock.source,
            to: lock.to,
            output: lock.output,
            hash: lock.hash,
        },
        _ => LayerLock::Cargo {
            source: lock.source,
            git: lock.git,
            git_ref: lock.git_ref,
            resolved_rev: lock.resolved_rev,
            package: lock.package,
            bin: lock.bin,
            lib: lock.lib,
            subdir: lock.subdir,
            features: lock.features,
            default_features: lock.default_features,
            to: lock.to,
            hash: lock.hash,
        },
    }
}

fn package_git_url(pkg: &ResolvedPackage) -> Option<String> {
    pkg.source
        .as_ref()
        .and_then(|source| source.git_url())
        .map(str::to_string)
}

fn package_git_ref(pkg: &ResolvedPackage) -> Option<String> {
    pkg.source.as_ref().and_then(PackageSource::git_ref)
}

fn package_output_lock_path(
    project: &Path,
    pkg: &ResolvedPackage,
) -> Result<Option<String>, String> {
    pkg.output
        .as_ref()
        .map(|output| pathdiff(output, project).map(|path| path.to_string_lossy().to_string()))
        .transpose()
}

fn package_lock_matches_input(
    project: &Path,
    lock: &PackageLock,
    pkg: &ResolvedPackage,
) -> Result<bool, String> {
    if lock.kind != pkg.kind.as_deref().unwrap_or("") {
        return Ok(false);
    }
    if lock.package != pkg.package_name {
        return Ok(false);
    }
    if lock.bin != pkg.bin || lock.lib != pkg.lib {
        return Ok(false);
    }
    if lock.subdir != pkg.subdir {
        return Ok(false);
    }
    if lock.features != pkg.features {
        return Ok(false);
    }
    if lock.default_features != pkg.default_features {
        return Ok(false);
    }
    if lock.to != pkg.to {
        return Ok(false);
    }
    if lock.output != package_output_lock_path(project, pkg)? {
        return Ok(false);
    }

    if let Some(git) = package_git_url(pkg) {
        return Ok(
            lock.git.as_deref() == Some(git.as_str()) && lock.git_ref == package_git_ref(pkg)
        );
    }

    Ok(lock.source == package_lock_source(project, pkg)?)
}

fn copy_lock_matches_input(lock: &FileLock, file: &ResolvedFile) -> bool {
    match &file.source {
        FileSource::Url(url) => {
            lock.source == *url && lock.to == file.to && lock.template == file.template
        }
        FileSource::Local(_) => false,
    }
}

fn archive_lock_matches_input(lock: &LayerLock, archive: &ResolvedArchive) -> bool {
    let LayerLock::Archive {
        source,
        to,
        format,
        strip_components,
        hash,
    } = lock
    else {
        return false;
    };
    let LockPackageSource::Structured(StructuredPackageSource::Archive { url, sha256 }) = source
    else {
        return false;
    };

    url == &archive.url
        && to == &archive.to
        && format == &archive.format
        && strip_components == &archive.strip_components
        && normalize_sha256(sha256).ok().as_deref() == Some(archive.sha256.as_str())
        && normalize_sha256(hash).ok().as_deref() == Some(archive.sha256.as_str())
}

fn archive_lock_matches_destination(lock: &LayerLock, to: &str) -> bool {
    matches!(lock, LayerLock::Archive { to: lock_to, .. } if lock_to == to)
}

fn validate_locked_archive_layers(
    expanded: &ExpandedManifest,
    existing_lock: &ImageLock,
) -> Result<(), String> {
    for (section_name, section) in &expanded.sections {
        let section_lock = existing_lock.sections.get(section_name);
        for layer in &section.layers {
            if let ResolvedLayer::App { source, to } = layer {
                let relative_source = pathdiff(source, &expanded.project_dir)?
                    .to_string_lossy()
                    .to_string();
                let matches = section_lock.is_some_and(|section| section.layers.iter().any(|lock| {
                    matches!(lock, LayerLock::App { source: locked_source, to: locked_to, .. } if locked_source == &relative_source && locked_to == to)
                }));
                if !matches {
                    return Err(format!(
                        "--locked: app layer {} in section {section_name} differs or is missing from scarlet.lock; run `cargo scarlet update`",
                        source.display()
                    ));
                }
            }
        }
        for archive in section.layers.iter().filter_map(|layer| match layer {
            ResolvedLayer::Archive(archive) => Some(archive),
            _ => None,
        }) {
            let locks = section_lock
                .map(|lock| lock.layers.as_slice())
                .unwrap_or(&[]);
            let has_destination = locks
                .iter()
                .any(|lock| archive_lock_matches_destination(lock, &archive.to));
            let has_identity = locks.iter().any(|lock| {
                matches!(
                    lock,
                    LayerLock::Archive {
                        source: LockPackageSource::Structured(StructuredPackageSource::Archive { url, .. }),
                        to,
                        ..
                    } if url == &archive.url && to == &archive.to
                )
            });

            if !has_identity {
                let state = if has_destination {
                    "differs"
                } else {
                    "is missing"
                };
                return Err(format!(
                    "--locked: archive layer {} in section {} {state} from scarlet.lock; run `cargo scarlet update`",
                    archive.url, section_name
                ));
            }
            if !locks
                .iter()
                .any(|lock| archive_lock_matches_input(lock, archive))
            {
                return Err(format!(
                    "--locked: archive layer {} in section {} differs from scarlet.lock; run `cargo scarlet update`",
                    archive.url, section_name
                ));
            }
        }
    }
    Ok(())
}

fn package_input_lock(
    project: &Path,
    pkg: &ResolvedPackage,
    hash: String,
) -> Result<PackageLock, String> {
    let git = package_git_url(pkg);
    let source = match (&git, &pkg.resolved_rev) {
        (Some(url), Some(rev)) => Some(LockPackageSource::git(url.clone(), rev.clone())),
        _ => package_lock_source(project, pkg)?,
    };
    Ok(PackageLock {
        kind: pkg.kind.clone().unwrap_or_default(),
        source,
        git,
        git_ref: package_git_ref(pkg),
        resolved_rev: pkg.resolved_rev.clone(),
        package: pkg.package_name.clone(),
        bin: pkg.bin.clone(),
        lib: pkg.lib.clone(),
        subdir: pkg.subdir.clone(),
        features: pkg.features.clone(),
        default_features: pkg.default_features,
        to: pkg.to.clone(),
        output: package_output_lock_path(project, pkg)?,
        hash,
    })
}

fn find_package_lock_for_input(
    project: &Path,
    section_lock: &SectionLock,
    pkg: &ResolvedPackage,
) -> Result<Option<PackageLock>, String> {
    if let Some(lock) = section_lock
        .package_locks()
        .find(|lock| package_lock_matches_input(project, lock, pkg).unwrap_or(false))
    {
        return Ok(Some(lock));
    }

    let source = package_lock_source(project, pkg)?;
    Ok(section_lock.package_locks().find(|lock| {
        lock.kind == pkg.kind.as_deref().unwrap_or("")
            && lock.source == source
            && lock.bin == pkg.bin
            && lock.lib == pkg.lib
            && lock.subdir == pkg.subdir
            && lock.features == pkg.features
            && lock.default_features == pkg.default_features
            && lock.git == package_git_url(pkg)
    }))
}

fn resolve_path(base: &Path, relative: &str) -> PathBuf {
    let path = Path::new(relative);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn manifest_bsp_config<'a>(
    manifest: &'a ScarletManifest,
    project_dir: &Path,
) -> Result<BspConfig<'a>, String> {
    if let Some(bsp) = &manifest.bsp {
        let root = resolve_path(project_dir, &bsp.path);
        let build_target = read_bsp_build_target(&root)?;
        return Ok(BspConfig {
            root,
            package: &bsp.package,
            kernel_source: &bsp.kernel.source,
            kernel_features: bsp.kernel.features.enabled(),
            disabled_kernel_features: bsp.kernel.features.disabled(),
            build_target,
        });
    }

    let kernel = manifest
        .kernel
        .as_ref()
        .ok_or("scarlet.toml must contain [bsp] or legacy [kernel]")?;
    Ok(BspConfig {
        root: project_dir.to_path_buf(),
        package: &kernel.package,
        kernel_source: &kernel.source,
        kernel_features: enabled_feature_names(&kernel.features),
        disabled_kernel_features: disabled_feature_names(&kernel.features),
        build_target: kernel.target_json.clone(),
    })
}

fn read_bsp_build_target(bsp_root: &Path) -> Result<String, String> {
    let config_path = bsp_root.join(".cargo/config.toml");
    let config = fs::read_to_string(&config_path)
        .map_err(|e| format!("failed to read {}: {e}", config_path.display()))?;
    let value: toml::Value = toml::from_str(&config)
        .map_err(|e| format!("failed to parse {}: {e}", config_path.display()))?;
    value
        .get("build")
        .and_then(|build| build.get("target"))
        .and_then(toml::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("{} must define [build].target", config_path.display()))
}

fn enabled_feature_names(features: &BTreeMap<String, bool>) -> Vec<String> {
    features
        .iter()
        .filter(|(_, enabled)| **enabled)
        .map(|(feature, _)| feature.clone())
        .collect()
}

fn disabled_feature_names(features: &BTreeMap<String, bool>) -> Vec<String> {
    features
        .iter()
        .filter(|(_, enabled)| !**enabled)
        .map(|(feature, _)| feature.clone())
        .collect()
}

fn target_triple_from_build_target(build_target: &str) -> Result<String, String> {
    let path = Path::new(build_target);
    let name = if path.extension().is_some_and(|ext| ext == "json") {
        path.file_stem()
    } else {
        path.file_name()
    };
    name.ok_or_else(|| format!("target has no name: {build_target}"))
        .map(|stem| stem.to_string_lossy().to_string())
}

fn build_target_arg(bsp_root: &Path, build_target: &str) -> String {
    let path = Path::new(build_target);
    let relative_path = !path.is_absolute()
        && (path.extension().is_some_and(|ext| ext == "json") || path.components().count() > 1);
    if relative_path {
        bsp_root.join(path).display().to_string()
    } else {
        build_target.to_string()
    }
}

fn project_cargo_target_dir(project: &Path) -> PathBuf {
    project.join(".scarlet/cache/target")
}

fn project_cargo_home(project: &Path) -> PathBuf {
    project.join(".scarlet/cache/cargo-home")
}

fn project_cargo_command(project: &Path) -> Command {
    let mut command = Command::new("cargo");
    command.env("CARGO_HOME", project_cargo_home(project));
    command
}

fn userspace_cargo_config(project: &Path) -> Result<Option<PathBuf>, String> {
    // Standalone app recipes have no project manifest; use their Cargo config.
    if !project.join("scarlet.toml").is_file() {
        return Ok(None);
    }
    let manifest = load_manifest(project)?;
    let Some(path) = manifest.userspace.cargo_config else {
        return Ok(None);
    };
    let config = resolve_path(project, &path);
    if !config.is_file() {
        return Err(format!(
            "userspace Cargo config does not exist: {}",
            config.display()
        ));
    }
    fs::canonicalize(&config)
        .map(Some)
        .map_err(|e| format!("failed to resolve {}: {e}", config.display()))
}

fn package_cargo_target_dir(project: &Path, package_root: &Path) -> PathBuf {
    let package_root =
        fs::canonicalize(package_root).unwrap_or_else(|_| package_root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(package_root.to_string_lossy().as_bytes());
    let identity = hex::encode(hasher.finalize());
    project_cargo_target_dir(project).join(&identity[..16])
}

fn select_manifest_images(
    images: &mut BTreeMap<String, ManifestImageSection>,
    selected: &[String],
) -> Result<(), String> {
    if selected.is_empty() {
        return Ok(());
    }

    let mut included = BTreeSet::new();
    let mut pending = selected.to_vec();
    while let Some(name) = pending.pop() {
        if !included.insert(name.clone()) {
            continue;
        }
        let section = images
            .get(&name)
            .ok_or_else(|| format!("unknown image '{name}'"))?;
        for dependency in &section.deps {
            if !images.contains_key(dependency) {
                return Err(format!(
                    "image '{name}' depends on unknown image '{dependency}'"
                ));
            }
            pending.push(dependency.clone());
        }
    }

    images.retain(|name, _| included.contains(name));
    topo_sort_images(images)?;
    Ok(())
}

fn expand_manifest_for_images(
    project_dir: &Path,
    selected: &[String],
) -> Result<ExpandedManifest, String> {
    let mut manifest = load_manifest(project_dir)?;
    // Select before expanding bundles: unrelated images may refer to optional
    // external projects that are not available for this build.
    select_manifest_images(&mut manifest.images, selected)?;
    let bsp = manifest_bsp_config(&manifest, project_dir)?;
    let target_triple = target_triple_from_build_target(&bsp.build_target)?;
    let raw_arch = target_triple.split('-').next().unwrap_or("unknown");
    let arch = match raw_arch {
        v if v.starts_with("riscv32") => "riscv32".to_string(),
        v if v.starts_with("riscv64") => "riscv64".to_string(),
        other => other.to_string(),
    };
    let project = manifest.project.name.clone();

    let ctx = TemplateContext {
        arch,
        target_triple,
        project,
    };

    let mut sections = BTreeMap::new();
    let images_ref = &manifest.images;
    for (name, section) in images_ref {
        sections.insert(
            name.clone(),
            resolve_section(section, project_dir, &ctx, images_ref)?,
        );
    }

    Ok(ExpandedManifest {
        project_dir: project_dir.to_path_buf(),
        manifest,
        sections,
    })
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut hasher = Sha256::new();
    let mut f = fs::File::open(path)
        .map_err(|e| format!("failed to open {} for hashing: {e}", path.display()))?;
    let mut buf = [0u8; 8192];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

fn normalize_sha256(input: &str) -> Result<String, String> {
    let hex = input.strip_prefix("sha256:").unwrap_or(input);
    if hex.len() != 64 {
        return Err(format!(
            "invalid SHA-256 '{input}': expected 64 hexadecimal characters"
        ));
    }
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid SHA-256 '{input}': expected only hexadecimal characters"
        ));
    }
    Ok(format!("sha256:{}", hex.to_ascii_lowercase()))
}

fn sha256_dir(dir: &Path) -> Result<String, String> {
    let mut hasher = Sha256::new();
    sha256_dir_recursive(dir, &mut hasher)?;
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

fn load_lock(project_dir: &Path) -> ImageLock {
    let lock_path = project_dir.join("scarlet.lock");
    let text = match fs::read_to_string(&lock_path) {
        Ok(t) => t,
        Err(_) => return ImageLock::default(),
    };
    let image_lock: ImageLock = match toml::from_str(&text) {
        Ok(v) => v,
        Err(_) => return ImageLock::default(),
    };
    image_lock
}

fn save_lock(project_dir: &Path, lock: &ImageLock) -> Result<(), String> {
    let lock_path = project_dir.join("scarlet.lock");
    let mut text = String::from("# Generated by cargo-scarlet — do not edit\n\n");
    let lock_toml =
        toml::to_string_pretty(lock).map_err(|e| format!("failed to serialize lock: {e}"))?;
    text.push_str(&lock_toml);
    fs::write(&lock_path, &text)
        .map_err(|e| format!("failed to write {}: {e}", lock_path.display()))?;
    eprintln!("cargo-scarlet: wrote {}", lock_path.display());
    Ok(())
}

fn sha256_dir_recursive(dir: &Path, hasher: &mut Sha256) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| format!("failed to read_dir {}: {e}", dir.display()))?
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        if path.is_symlink() {
            let target = fs::read_link(&path)
                .map_err(|e| format!("failed to read symlink {}: {e}", path.display()))?;
            hasher.update(
                format!("sym:{}:{}\n", entry.file_name().display(), target.display()).as_bytes(),
            );
        } else if path.is_dir() {
            hasher.update(format!("dir:{}\n", entry.file_name().display()).as_bytes());
            sha256_dir_recursive(&path, hasher)?;
        } else {
            let mut f = fs::File::open(&path)
                .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
            let mut content = Vec::new();
            f.read_to_end(&mut content)
                .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
            let file_hash = format!("{:x}", sha2::Sha256::digest(&content));
            hasher
                .update(format!("file:{}:{}\n", entry.file_name().display(), file_hash).as_bytes());
        }
    }
    Ok(())
}

fn cmd_update(project: &Path) -> Result<(), String> {
    let mut expanded = generate_from_manifest(project)?;
    let bsp = manifest_bsp_config(&expanded.manifest, project)?;
    refresh_bsp_lock(project, &bsp.root)?;
    let git_cache_dir = project.join(".scarlet/cache/git");
    let file_cache_dir = project.join(".scarlet/cache/files");
    let mut lock = load_lock(project);

    for section in expanded.sections.values_mut() {
        for pkg in section.packages_mut() {
            if let Some(ref src) = pkg.source
                && src.is_git()
            {
                let (checkout, rev) = resolve_git_source(src, &git_cache_dir, None)?;
                pkg.local_source = Some(checkout);
                pkg.resolved_rev = Some(rev.clone());
            }
        }
    }

    for (section_name, section) in &expanded.sections {
        let section_lock = lock
            .sections
            .entry(section_name.clone())
            .or_insert_with(|| SectionLock {
                hash: String::new(),
                layers: Vec::new(),
                files: Vec::new(),
                packages: Vec::new(),
            });

        let previous_section_lock = section_lock.clone();
        let mut layers = Vec::new();
        for layer in &section.layers {
            match layer {
                ResolvedLayer::Copy(file) => {
                    if let FileSource::Url(url) = &file.source {
                        eprintln!("cargo-scarlet: fetching {}", url);
                        let previous_hash = previous_section_lock
                            .copy_locks()
                            .find(|lock| copy_lock_matches_input(lock, file))
                            .or_else(|| {
                                previous_section_lock
                                    .copy_locks()
                                    .find(|lock| lock.source == *url)
                            })
                            .map(|lock| lock.hash);
                        let (_, hash) =
                            fetch_url_cached(url, &file_cache_dir, previous_hash.as_deref())?;
                        layers.push(LayerLock::Copy {
                            source: url.clone(),
                            to: file.to.clone(),
                            template: file.template,
                            hash,
                        });
                    }
                }
                ResolvedLayer::Archive(archive) => {
                    fetch_archive_by_sha256(&archive.url, &archive.sha256, &file_cache_dir)?;
                    layers.push(LayerLock::Archive {
                        source: LockPackageSource::archive(
                            archive.url.clone(),
                            archive.sha256.clone(),
                        ),
                        to: archive.to.clone(),
                        format: archive.format.clone(),
                        strip_components: archive.strip_components,
                        hash: archive.sha256.clone(),
                    });
                }
                ResolvedLayer::Package(pkg) => {
                    let previous_hash =
                        find_package_lock_for_input(project, &previous_section_lock, pkg)?
                            .map(|lock| lock.hash)
                            .unwrap_or_default();
                    layers.push(package_lock_to_layer(package_input_lock(
                        project,
                        pkg,
                        previous_hash,
                    )?));
                }
                ResolvedLayer::App { source, to } => {
                    layers.push(LayerLock::App {
                        source: pathdiff(source, project)?.to_string_lossy().to_string(),
                        to: to.clone(),
                        hash: String::new(),
                    });
                }
                ResolvedLayer::Image { .. } => {}
            }
        }
        section_lock.layers = layers;
    }

    let section_names: Vec<String> = expanded.sections.keys().cloned().collect();
    lock.sections.retain(|name, _| section_names.contains(name));

    save_lock(project, &lock)?;
    eprintln!("cargo-scarlet: lock updated");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("cargo-scarlet: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let cli = Cli::parse_from(normalized_args());
    // Keep the guard alive through all child processes, including the runner.
    // LSMs have their own Cargo output and do not use the project .scarlet tree.
    let project = match &cli.command {
        Commands::Build {
            project,
            module: None,
            ..
        } => project.as_deref(),
        Commands::Check { project, .. }
        | Commands::Clippy { project, .. }
        | Commands::Run { project, .. }
        | Commands::Image { project, .. }
        | Commands::Update { project }
        | Commands::Cache { project, .. }
        | Commands::Clean { project, .. } => Some(project.as_path()),
        _ => None,
    };
    let _project_lock = project
        .map(|path| {
            let project = normalize_project_path(path)?;
            cache::validate_project(&project)?;
            if matches!(
                &cli.command,
                Commands::Clean { .. }
                    | Commands::Cache {
                        command: CacheCommands::Prune { .. },
                        ..
                    }
            ) {
                cache::ProjectLock::maintenance(&project)
            } else {
                cache::ProjectLock::activity(&project)
            }
        })
        .transpose()?;
    match cli.command {
        Commands::Kernel { command } => kernel_external::run(command),
        Commands::Resolve { args, output } => artifact_operation(args, Some(output)),
        Commands::Compose { args } => artifact_operation(args, None),
        Commands::App { command } => app::run(command),
        Commands::Check {
            project,
            target,
            release,
        } => {
            let project = normalize_project_path(&project)?;
            let expanded = generate_from_manifest(&project)?;
            cargo_build_manifest(
                &project,
                &expanded,
                target.as_deref(),
                release,
                "check",
                &[],
                false,
            )
            .map(|_| ())
        }
        Commands::Build {
            project,
            target,
            release,
            module,
            output,
            locked,
        } => {
            if let Some(module_path) = module {
                build_loadable_module(&module_path, target.as_deref(), output.as_deref(), release)?;
                Ok(())
            } else {
                let project = project.ok_or("--project is required when not using --lsm")?;
                let project = normalize_project_path(&project)?;
                let mut expanded = generate_from_manifest(&project)?;
                build_kernel(&project, &mut expanded, target.as_deref(), release, locked)
            }
        }
        Commands::Clippy {
            project,
            target,
            release,
            extra_args,
        } => {
            let project = normalize_project_path(&project)?;
            let expanded = generate_from_manifest(&project)?;
            cargo_build_manifest(
                &project,
                &expanded,
                target.as_deref(),
                release,
                "clippy",
                &extra_args,
                false,
            )
            .map(|_| ())
        }
        Commands::Run {
            project,
            target,
            release,
            no_image,
            locked,
            extra_args,
        } => {
            let project = normalize_project_path(&project)?;
            let expanded = generate_from_manifest(&project)?;
            if !no_image {
                build_manifest_image(&project, target, release, None, false, locked, &[])?;
            }

            match &expanded.manifest.runner {
                Some(runner) => {
                    let runner_path = if Path::new(&runner.command).is_absolute() {
                        PathBuf::from(&runner.command)
                    } else {
                        project.join(&runner.command)
                    };

                    let mut cmd = Command::new(&runner_path);
                    cmd.current_dir(&project);
                    if release {
                        cmd.env("SCARLET_RELEASE", "1");
                    }
                    cmd.args(&extra_args);

                    let status = cmd
                        .status()
                        .map_err(|e| format!("failed to run runner: {e}"))?;

                    if status.success() {
                        Ok(())
                    } else {
                        Err("runner exited with non-zero status".to_string())
                    }
                }
                None => {
                    Err("no [runner] defined in scarlet.toml; running is not supported for this project".to_string())
                }
            }
        }
        Commands::Image {
            project,
            images,
            target,
            release,
            kernel_elf,
            no_build,
            locked,
        } => {
            let project = normalize_project_path(&project)?;
            build_manifest_image(
                &project, target, release, kernel_elf, no_build, locked, &images,
            )
        }
        Commands::New {
            module,
            project,
            kernel_path,
            kernel_rev,
            target,
        } => new_scaffold(
            module,
            project,
            kernel_path.as_deref(),
            kernel_rev.as_deref(),
            target.as_deref(),
        ),
        Commands::Update { project } => {
            let project = normalize_project_path(&project)?;
            cmd_update(&project)
        }
        Commands::Cache { project, command } => {
            let project = normalize_project_path(&project)?;
            match command {
                CacheCommands::List => cache::list(&project),
                CacheCommands::Prune {
                    max_age,
                    max_size,
                    dry_run,
                } => cache::prune(&project, max_age, max_size, dry_run),
            }
        }
        Commands::Clean { project, dry_run } => {
            let project = normalize_project_path(&project)?;
            cache::clean(&project, dry_run)
        }
    }
}

fn artifact_operation(args: ArtifactArgs, output: Option<PathBuf>) -> Result<(), String> {
    let project = fs::canonicalize(&args.project)
        .map_err(|e| format!("resolve project {}: {e}", args.project.display()))?;
    let work = inputs::writable_path(&args.work_dir)?;
    if work.starts_with(&project) || project.starts_with(&work) {
        return Err("--work-dir must not overlap the source project".into());
    }
    fs::create_dir_all(&work)
        .map_err(|e| format!("create work directory {}: {e}", work.display()))?;
    // Writable staging has one owner even though source projects are read-only.
    let _guard = cache::ProjectLock::maintenance(&work)
        .map_err(|e| format!("lock work directory {}: {e}", work.display()))?;
    let mut supplied = inputs::read(args.inputs.as_deref())?;
    for binding in &args.bindings {
        let (identity, path) = binding
            .rsplit_once('=')
            .ok_or("--bind requires IDENTITY=ABSOLUTE_PATH")?;
        let path = PathBuf::from(path);
        if identity.is_empty() || !path.is_absolute() {
            return Err("--bind requires a nonempty identity and absolute path".into());
        }
        let path = fs::canonicalize(&path)
            .map_err(|e| format!("resolve binding {}: {e}", path.display()))?;
        let revision = if identity.starts_with("git:") {
            Some(identity.rsplit_once("#rev:").map(|(_, rev)| rev)
                .filter(|rev| is_full_git_commit_id(rev))
                .ok_or("Git --bind requires #rev:<full-commit>; use --inputs for branch/tag bindings")?.to_string())
        } else {
            None
        };
        supplied.inputs.insert(
            identity.into(),
            inputs::Input {
                sha256: inputs::digest(&path)?,
                path,
                revision,
            },
        );
    }
    let mut resolver =
        inputs::Resolver::new(supplied, &work, args.no_fetch || args.frozen, args.frozen);
    let kernel = args
        .kernel_elf
        .as_ref()
        .map(|p| resolver.file(&p.display().to_string(), &project))
        .transpose()?
        .unwrap_or_default();
    let artifacts = resolver
        .resolve(
            &project,
            args.target.as_deref(),
            &args.images,
            args.limine_efi.as_deref(),
        )
        .map_err(|e| format!("resolve artifact inputs: {e}"))?;
    artifacts.validate(&artifacts.expanded, &work, &kernel)?;
    if let Some(output) = output {
        let output = inputs::writable_path(&output)?;
        if args.frozen
            && args
                .inputs
                .as_ref()
                .is_some_and(|p| inputs::writable_path(p).ok().as_ref() == Some(&output))
        {
            return Err("--frozen cannot overwrite its input bindings".into());
        }
        if output.starts_with(&project) {
            return Err("resolved inputs output must be outside the source project".into());
        }
        if artifacts.bindings.inputs.values().any(|input| {
            output == input.path || (input.path.is_dir() && output.starts_with(&input.path))
        }) {
            return Err("resolved inputs output overlaps an input".into());
        }
        fs::write(
            &output,
            serde_json::to_vec_pretty(&artifacts.bindings).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("write resolved inputs {}: {e}", output.display()))
    } else {
        compose_images(
            &work,
            &artifacts.expanded,
            ImageComposition {
                target_triple: artifacts.target.clone(),
                release: false,
                kernel_elf: kernel,
                existing_lock: load_lock(&work),
                selected: !args.images.is_empty(),
                artifacts: Some(&artifacts),
            },
        )
    }
}

fn run_post_image_hook(
    project: &Path,
    hook: Option<&ManifestHook>,
    target_triple: &str,
    profile: &str,
) -> Result<(), String> {
    let Some(hook) = hook else {
        return Ok(());
    };

    let hook_path = if Path::new(&hook.command).is_absolute() {
        PathBuf::from(&hook.command)
    } else {
        project.join(&hook.command)
    };

    eprintln!(
        "cargo-scarlet: running post-image hook {}",
        hook_path.display()
    );
    let status = Command::new(&hook_path)
        .args(&hook.args)
        .current_dir(project)
        .env("SCARLET_PROJECT_DIR", project)
        .env("SCARLET_TARGET_TRIPLE", target_triple)
        .env("SCARLET_PROFILE", profile)
        .status()
        .map_err(|error| {
            format!(
                "failed to run post-image hook {}: {error}",
                hook_path.display()
            )
        })?;

    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "post-image hook {} failed with status {status}",
            hook_path.display()
        ))
    }
}

fn run_plugin<T: Serialize>(name: &str, request: &T) -> Result<(), String> {
    let program = format!("cargo-scarlet-plugin-{name}");
    let payload = serde_json::to_vec(request)
        .map_err(|error| format!("failed to encode plugin request for '{name}': {error}"))?;
    let mut child = Command::new(&program)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|error| format!("failed to run plugin '{name}' ({program}): {error}"))?;
    child
        .stdin
        .as_mut()
        .ok_or_else(|| format!("failed to open stdin for plugin '{name}'"))?
        .write_all(&payload)
        .map_err(|error| format!("failed to write plugin request for '{name}': {error}"))?;
    let status = child
        .wait()
        .map_err(|error| format!("failed to wait for plugin '{name}': {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("plugin '{name}' failed with status {status}"))
    }
}

fn package_build_root(pkg: &ResolvedPackage) -> Result<PathBuf, String> {
    let source = pkg
        .local_source
        .as_ref()
        .ok_or("cargo package missing source")?;
    let Some(subdir) = pkg.subdir.as_deref() else {
        return Ok(source.clone());
    };

    let subdir = Path::new(subdir);
    if subdir.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(format!(
            "cargo package subdir must stay within its source checkout: {}",
            subdir.display()
        ));
    }

    let build_root = source.join(subdir);
    if !build_root.join("Cargo.toml").is_file() {
        return Err(format!(
            "cargo package manifest not found: {}",
            build_root.join("Cargo.toml").display()
        ));
    }
    Ok(build_root)
}

// Scarlet userspace uses ELF shared libraries on every supported architecture.
// Validate names before using them as paths within Cargo's target directory.
fn validate_cargo_selectors(bin: Option<&str>, lib: Option<&str>) -> Result<(), String> {
    if bin.is_some() && lib.is_some() {
        return Err("cargo layer cannot specify both bin and lib".to_string());
    }
    if let Some(name) = lib
        && (name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
    {
        return Err("cargo layer lib must be a Rust library target name".to_string());
    }
    Ok(())
}

fn cargo_artifact_name(pkg: &ResolvedPackage) -> Result<String, String> {
    validate_cargo_selectors(pkg.bin.as_deref(), pkg.lib.as_deref())?;
    Ok(match pkg.lib.as_deref() {
        Some(name) => format!("lib{name}.so"),
        None => pkg
            .bin
            .as_deref()
            .or(pkg.package_name.as_deref())
            .unwrap_or("user-bin")
            .to_string(),
    })
}

fn install_package(
    staging_dir: &Path,
    pkg: &ResolvedPackage,
    project: &Path,
    target_triple: &str,
    profile: &str,
    prev_lock: Option<&PackageLock>,
) -> Result<Option<PackageLock>, String> {
    install_package_with_metadata(
        staging_dir,
        pkg,
        project,
        target_triple,
        profile,
        prev_lock,
        &mut CompositionMetadata::default(),
    )
}

fn install_package_with_metadata(
    staging_dir: &Path,
    pkg: &ResolvedPackage,
    project: &Path,
    target_triple: &str,
    profile: &str,
    prev_lock: Option<&PackageLock>,
    metadata: &mut CompositionMetadata,
) -> Result<Option<PackageLock>, String> {
    let dest = staging_dir.join(pkg.to.trim_start_matches('/'));
    let destination_relative = Path::new(pkg.to.trim_start_matches('/'));
    metadata.ensure_parent_directories(destination_relative);

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }

    match pkg.kind.as_deref() {
        Some("cargo") => {
            eprintln!(
                "cargo-scarlet: warning: kind = \"cargo\" is deprecated (destination {}); build externally and use a copy layer",
                pkg.to
            );
            let source = package_build_root(pkg)?;
            let package_name = pkg.package_name.as_deref().unwrap_or("user-bin");
            let artifact_name = cargo_artifact_name(pkg)?;

            let userspace_triple = userspace_target_triple(target_triple);
            let profile_dir = if profile == "release" {
                "release"
            } else {
                "debug"
            };
            // Different package sources can contain crates with identical names,
            // versions, and features but incompatible metadata. Sharing one Cargo
            // target directory across those workspaces lets a later build observe
            // stale artifacts from an earlier source checkout. Keep reuse within
            // one package root while isolating independent Cargo workspaces.
            let target_dir = package_cargo_target_dir(project, &source);

            let binary = {
                eprintln!(
                    "cargo-scarlet: building {} ({}) for {}...",
                    package_name, artifact_name, userspace_triple
                );
                let mut cmd = if project.join("scarlet.toml").is_file() {
                    project_cargo_command(project)
                } else {
                    Command::new("cargo")
                };
                if let Some(config) = userspace_cargo_config(project)? {
                    cmd.arg("--config").arg(config);
                }
                cmd.arg("build");
                if profile == "release" {
                    cmd.arg("--release");
                }
                cmd.arg("--manifest-path")
                    .arg(source.join("Cargo.toml"))
                    .arg("--target")
                    .arg(&userspace_triple);
                cmd.env("CARGO_TARGET_DIR", &target_dir);

                if let Some(package) = pkg.package_name.as_deref() {
                    cmd.arg("--package").arg(package);
                }
                if let Some(bin) = pkg.bin.as_deref() {
                    cmd.arg("--bin").arg(bin);
                } else if pkg.lib.is_some() {
                    cmd.arg("--lib");
                }
                if pkg.default_features == Some(false) {
                    cmd.arg("--no-default-features");
                }
                if !pkg.features.is_empty() {
                    cmd.arg("--features").arg(pkg.features.join(","));
                }

                cache::record_use(&target_dir, &source);
                let status = cmd.current_dir(&source).status();
                cache::record_use(&target_dir, &source);
                let status = status.map_err(|e| format!("failed to run cargo build: {e}"))?;

                if !status.success() {
                    return Err(format!(
                        "cargo build failed for {} ({})",
                        package_name, artifact_name
                    ));
                }

                let built = target_dir
                    .join(&userspace_triple)
                    .join(profile_dir)
                    .join(&artifact_name);
                if !built.exists() {
                    return Err(format!(
                        "cargo build succeeded but artifact not found: {}",
                        built.display()
                    ));
                }
                built
            };
            metadata.invalidate(destination_relative);
            remove_existing_path(&dest)?;
            fs::copy(&binary, &dest)
                .map_err(|e| format!("failed to copy {}: {e}", binary.display()))?;
            metadata.capture_node(&binary, destination_relative)?;

            let hash = sha256_file(&binary)?;
            let (source, git_url, resolved_rev) = match &pkg.source {
                Some(PackageSource::Git { git, .. }) => {
                    let resolved_rev = pkg.resolved_rev.clone();
                    let source = resolved_rev
                        .as_ref()
                        .map(|rev| LockPackageSource::git(git.clone(), rev.clone()));
                    (source, Some(git.clone()), resolved_rev)
                }
                _ => (package_lock_source(project, pkg)?, None, None),
            };
            Ok(Some(PackageLock {
                kind: "cargo".to_string(),
                source,
                git: git_url,
                git_ref: package_git_ref(pkg),
                resolved_rev,
                package: pkg.package_name.clone(),
                bin: pkg.bin.clone(),
                lib: pkg.lib.clone(),
                subdir: pkg.subdir.clone(),
                features: pkg.features.clone(),
                default_features: pkg.default_features,
                to: pkg.to.clone(),
                output: None,
                hash,
            }))
        }
        Some("script") => {
            eprintln!(
                "cargo-scarlet: warning: kind = \"script\" is deprecated (destination {}); build externally and use a copy layer",
                pkg.to
            );
            let source = pkg
                .local_source
                .as_ref()
                .ok_or("script package missing source")?;
            let script_path = if source.is_absolute() {
                source.clone()
            } else {
                project.join(source)
            };
            if !script_path.exists() {
                return Err(format!("script not found: {}", script_path.display()));
            }

            let (script_output, copy_dest) = match &pkg.output {
                Some(output) => {
                    if let Some(parent) = output.parent() {
                        fs::create_dir_all(parent)
                            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
                    }
                    (output.clone(), dest.clone())
                }
                None => {
                    if let Some(parent) = dest.parent() {
                        fs::create_dir_all(parent)
                            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
                    }
                    (dest.clone(), PathBuf::new())
                }
            };

            if let (Some(output_path), Some(prev)) = (&pkg.output, prev_lock) {
                if output_path.exists() {
                    let current_hash = sha256_file(output_path)?;
                    if current_hash == prev.hash {
                        eprintln!(
                            "cargo-scarlet: script output {} unchanged, skipping",
                            output_path.display()
                        );
                    } else {
                        let status = Command::new("sh")
                            .arg(&script_path)
                            .arg(&script_output)
                            .current_dir(project)
                            .status()
                            .map_err(|e| {
                                format!("failed to run script {}: {e}", script_path.display())
                            })?;
                        if !status.success() {
                            return Err(format!("script failed: {}", script_path.display()));
                        }
                    }
                } else {
                    let status = Command::new("sh")
                        .arg(&script_path)
                        .arg(&script_output)
                        .current_dir(project)
                        .status()
                        .map_err(|e| {
                            format!("failed to run script {}: {e}", script_path.display())
                        })?;
                    if !status.success() {
                        return Err(format!("script failed: {}", script_path.display()));
                    }
                }
            } else {
                let status = Command::new("sh")
                    .arg(&script_path)
                    .arg(&script_output)
                    .current_dir(project)
                    .status()
                    .map_err(|e| format!("failed to run script {}: {e}", script_path.display()))?;
                if !status.success() {
                    return Err(format!("script failed: {}", script_path.display()));
                }
            }

            if !copy_dest.as_os_str().is_empty() {
                if script_output.is_dir() {
                    copy_dir_recursive(&script_output, &copy_dest)?;
                    metadata.capture_tree(&script_output, destination_relative)?;
                } else if script_output.exists() {
                    if let Some(parent) = copy_dest.parent() {
                        fs::create_dir_all(parent)
                            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
                    }
                    metadata.invalidate(destination_relative);
                    remove_existing_path(&copy_dest)?;
                    fs::copy(&script_output, &copy_dest).map_err(|e| {
                        format!(
                            "failed to copy {} -> {}: {e}",
                            script_output.display(),
                            copy_dest.display()
                        )
                    })?;
                    metadata.capture_node(&script_output, destination_relative)?;
                }
            }
            if copy_dest.as_os_str().is_empty() && dest.exists() {
                metadata.capture_node(&dest, destination_relative)?;
            }

            let hash = if script_output.is_dir() {
                sha256_dir(&script_output)?
            } else if script_output.exists() {
                sha256_file(&script_output)?
            } else {
                "missing".to_string()
            };
            Ok(Some(PackageLock {
                kind: "script".to_string(),
                source: package_lock_source(project, pkg)?,
                git: None,
                git_ref: None,
                resolved_rev: None,
                package: None,
                bin: None,
                lib: None,
                subdir: None,
                features: Vec::new(),
                default_features: None,
                to: pkg.to.clone(),
                output: package_output_lock_path(project, pkg)?,
                hash,
            }))
        }
        _ => {
            let from = pkg.from.as_ref().ok_or_else(|| {
                format!(
                    "package (to={}) missing 'from' path and has unknown kind {:?}",
                    pkg.to, pkg.kind
                )
            })?;
            if from.is_dir() {
                copy_dir_contents(from, &dest, &[])?;
                metadata.capture_tree(from, destination_relative)?;
            } else if from.exists() {
                metadata.invalidate(destination_relative);
                remove_existing_path(&dest)?;
                fs::copy(from, &dest)
                    .map_err(|e| format!("failed to copy {}: {e}", from.display()))?;
                metadata.capture_node(from, destination_relative)?;
            } else {
                eprintln!(
                    "cargo-scarlet: warning: source not found: {}",
                    from.display()
                );
            }
            Ok(None)
        }
    }
}

fn normalized_args() -> Vec<String> {
    let mut args = std::env::args().collect::<Vec<_>>();
    if args.get(1).is_some_and(|arg| arg == "scarlet") {
        args.remove(1);
    }
    args
}

fn normalize_project_path(path: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(path).map_err(|error| format!("failed to resolve {}: {error}", path.display()))
}

fn render_kernel_features(features: &[String]) -> String {
    features
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

fn render_dependency_spec(project_root: &Path, module: &ModuleConfig) -> Result<String, String> {
    let mut parts = Vec::new();

    if let Some(version) = &module.version {
        parts.push(format!("version = \"{version}\""));
        if let Some(registry) = &module.registry {
            parts.push(format!("registry = \"{registry}\""));
        }
    }

    if let Some(path) = &module.path {
        let absolute = project_root.join(path);
        let generated_root = project_root.join(".scarlet/scarlet-modules");
        let relative = pathdiff(&absolute, &generated_root)?;
        parts.push(format!("path = \"{}\"", relative.display()));
    }

    if let Some(git) = &module.git {
        parts.push(format!("git = \"{git}\""));
    }
    if let Some(rev) = &module.rev {
        parts.push(format!("rev = \"{rev}\""));
    }
    if let Some(branch) = &module.branch {
        parts.push(format!("branch = \"{branch}\""));
    }
    if let Some(tag) = &module.tag {
        parts.push(format!("tag = \"{tag}\""));
    }
    if let Some(package) = &module.package {
        parts.push(format!("package = \"{package}\""));
    }
    if let Some(features) = &module.features {
        let rendered = features
            .iter()
            .map(|feature| format!("\"{feature}\""))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("features = [{rendered}]"));
    }
    if let Some(default_features) = module.default_features {
        parts.push(format!("default-features = {default_features}"));
    }

    Ok(parts.join(", "))
}

fn write_if_changed(path: &Path, contents: &str) -> Result<(), String> {
    if let Ok(existing) = fs::read_to_string(path)
        && existing == contents
    {
        return Ok(());
    }

    fs::write(path, contents)
        .map_err(|error| format!("failed to write {}: {error}", path.display()))
}

#[derive(Debug, Deserialize)]
struct CargoMetadata {
    packages: Vec<CargoMetadataPackage>,
    resolve: Option<CargoResolve>,
}

#[derive(Debug, Deserialize)]
struct CargoMetadataPackage {
    id: String,
    name: String,
    /// `[package.metadata]`, whatever tool it is for.
    #[serde(default)]
    metadata: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct CargoResolve {
    nodes: Vec<CargoResolveNode>,
}

#[derive(Debug, Deserialize)]
struct CargoResolveNode {
    id: String,
    features: Vec<String>,
}

fn metadata_check(
    cargo_project: &Path,
    project: &Path,
    target: &str,
    kernel_package: &str,
    disabled_kernel_features: &[String],
) -> Result<CargoMetadata, String> {
    let mut command = project_cargo_command(cargo_project);
    command
        .arg("metadata")
        .arg("--format-version")
        .arg("1")
        .arg("--filter-platform")
        .arg(target)
        .current_dir(project);

    eprintln!(
        "cargo-scarlet: running in {} -> cargo {}",
        project.display(),
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    );

    let output = command
        .output()
        .map_err(|error| format!("failed to run cargo metadata: {error}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "cargo metadata failed with status {}: {stderr}",
            output.status
        ));
    }

    let metadata: CargoMetadata = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("failed to parse cargo metadata output: {error}"))?;
    ensure_disabled_kernel_features(&metadata, kernel_package, disabled_kernel_features)?;
    Ok(metadata)
}

fn ensure_disabled_kernel_features(
    metadata: &CargoMetadata,
    kernel_package: &str,
    disabled_kernel_features: &[String],
) -> Result<(), String> {
    if disabled_kernel_features.is_empty() {
        return Ok(());
    }

    let package_ids = metadata
        .packages
        .iter()
        .filter(|package| package.name == kernel_package)
        .map(|package| package.id.as_str())
        .collect::<Vec<_>>();
    if package_ids.is_empty() {
        return Err(format!(
            "kernel package `{kernel_package}` was not found in cargo metadata"
        ));
    }

    let resolve = metadata
        .resolve
        .as_ref()
        .ok_or("cargo metadata did not include a dependency resolve graph")?;
    let mut conflicts = resolve
        .nodes
        .iter()
        .filter(|node| package_ids.contains(&node.id.as_str()))
        .flat_map(|node| node.features.iter())
        .filter(|feature| disabled_kernel_features.contains(feature))
        .cloned()
        .collect::<Vec<_>>();
    conflicts.sort();
    conflicts.dedup();

    if conflicts.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "kernel feature(s) explicitly disabled in scarlet.toml were enabled by Cargo feature unification: {}",
            conflicts.join(", ")
        ))
    }
}

fn cargo_key_to_rust_identifier(name: &str) -> String {
    name.replace('-', "_")
}

fn pathdiff(path: &Path, base: &Path) -> Result<PathBuf, String> {
    let normalized_path = normalize_path_lexically(path);
    let normalized_base = normalize_path_lexically(base);
    let path_components = normalized_path.components().collect::<Vec<_>>();
    let base_components = normalized_base.components().collect::<Vec<_>>();

    let mut common = 0usize;
    while common < path_components.len()
        && common < base_components.len()
        && path_components[common] == base_components[common]
    {
        common += 1;
    }

    let mut result = PathBuf::new();
    for _ in common..base_components.len() {
        result.push("..");
    }
    for component in &path_components[common..] {
        result.push(component.as_os_str());
    }

    if result.as_os_str().is_empty() {
        result.push(".");
    }

    Ok(result)
}

fn package_lock_source(
    project: &Path,
    pkg: &ResolvedPackage,
) -> Result<Option<LockPackageSource>, String> {
    match &pkg.source {
        Some(PackageSource::Path(_) | PackageSource::PathTable { .. }) => {
            let source = pkg
                .local_source
                .as_ref()
                .ok_or("path package missing local source")?;
            let relative = pathdiff(source, project)?;
            Ok(Some(LockPackageSource::path(
                relative.to_string_lossy().to_string(),
            )))
        }
        Some(PackageSource::Git { git, .. }) => match &pkg.resolved_rev {
            Some(rev) => Ok(Some(LockPackageSource::git(git.clone(), rev.clone()))),
            None => Ok(None),
        },
        None => Ok(None),
    }
}

fn normalize_path_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            _ => normalized.push(component.as_os_str()),
        }
    }

    if normalized.as_os_str().is_empty() {
        normalized.push(".");
    }

    normalized
}

fn absolutize_from_current_dir(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .map_err(|error| format!("failed to get current directory: {error}"))?
            .join(path))
    }
}

fn copy_dir_contents(
    source: &Path,
    destination: &Path,
    skip_suffixes: &[String],
) -> Result<(), String> {
    for entry in sorted_dir_entries(source)? {
        let file_name = entry
            .file_name()
            .into_string()
            .map_err(|_| format!("non-UTF-8 file name under {}", source.display()))?;
        let source_path = entry.path();
        let destination_path = destination.join(file_name);
        if source_path.is_dir() {
            fs::create_dir_all(&destination_path).map_err(|error| {
                format!("failed to create {}: {error}", destination_path.display())
            })?;
            copy_permissions(&source_path, &destination_path)?;
            copy_dir_contents(&source_path, &destination_path, skip_suffixes)?;
        } else if source_path.is_file() && !should_skip_path(&source_path, skip_suffixes) {
            if let Some(parent) = destination_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
            }
            remove_existing_path(&destination_path)?;
            fs::copy(&source_path, &destination_path).map_err(|error| {
                format!(
                    "failed to copy {} to {}: {error}",
                    source_path.display(),
                    destination_path.display()
                )
            })?;
            copy_permissions(&source_path, &destination_path)?;
        }
    }
    Ok(())
}

fn should_skip_path(path: &Path, skip_suffixes: &[String]) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    skip_suffixes.iter().any(|suffix| name.ends_with(suffix))
}

fn copy_permissions(source: &Path, destination: &Path) -> Result<(), String> {
    let permissions = fs::metadata(source)
        .map_err(|error| format!("failed to stat {}: {error}", source.display()))?
        .permissions();
    fs::set_permissions(destination, permissions)
        .map_err(|error| format!("failed to chmod {}: {error}", destination.display()))
}

fn sorted_dir_entries(path: &Path) -> Result<Vec<fs::DirEntry>, String> {
    let mut entries = fs::read_dir(path)
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("failed to read dir entry in {}: {error}", path.display()))?;
    entries.sort_by_key(|entry| entry.path());
    Ok(entries)
}

fn write_newc_tree(
    output: &mut fs::File,
    root: &Path,
    path: &Path,
    mtime: u32,
) -> Result<(), String> {
    for entry in sorted_dir_entries(path)? {
        let entry_path = entry.path();
        let relative = entry_path
            .strip_prefix(root)
            .map_err(|error| format!("failed to strip path prefix: {error}"))?;
        let name = relative
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 archive path: {}", relative.display()))?;
        let metadata = fs::symlink_metadata(&entry_path)
            .map_err(|error| format!("failed to stat {}: {error}", entry_path.display()))?;

        if metadata.is_dir() {
            write_newc_entry(output, name, 0o040000 | unix_mode(&metadata), &[], mtime)?;
            write_newc_tree(output, root, &entry_path, mtime)?;
        } else if metadata.file_type().is_symlink() {
            let target = fs::read_link(&entry_path).map_err(|error| {
                format!("failed to read symlink {}: {error}", entry_path.display())
            })?;
            let target = target
                .to_str()
                .ok_or_else(|| format!("non-UTF-8 symlink target: {}", target.display()))?;
            write_newc_entry(
                output,
                name,
                0o120000 | unix_mode(&metadata),
                target.as_bytes(),
                mtime,
            )?;
        } else if metadata.is_file() {
            let mut contents = Vec::new();
            fs::File::open(&entry_path)
                .map_err(|error| format!("failed to open {}: {error}", entry_path.display()))?
                .read_to_end(&mut contents)
                .map_err(|error| format!("failed to read {}: {error}", entry_path.display()))?;
            write_newc_entry(
                output,
                name,
                0o100000 | unix_mode(&metadata),
                &contents,
                mtime,
            )?;
        }
    }
    Ok(())
}

fn write_newc_entry(
    output: &mut fs::File,
    name: &str,
    mode: u32,
    contents: &[u8],
    mtime: u32,
) -> Result<(), String> {
    let name_size = name.len() + 1;
    let file_size = contents.len();
    let header = format!(
        "070701{ino:08x}{mode:08x}{uid:08x}{gid:08x}{nlink:08x}{mtime:08x}{file_size:08x}{dev_major:08x}{dev_minor:08x}{rdev_major:08x}{rdev_minor:08x}{name_size:08x}{check:08x}",
        ino = 0,
        mode = mode,
        uid = 0,
        gid = 0,
        nlink = 1,
        mtime = mtime,
        file_size = file_size,
        dev_major = 0,
        dev_minor = 0,
        rdev_major = 0,
        rdev_minor = 0,
        name_size = name_size,
        check = 0,
    );
    output
        .write_all(header.as_bytes())
        .and_then(|_| output.write_all(name.as_bytes()))
        .and_then(|_| output.write_all(&[0]))
        .map_err(|error| format!("failed to write cpio header: {error}"))?;
    pad4(output, 110 + name_size)?;
    output
        .write_all(contents)
        .map_err(|error| format!("failed to write cpio contents: {error}"))?;
    pad4(output, file_size)?;
    Ok(())
}

fn pad4(output: &mut fs::File, size: usize) -> Result<(), String> {
    let padding = (4 - (size % 4)) % 4;
    if padding != 0 {
        output
            .write_all(&[0; 3][..padding])
            .map_err(|error| format!("failed to write cpio padding: {error}"))?;
    }
    Ok(())
}

#[cfg(unix)]
fn unix_mode(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn unix_mode(metadata: &fs::Metadata) -> u32 {
    if metadata.permissions().readonly() {
        0o444
    } else {
        0o755
    }
}

fn build_loadable_module(
    module_path: &Path,
    target: Option<&str>,
    output: Option<&Path>,
    release: bool,
) -> Result<(), String> {
    let target = target.ok_or("--target is required when using --lsm")?;
    let module_dir = fs::canonicalize(module_path).map_err(|e| {
        format!(
            "failed to resolve module path {}: {e}",
            module_path.display()
        )
    })?;

    let module_name = read_module_toml_name(&module_dir).ok_or_else(|| {
        format!(
            "failed to read module name from module.toml in {}",
            module_dir.display()
        )
    })?;
    let package_name = read_cargo_package_name(&module_dir);

    let target_path = if Path::new(target).is_absolute() {
        PathBuf::from(target)
    } else {
        std::env::current_dir()
            .map_err(|e| format!("failed to get current directory: {e}"))?
            .join(target)
    };
    let target_path = fs::canonicalize(&target_path).map_err(|e| {
        format!(
            "failed to resolve target path {}: {e}",
            target_path.display()
        )
    })?;

    let target_triple = target_path
        .file_stem()
        .ok_or("target path has no file stem")?
        .to_string_lossy()
        .to_string();

    eprintln!(
        "cargo-scarlet: building loadable module {} (target: {})",
        module_dir.display(),
        target_path.display()
    );

    let mut command = project_cargo_command(&module_dir);
    command.arg("rustc").arg("--target").arg(&target_path);
    if release {
        command.arg("--release");
    }
    command.arg("--").arg("--emit=obj").current_dir(&module_dir);

    let status = command
        .status()
        .map_err(|e| format!("failed to run cargo rustc: {e}"))?;

    if !status.success() {
        return Err(format!("cargo rustc failed with status {status}"));
    }

    let profile = if release { "release" } else { "debug" };
    let output_dir = module_dir.join("target").join(&target_triple).join(profile);
    let deps_dir = output_dir.join("deps");
    let lsm_filename = format!("{}.lsm", module_name);

    let mut object_files: Vec<std::path::PathBuf> = Vec::new();
    for entry in fs::read_dir(&deps_dir)
        .map_err(|e| format!("failed to read {}: {e}", deps_dir.display()))?
    {
        let entry = entry.map_err(|e| format!("failed to read dir entry: {e}"))?;
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "o") {
            object_files.push(path);
        }
    }

    let selected_object = if object_files.is_empty() {
        None
    } else if object_files.len() == 1 {
        Some(object_files.remove(0))
    } else {
        let mut normalized_names = vec![cargo_key_to_rust_identifier(&module_name)];
        if let Some(package_name) = package_name.as_deref() {
            let normalized_package_name = cargo_key_to_rust_identifier(package_name);
            if !normalized_names.contains(&normalized_package_name) {
                normalized_names.push(normalized_package_name);
            }
        }
        let candidates: Vec<_> = object_files
            .into_iter()
            .filter(|path| {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .map(|stem| normalized_names.iter().any(|name| stem.starts_with(name)))
                    .unwrap_or(false)
            })
            .collect();

        match candidates.len() {
            0 => {
                return Err(format!(
                    "multiple .o files in {}, but none match module name '{}'",
                    deps_dir.display(),
                    module_name
                ));
            }
            1 => Some(candidates.into_iter().next().unwrap()),
            _ => {
                return Err(format!(
                    "multiple .o files in {} match module name '{}'; cannot determine which to use",
                    deps_dir.display(),
                    module_name
                ));
            }
        }
    };

    let mut built = false;
    if let Some(object_path) = selected_object {
        let lsm_path = output_dir.join(&lsm_filename);
        fs::rename(&object_path, &lsm_path)
            .map_err(|e| format!("failed to rename object file to .lsm: {e}"))?;
        eprintln!("cargo-scarlet: produced {}", lsm_path.display());
        built = true;
    }

    if !built {
        for entry in fs::read_dir(&output_dir)
            .map_err(|e| format!("failed to read {}: {e}", output_dir.display()))?
        {
            let entry = entry.map_err(|e| format!("failed to read dir entry: {e}"))?;
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "lsm") {
                built = true;
                break;
            }
        }
    }

    if !built {
        return Err("no .o files produced by cargo rustc".to_string());
    }

    if let Some(output) = output {
        let output_dir = std::env::current_dir()
            .map_err(|e| format!("failed to get current directory: {e}"))?
            .join(output);
        fs::create_dir_all(&output_dir).map_err(|e| format!("failed to create output dir: {e}"))?;
        let lsm_path = module_dir
            .join("target")
            .join(&target_triple)
            .join(profile)
            .join(&lsm_filename);
        let dest = output_dir.join(&lsm_filename);
        fs::copy(&lsm_path, &dest).map_err(|e| format!("failed to copy .lsm to output: {e}"))?;
        eprintln!("cargo-scarlet: copied to {}", dest.display());
    }

    Ok(())
}

fn read_module_toml_name(module_dir: &Path) -> Option<String> {
    let content = fs::read_to_string(module_dir.join("module.toml")).ok()?;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("name")
            && let Some(eq_pos) = trimmed.find('=')
            && let Some(value) = trimmed.get(eq_pos + 1..).map(str::trim)
            && value.starts_with('"')
            && value.ends_with('"')
            && value.len() >= 2
        {
            return Some(value[1..value.len() - 1].to_string());
        }
    }
    None
}

fn read_cargo_package_name(module_dir: &Path) -> Option<String> {
    let content = fs::read_to_string(module_dir.join("Cargo.toml")).ok()?;
    let mut in_package_section = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package_section = trimmed == "[package]";
            continue;
        }

        if in_package_section
            && trimmed.starts_with("name")
            && let Some(eq_pos) = trimmed.find('=')
            && let Some(value) = trimmed.get(eq_pos + 1..).map(str::trim)
            && value.starts_with('"')
            && value.ends_with('"')
            && value.len() >= 2
        {
            return Some(value[1..value.len() - 1].to_string());
        }
    }

    None
}

const KERNEL_GIT_URL: &str = "https://github.com/petitstrawberry/Scarlet";
const KERNEL_DEFAULT_REV: &str = "v0.17.0";

fn new_scaffold(
    module: Option<String>,
    project: Option<String>,
    kernel_path: Option<&Path>,
    kernel_rev: Option<&str>,
    target: Option<&str>,
) -> Result<(), String> {
    match (module, project) {
        (Some(name), None) => scaffold_module(&name, kernel_path, kernel_rev),
        (None, Some(name)) => scaffold_project(&name, kernel_path, kernel_rev, target),
        (Some(_), Some(_)) => Err("cannot specify both --lsm and --project".to_string()),
        (None, None) => Err("specify --lsm or --project".to_string()),
    }
}

fn kernel_dependency_spec(
    kernel_path: Option<&Path>,
    kernel_rev: Option<&str>,
    module_dir: &Path,
) -> Result<String, String> {
    if let Some(path) = kernel_path {
        let abs_kernel = fs::canonicalize(path).map_err(|e| format!("{e}: {}", path.display()))?;
        let abs_module = module_dir.to_path_buf();
        let rel = pathdiff(&abs_kernel, &abs_module)?;
        Ok(format!("path = \"{}\"", rel.display()))
    } else {
        let rev = kernel_rev.unwrap_or(KERNEL_DEFAULT_REV);
        Ok(format!("git = \"{KERNEL_GIT_URL}\", rev = \"{rev}\""))
    }
}

fn kernel_source_toml(
    kernel_path: Option<&Path>,
    _kernel_rev: Option<&str>,
    base_dir: &Path,
) -> Result<String, String> {
    if let Some(path) = kernel_path {
        let abs_kernel = fs::canonicalize(path).map_err(|e| format!("{e}: {}", path.display()))?;
        let rel = pathdiff(&abs_kernel, base_dir)?;
        Ok(rel.display().to_string())
    } else {
        Ok("../../kernel".to_string())
    }
}

fn scaffold_module(
    name: &str,
    kernel_path: Option<&Path>,
    kernel_rev: Option<&str>,
) -> Result<(), String> {
    let module_dir = PathBuf::from(name);
    let kernel_spec = kernel_dependency_spec(kernel_path, kernel_rev, &module_dir)?;
    let crate_name = cargo_key_to_rust_identifier(name);
    let src_dir = module_dir.join("src");
    let cargo_dir = module_dir.join(".cargo");

    fs::create_dir_all(&src_dir)
        .map_err(|e| format!("failed to create {}: {e}", src_dir.display()))?;
    fs::create_dir_all(&cargo_dir)
        .map_err(|e| format!("failed to create {}: {e}", cargo_dir.display()))?;

    let name_bytes = name.as_bytes();
    let name_with_null_len = name_bytes.len() + 1;

    let cargo_toml = format!(
        r#"[package]
name = "{crate_name}"
version = "0.1.0"
edition = "2024"

[lib]
path = "src/lib.rs"

[dependencies]
scarlet = {{ {kernel_spec} }}
"#
    );
    write_if_changed(&module_dir.join("Cargo.toml"), &cargo_toml)?;

    let module_toml = format!(
        r#"[module]
name = "{name}"
depends = []
"#
    );
    write_if_changed(&module_dir.join("module.toml"), &module_toml)?;

    let build_rs = r#"use std::path::Path;

fn parse_depends(content: &str) -> Vec<String> {
    let mut deps = Vec::new();
    let mut rest = content;

    while let Some(depends_pos) = rest.find("depends") {
        rest = &rest[depends_pos + "depends".len()..];
        let Some(eq_pos) = rest.find('=') else {
            break;
        };
        rest = &rest[eq_pos + 1..];
        let Some(open_pos) = rest.find('[') else {
            break;
        };
        rest = &rest[open_pos + 1..];
        let Some(close_pos) = rest.find(']') else {
            break;
        };

        let array = &rest[..close_pos];
        for item in array.split(',') {
            let trimmed = item.trim();
            if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
                deps.push(trimmed[1..trimmed.len() - 1].to_string());
            }
        }
        break;
    }

    deps
}

fn main() {
    let rustc_version = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let output = std::process::Command::new(rustc_version)
        .arg("--version")
        .output()
        .expect("failed to run rustc --version");
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    println!("cargo:rustc-env=RUSTC_VERSION={version}");

    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());
    println!("cargo:rustc-env=TARGET={target}");

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
    let module_toml = Path::new(&manifest_dir).join("module.toml");
    println!("cargo:rerun-if-changed={}", module_toml.display());

    if module_toml.exists() {
        let content = std::fs::read_to_string(&module_toml).expect("failed to read module.toml");
        let depends = parse_depends(&content);
        println!("cargo:rustc-env=SCARLET_LSM_DEPENDS={}", depends.join(","));
    } else {
        println!("cargo:rustc-env=SCARLET_LSM_DEPENDS=");
    }
}
"#;
    write_if_changed(&module_dir.join("build.rs"), build_rs)?;

    let lib_rs = format!(
        r#"#![no_std]

use scarlet::early_println;

#[unsafe(no_mangle)]
pub static SCARLET_LSM_NAME: [u8; {name_with_null_len}] = *b"{name}\0";

#[unsafe(no_mangle)]
pub static SCARLET_LSM_BUILD_INFO: [u8; 72] = {{
    let s = concat!(env!("RUSTC_VERSION"), ";", env!("TARGET"), "\0");
    let bytes: &[u8] = s.as_bytes();
    let mut arr = [0u8; 72];
    let mut i = 0;
    while i < bytes.len() && i < 72 {{
        arr[i] = bytes[i];
        i += 1;
    }}
    arr
}};

#[unsafe(no_mangle)]
pub static SCARLET_LSM_DEPENDS: [u8; 256] = {{
    let s = concat!(env!("SCARLET_LSM_DEPENDS"), "\0");
    let bytes: &[u8] = s.as_bytes();
    let mut arr = [0u8; 256];
    let mut i = 0;
    while i < bytes.len() && i < 256 {{
        arr[i] = bytes[i];
        i += 1;
    }}
    arr
}};

#[unsafe(no_mangle)]
pub extern "C" fn scarlet_lsm_init() -> Result<(), &'static str> {{
    early_println!("[{name}] loaded!");
    Ok(())
}}
"#
    );
    write_if_changed(&src_dir.join("lib.rs"), &lib_rs)?;

    let cargo_config = r#"[target.riscv64gc-unknown-none-elf]
runner = "true"

[target.aarch64-unknown-none-elf]
runner = "true"

[profile.dev]
opt-level = 3

[unstable]
build-std = ["core", "compiler_builtins", "alloc"]
build-std-features = ["compiler-builtins-mem"]
unstable-options = true
"#;
    write_if_changed(&cargo_dir.join("config.toml"), cargo_config)?;

    let _ = write_if_changed(&module_dir.join(".gitignore"), "target/\n");

    eprintln!("cargo-scarlet: created loadable module '{name}'");
    Ok(())
}

fn render_project_build_rs() -> String {
    "fn main() {}\n".to_string()
}

fn scaffold_project(
    name: &str,
    kernel_path: Option<&Path>,
    kernel_rev: Option<&str>,
    target: Option<&str>,
) -> Result<(), String> {
    let target = target.ok_or("--target is required for project")?;
    let project_dir = PathBuf::from(name);
    let kernel_spec = kernel_dependency_spec(kernel_path, kernel_rev, &project_dir)?;
    let kernel_source = kernel_source_toml(kernel_path, kernel_rev, &project_dir)?;
    let target_json_dir = match kernel_path {
        Some(p) => {
            let abs = fs::canonicalize(p).map_err(|e| format!("{e}: {}", p.display()))?;
            let rel = pathdiff(&abs, &project_dir)?;
            format!("{}/targets/{}", rel.display(), target)
        }
        None => format!("../../kernel/targets/{target}"),
    };
    let src_dir = project_dir.join("src");
    let lds_dir = project_dir.join("lds");
    let cargo_dir = project_dir.join(".cargo");
    let scarlet_modules_dir = project_dir.join(".scarlet/scarlet-modules/src");

    fs::create_dir_all(&project_dir)
        .map_err(|e| format!("failed to create {}: {e}", project_dir.display()))?;
    let _project_lock = cache::ProjectLock::activity(&project_dir)?;
    fs::create_dir_all(&src_dir)
        .map_err(|e| format!("failed to create {}: {e}", src_dir.display()))?;
    fs::create_dir_all(&lds_dir)
        .map_err(|e| format!("failed to create {}: {e}", lds_dir.display()))?;
    fs::create_dir_all(&cargo_dir)
        .map_err(|e| format!("failed to create {}: {e}", cargo_dir.display()))?;
    fs::create_dir_all(&scarlet_modules_dir)
        .map_err(|e| format!("failed to create {}: {e}", scarlet_modules_dir.display()))?;

    let crate_name = cargo_key_to_rust_identifier(name);

    let build_rs = render_project_build_rs();
    write_if_changed(&project_dir.join("build.rs"), &build_rs)?;
    let main_rs = r#"#![no_std]
#![no_main]

extern crate scarlet_modules;

use scarlet_modules::scarlet;

#[unsafe(link_section = ".init")]
#[unsafe(no_mangle)]
pub extern "C" fn arch_start_kernel() -> ! {{
    scarlet_modules::force_link();
    // REQUIRED: implement architecture-specific boot entry
    // e.g. scarlet_modules::scarlet::arch::riscv64::boot::limine::limine_entry()
    loop {{}}
}}
"#
    .to_string();
    write_if_changed(&src_dir.join("main.rs"), &main_rs)?;

    let project_cargo_toml = format!(
        r#"[package]
name = "{crate_name}"
version = "0.1.0"
edition = "2024"

[[bin]]
name = "scarlet"
path = "src/main.rs"

[dependencies]
scarlet_modules = {{ package = "scarlet-modules", path = ".scarlet/scarlet-modules" }}
"#
    );
    write_if_changed(&project_dir.join("Cargo.toml"), &project_cargo_toml)?;

    let scarlet_manifest = format!(
        r#"schema_version = 2

[project]
name = "{name}"

[kernel]
package = "scarlet"
source = "{kernel_source}"
target = "{target}"
target_json = "{target_json_dir}"
"#
    );
    write_if_changed(&project_dir.join("scarlet.toml"), &scarlet_manifest)?;

    let cargo_config = format!(
        r#"[profile.dev]
opt-level = 3

[profile.test]
opt-level = 3

[build]
target = "{target_json_dir}"

[unstable]
build-std = ["core", "compiler_builtins", "alloc"]
build-std-features = ["compiler-builtins-mem"]
unstable-options = true
"#
    );
    write_if_changed(&cargo_dir.join("config.toml"), &cargo_config)?;

    let modules_cargo_toml = format!(
        r#"# generated by cargo-scarlet

[package]
name = "scarlet-modules"
version = "0.1.0"
edition = "2024"

[lib]
path = "src/lib.rs"

[dependencies]
scarlet = {{ {kernel_spec}, default-features = false }}
"#
    );
    write_if_changed(
        &project_dir.join(".scarlet/scarlet-modules/Cargo.toml"),
        &modules_cargo_toml,
    )?;

    let modules_lib_rs = r#"#![no_std]

pub use scarlet;

#[inline(never)]
pub fn force_link() {}
"#;
    write_if_changed(
        &project_dir.join(".scarlet/scarlet-modules/src/lib.rs"),
        modules_lib_rs,
    )?;

    let _ = write_if_changed(
        &project_dir.join(".gitignore"),
        ".scarlet\n.scarlet-operation.lock\ntarget\n",
    );

    let modules_cargo_dir = project_dir.join(".scarlet/scarlet-modules/.cargo");
    fs::create_dir_all(&modules_cargo_dir)
        .map_err(|e| format!("failed to create {}: {e}", modules_cargo_dir.display()))?;
    let modules_cargo_config = render_cargo_config();
    fs::write(modules_cargo_dir.join("config.toml"), modules_cargo_config)
        .map_err(|e| format!("failed to write scarlet-modules .cargo/config.toml: {e}"))?;

    eprintln!("cargo-scarlet: created project '{name}'");
    eprintln!("cargo-scarlet: REQUIRED: update .cargo/config.toml with runner");
    eprintln!(
        "cargo-scarlet: REQUIRED: update .scarlet/scarlet-modules/.cargo/config.toml with target and build-std"
    );
    eprintln!("cargo-scarlet: REQUIRED: add linker script to lds/");
    eprintln!("cargo-scarlet: REQUIRED: implement boot entry in src/main.rs (arch_start_kernel)");

    Ok(())
}

fn cross_tools_for_target(target_triple: &str) -> (String, String) {
    let candidates: &[(&str, &[&str])] = &[
        (
            "riscv64",
            &[
                "riscv64-unknown-linux-gnu",
                "riscv64-linux-gnu",
                "riscv64-unknown-elf",
            ],
        ),
        (
            "aarch64",
            &[
                "aarch64-unknown-linux-gnu",
                "aarch64-linux-gnu",
                "aarch64-none-elf",
            ],
        ),
        ("x86_64", &["x86_64-unknown-linux-gnu", "x86_64-linux-gnu"]),
    ];

    let prefixes = candidates
        .iter()
        .find(|(arch, _)| target_triple.starts_with(arch))
        .map(|(_, prefixes)| *prefixes)
        .unwrap_or(&[]);

    for prefix in prefixes {
        let nm = format!("{prefix}-nm");
        let objcopy = format!("{prefix}-objcopy");
        if which(&nm) && which(&objcopy) {
            return (nm, objcopy);
        }
    }

    if which("llvm-nm") && which("llvm-objcopy") {
        return ("llvm-nm".to_string(), "llvm-objcopy".to_string());
    }

    ("nm".to_string(), "objcopy".to_string())
}

fn which(cmd: &str) -> bool {
    Command::new("which")
        .arg(cmd)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn userspace_cargo_config_is_resolved_from_project() {
        let project = std::env::temp_dir().join(format!(
            "cargo-scarlet-userspace-config-{}",
            std::process::id()
        ));
        fs::create_dir_all(project.join(".cargo")).unwrap();
        fs::write(
            project.join("scarlet.toml"),
            "schema_version = 2\n[project]\nname = \"test\"\n[userspace]\ncargo-config = \".cargo/userspace.toml\"\n",
        )
        .unwrap();
        let config = project.join(".cargo/userspace.toml");
        assert!(userspace_cargo_config(&project).is_err());
        fs::write(&config, "[target.aarch64-unknown-scarlet]\n").unwrap();
        assert_eq!(
            userspace_cargo_config(&project).unwrap(),
            Some(fs::canonicalize(config).unwrap())
        );
        fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn built_in_bsp_targets_and_json_target_paths() {
        let bsp = Path::new("/project/bsp");
        for (target, cargo_arg, target_dir) in [
            (
                "aarch64-apple-darwin",
                "aarch64-apple-darwin",
                "aarch64-apple-darwin",
            ),
            (
                "thumbv8m.main-none-eabi",
                "thumbv8m.main-none-eabi",
                "thumbv8m.main-none-eabi",
            ),
            ("target.json", "/project/bsp/target.json", "target"),
            (
                "targets/aarch64.json",
                "/project/bsp/targets/aarch64.json",
                "aarch64",
            ),
            ("/targets/riscv64.json", "/targets/riscv64.json", "riscv64"),
        ] {
            assert_eq!(build_target_arg(bsp, target), cargo_arg);
            assert_eq!(target_triple_from_build_target(target).unwrap(), target_dir);
        }
    }

    #[test]
    fn only_elf_bsp_artifacts_qualify_for_symbol_injection() {
        let file = tempfile::NamedTempFile::new().unwrap();
        for (magic, expected) in [
            (&b"\x7fELF"[..], true),
            (&b"\xcf\xfa\xed\xfe"[..], false),
            (&b""[..], false),
        ] {
            fs::write(file.path(), magic).unwrap();
            assert_eq!(is_elf_binary(file.path()).unwrap(), expected);
        }
    }

    #[test]
    fn project_selects_architecture_assets_and_userspace() {
        for (target, arch, userspace) in [
            (
                "riscv32ima-unknown-none-elf",
                "riscv32",
                "riscv32gc-unknown-scarlet",
            ),
            (
                "riscv32gc-unknown-none-elf",
                "riscv32",
                "riscv32gc-unknown-scarlet",
            ),
            (
                "riscv64imac-unknown-none-elf",
                "riscv64",
                "riscv64gc-unknown-scarlet",
            ),
            (
                "riscv64gc-unknown-none-elf",
                "riscv64",
                "riscv64gc-unknown-scarlet",
            ),
            (
                "x86_64-unknown-none-elf",
                "x86_64",
                "x86_64-unknown-scarlet",
            ),
        ] {
            let project = std::env::temp_dir().join(format!(
                "cargo-scarlet-arch-project-{}-{target}",
                std::process::id()
            ));
            fs::create_dir_all(project.join("bsp/.cargo")).unwrap();
            fs::write(
                project.join("bsp/.cargo/config.toml"),
                format!("[build]\ntarget = \"targets/{target}.json\"\n"),
            )
            .unwrap();
            fs::write(
                project.join("scarlet.toml"),
                r#"
schema_version = 2
[project]
name = "riscv-project"
[bsp]
path = "bsp"
package = "scarlet"
[bsp.kernel]
source = { path = "kernel" }
[images.rootfs]
format = "newc"
[[images.rootfs.layers]]
kind = "copy"
source = "assets/{arch}"
to = "/"
"#,
            )
            .unwrap();
            let expanded = expand_manifest(&project).unwrap();
            let ResolvedLayer::Copy(file) = &expanded.sections["rootfs"].layers[0] else {
                panic!("expected architecture-specific assets");
            };
            let FileSource::Local(path) = &file.source else {
                panic!("expected local assets");
            };
            assert_eq!(path, &project.join("assets").join(arch));
            assert_eq!(userspace_target_triple(target), userspace);
            fs::remove_dir_all(project).unwrap();
        }
    }

    #[test]
    fn cli_image_accepts_repeated_image_selection() {
        let cli = Cli::try_parse_from([
            "cargo-scarlet",
            "image",
            "--project",
            "project",
            "--image",
            "initramfs",
            "--image",
            "boot",
        ])
        .unwrap();
        match cli.command {
            Commands::Image { images, .. } => assert_eq!(images, ["initramfs", "boot"]),
            _ => panic!("expected image command"),
        }
    }

    #[test]
    fn image_selection_rejects_unknown_names_dependencies_and_cycles() {
        let mut images = BTreeMap::from([
            ("base".to_string(), ManifestImageSection::default()),
            (
                "initramfs".to_string(),
                ManifestImageSection {
                    deps: vec!["base".to_string()],
                    ..Default::default()
                },
            ),
        ]);
        assert_eq!(
            select_manifest_images(&mut images, &["typo".to_string()]).unwrap_err(),
            "unknown image 'typo'"
        );
        images.get_mut("base").unwrap().deps = vec!["missing".to_string()];
        assert_eq!(
            select_manifest_images(&mut images, &["initramfs".to_string()]).unwrap_err(),
            "image 'base' depends on unknown image 'missing'"
        );
        images.get_mut("base").unwrap().deps = vec!["initramfs".to_string()];
        assert_eq!(
            select_manifest_images(&mut images, &["initramfs".to_string()]).unwrap_err(),
            "circular dependency detected in images"
        );
    }

    #[test]
    fn selected_images_build_dependencies_without_unrelated_bundles_and_keep_lock() {
        let project = std::env::temp_dir().join(format!(
            "cargo-scarlet-selected-images-{}",
            std::process::id()
        ));
        fs::create_dir_all(project.join("bsp/.cargo")).unwrap();
        fs::write(
            project.join("bsp/.cargo/config.toml"),
            "[build]\ntarget = \"aarch64-unknown-none\"\n",
        )
        .unwrap();
        fs::write(project.join("payload"), "selected payload").unwrap();
        fs::write(
            project.join("scarlet.toml"),
            r#"
schema_version = 2
[project]
name = "selected-images"
[bsp]
path = "bsp"
package = "scarlet"
[bsp.kernel]
source = { path = "kernel" }
[images.base]
format = "newc"
output = ".scarlet/images/base.cpio"
[[images.base.layers]]
kind = "copy"
source = "payload"
to = "/payload"
[images.initramfs]
format = "newc"
output = ".scarlet/images/initramfs.cpio"
deps = ["base"]
[[images.initramfs.layers]]
kind = "image"
source = "base"
to = "/"
[images.rescue]
format = "newc"
output = ".scarlet/images/rescue.cpio"
[images.rootfs]
format = "ext2"
output = ".scarlet/images/rootfs.ext2"
[[images.rootfs.layers]]
kind = "bundle"
path = "missing-external-project/bundle.toml"
"#,
        )
        .unwrap();
        let rootfs_lock = SectionLock {
            hash: "existing-rootfs-hash".to_string(),
            layers: vec![LayerLock::Copy {
                source: "rootfs-config".to_string(),
                to: "/etc/config".to_string(),
                template: false,
                hash: "config-hash".to_string(),
            }],
            files: vec![FileLock {
                source: "legacy-asset".to_string(),
                to: "/asset".to_string(),
                template: false,
                hash: "legacy-file-hash".to_string(),
            }],
            packages: vec![
                toml::from_str("kind = \"cargo\"\nhash = \"legacy-package-hash\"\n").unwrap(),
            ],
        };
        let old_rootfs_lock = toml::to_string(&rootfs_lock).unwrap();
        save_lock(
            &project,
            &ImageLock {
                sections: BTreeMap::from([("rootfs".to_string(), rootfs_lock)]),
            },
        )
        .unwrap();

        build_manifest_image(
            &project,
            None,
            false,
            Some(project.join("unused-kernel")),
            true,
            false,
            &["initramfs".to_string(), "rescue".to_string()],
        )
        .unwrap();

        for image in ["base", "initramfs", "rescue"] {
            assert!(
                project
                    .join(format!(".scarlet/images/{image}.cpio"))
                    .is_file()
            );
        }
        assert_eq!(
            fs::read_to_string(project.join(".scarlet/staging/initramfs/payload")).unwrap(),
            "selected payload"
        );
        assert!(!project.join(".scarlet/images/rootfs.ext2").exists());
        assert!(!project.join(".scarlet/staging/rootfs").exists());
        let lock = load_lock(&project);
        assert_eq!(lock.sections.len(), 4);
        assert_eq!(
            toml::to_string(&lock.sections["rootfs"]).unwrap(),
            old_rootfs_lock
        );
        // An ordinary build still expands every image and reports the missing bundle.
        assert!(expand_manifest(&project).is_err());
        fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn cli_rejects_removed_offline_option() {
        for subcommand in ["build", "run", "image", "update"] {
            let error = Cli::try_parse_from([
                "cargo-scarlet",
                subcommand,
                "--project",
                "project",
                "--offline",
            ])
            .unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
        }
    }

    #[test]
    fn cli_keeps_project_locked_option() {
        for subcommand in ["build", "run", "image"] {
            let cli = Cli::try_parse_from([
                "cargo-scarlet",
                subcommand,
                "--project",
                "project",
                "--locked",
            ])
            .unwrap();
            assert!(matches!(
                cli.command,
                Commands::Build { locked: true, .. }
                    | Commands::Run { locked: true, .. }
                    | Commands::Image { locked: true, .. }
            ));
        }
    }

    #[test]
    fn cli_new_accepts_lsm_name() {
        let cli = Cli::try_parse_from(["cargo-scarlet", "new", "--lsm", "my-module"]).unwrap();

        match cli.command {
            Commands::New { module, .. } => assert_eq!(module.as_deref(), Some("my-module")),
            _ => panic!("expected new command"),
        }
    }

    #[test]
    fn cli_build_accepts_lsm_path() {
        let cli = Cli::try_parse_from([
            "cargo-scarlet",
            "build",
            "--lsm",
            "modules/my-module",
            "--target",
            "targets/riscv64gc-unknown-none-elf.json",
        ])
        .unwrap();

        match cli.command {
            Commands::Build { module, target, .. } => {
                assert_eq!(module.as_deref(), Some(Path::new("modules/my-module")));
                assert_eq!(
                    target.as_deref(),
                    Some("targets/riscv64gc-unknown-none-elf.json")
                );
            }
            _ => panic!("expected build command"),
        }
    }

    #[test]
    fn cli_help_names_the_loadable_module_option_lsm() {
        for subcommand in ["new", "build"] {
            let help = Cli::try_parse_from(["cargo-scarlet", subcommand, "--help"])
                .unwrap_err()
                .to_string();
            assert!(help.contains("--lsm"));
            assert!(!help.contains("--module"));
        }
    }

    #[test]
    fn local_overrides_replace_scalars_and_preserve_other_keys() {
        let mut manifest: toml::Value = toml::from_str(
            r#"
schema_version = 1

[project]
name = "base"

[kernel.features]
network = true
hypervisor = true

[runner]
command = "base-runner"
"#,
        )
        .unwrap();
        let overrides = toml::from_str(
            r#"
schema_version = 2

[kernel.features]
network = false
profiler = true

[runner]
command = "local-runner"
"#,
        )
        .unwrap();

        merge_toml_into(&mut manifest, overrides);

        assert_eq!(manifest["project"]["name"].as_str(), Some("base"));
        assert_eq!(
            manifest["kernel"]["features"]["network"].as_bool(),
            Some(false)
        );
        assert_eq!(
            manifest["kernel"]["features"]["hypervisor"].as_bool(),
            Some(true)
        );
        assert_eq!(
            manifest["kernel"]["features"]["profiler"].as_bool(),
            Some(true)
        );
        assert_eq!(manifest["runner"]["command"].as_str(), Some("local-runner"));
        assert_eq!(manifest["schema_version"].as_integer(), Some(2));
    }

    #[test]
    fn local_overrides_append_arrays_in_order() {
        let mut manifest: toml::Value = toml::from_str(
            r#"
[[images.rootfs.layers]]
kind = "copy"
source = "base"
to = "/"
"#,
        )
        .unwrap();
        let overrides = toml::from_str(
            r#"
[[images.rootfs.layers]]
kind = "copy"
source = "local"
to = "/"
"#,
        )
        .unwrap();

        merge_toml_into(&mut manifest, overrides);

        let layers = manifest["images"]["rootfs"]["layers"].as_array().unwrap();
        assert_eq!(layers.len(), 2);
        assert_eq!(layers[0]["source"].as_str(), Some("base"));
        assert_eq!(layers[1]["source"].as_str(), Some("local"));
    }

    #[test]
    fn local_overrides_can_change_kernel_feature_representation() {
        let mut manifest: toml::Value = toml::from_str(
            r#"
[bsp.kernel]
features = ["network"]
"#,
        )
        .unwrap();
        let overrides = toml::from_str(
            r#"
[bsp.kernel.features]
network = false
"#,
        )
        .unwrap();

        merge_toml_into(&mut manifest, overrides);

        assert_eq!(
            manifest["bsp"]["kernel"]["features"]["network"].as_bool(),
            Some(false)
        );
    }

    #[test]
    fn cargo_commands_use_project_local_cargo_home() {
        let project = Path::new("/tmp/scarlet-project");
        let command = project_cargo_command(project);
        let cargo_home = command
            .get_envs()
            .find_map(|(key, value)| (key == "CARGO_HOME").then_some(value).flatten());
        let expected = project_cargo_home(project);

        assert_eq!(cargo_home, Some(expected.as_os_str()));
    }

    #[test]
    fn cargo_targets_are_stable_per_package_root_and_isolated_between_roots() {
        let project = Path::new("/tmp/scarlet-project");
        let first = package_cargo_target_dir(project, Path::new("/tmp/source-a"));
        let first_again = package_cargo_target_dir(project, Path::new("/tmp/source-a"));
        let second = package_cargo_target_dir(project, Path::new("/tmp/source-b"));

        assert_eq!(first, first_again);
        assert_ne!(first, second);
        assert!(first.starts_with(project_cargo_target_dir(project)));
    }

    #[test]
    fn manifest_parses_post_image_hook() {
        let manifest: ScarletManifest = toml::from_str(
            r#"
schema_version = 2

[project]
name = "hook-test"

[hooks.post-image]
command = "tools/post-image.sh"
args = ["--verify"]
"#,
        )
        .unwrap();

        let hook = manifest.hooks.post_image.expect("missing post-image hook");
        assert_eq!(hook.command, "tools/post-image.sh");
        assert_eq!(hook.args, ["--verify"]);
    }

    #[cfg(unix)]
    #[test]
    fn post_image_hook_runs_relative_to_project_with_context() {
        let project = std::env::temp_dir().join(format!(
            "cargo-scarlet-post-image-hook-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&project);
        fs::create_dir_all(project.join("tools")).unwrap();
        let hook_path = project.join("tools/post-image.sh");
        let script = "#!/bin/sh\nprintf '%s\\n%s\\n%s\\n%s\\n' \"$PWD\" \"$SCARLET_PROJECT_DIR\" \"$SCARLET_TARGET_TRIPLE\" \"$SCARLET_PROFILE\" > hook.out\nprintf '%s\\n' \"$1\" >> hook.out\n";
        // Another process writes the script. If this one had it open for writing
        // while a parallel test forks, the child would hold it open too, and
        // running it would fail with ETXTBSY.
        let written = Command::new("sh")
            .args(["-c", "printf %s \"$1\" > \"$2\" && chmod 755 \"$2\"", "sh"])
            .arg(script)
            .arg(&hook_path)
            .status()
            .unwrap();
        assert!(written.success());

        let hook = ManifestHook {
            command: "tools/post-image.sh".to_string(),
            args: vec!["argument".to_string()],
        };
        run_post_image_hook(&project, Some(&hook), "aarch64-unknown-scarlet", "release").unwrap();

        let output = fs::read_to_string(project.join("hook.out")).unwrap();
        let (working_dir, context) = output.split_once('\n').unwrap();
        assert_eq!(
            fs::canonicalize(working_dir).unwrap(),
            fs::canonicalize(&project).unwrap()
        );
        assert_eq!(
            context,
            format!(
                "{}\naarch64-unknown-scarlet\nrelease\nargument\n",
                project.display()
            )
        );
        fs::remove_dir_all(&project).unwrap();
    }

    fn metadata_with_kernel_features(features: &[&str]) -> CargoMetadata {
        CargoMetadata {
            packages: vec![CargoMetadataPackage {
                id: "path+file:///kernel#scarlet@0.16.0".to_string(),
                name: "scarlet".to_string(),
                metadata: serde_json::Value::Null,
            }],
            resolve: Some(CargoResolve {
                nodes: vec![CargoResolveNode {
                    id: "path+file:///kernel#scarlet@0.16.0".to_string(),
                    features: features
                        .iter()
                        .map(|feature| (*feature).to_string())
                        .collect(),
                }],
            }),
        }
    }

    #[test]
    fn feature_states_separate_enabled_and_disabled_features() {
        let features = KernelFeatureConfig::States(BTreeMap::from([
            ("hypervisor".to_string(), false),
            ("limine".to_string(), true),
        ]));

        assert_eq!(features.enabled(), vec!["limine"]);
        assert_eq!(features.disabled(), vec!["hypervisor"]);
    }

    #[test]
    fn explicitly_disabled_kernel_feature_rejects_cargo_conflict() {
        let metadata = metadata_with_kernel_features(&["hypervisor", "limine"]);

        let error =
            ensure_disabled_kernel_features(&metadata, "scarlet", &["hypervisor".to_string()])
                .expect_err("hypervisor must conflict");

        assert!(error.contains("hypervisor"));
    }

    #[test]
    fn explicitly_disabled_kernel_feature_allows_absent_feature() {
        let metadata = metadata_with_kernel_features(&["limine"]);

        ensure_disabled_kernel_features(&metadata, "scarlet", &["hypervisor".to_string()])
            .expect("absent hypervisor must be accepted");
    }

    #[test]
    fn lock_source_path_serializes_to_table() {
        let source = LockPackageSource::path("../../user/bin".to_string());
        let lock = PackageLock {
            kind: "cargo".to_string(),
            source: Some(source.clone()),
            git: None,
            git_ref: None,
            resolved_rev: None,
            package: None,
            bin: Some("sh".to_string()),
            lib: None,
            subdir: None,
            features: Vec::new(),
            default_features: None,
            to: "/bin/sh".to_string(),
            output: None,
            hash: "sha256:abc".to_string(),
        };
        let toml_str = toml::to_string_pretty(&lock).unwrap();
        assert!(toml_str.contains("type = \"path\""), "expected type tag");
        assert!(
            toml_str.contains("../../user/bin"),
            "expected relative path"
        );
        assert!(
            !toml_str.contains("/Users/"),
            "should not contain absolute path"
        );

        // Round-trip
        let deserialized: PackageLock = toml::from_str(&toml_str).unwrap();
        assert_eq!(deserialized.source, Some(source));
    }

    #[test]
    fn lock_source_git_serializes_to_table() {
        let source = LockPackageSource::git(
            "https://github.com/example/repo".to_string(),
            "abc123".to_string(),
        );
        let lock = PackageLock {
            kind: "cargo".to_string(),
            source: Some(source.clone()),
            git: Some("https://github.com/example/repo".to_string()),
            git_ref: Some("refs/heads/main".to_string()),
            resolved_rev: Some("abc123".to_string()),
            package: None,
            bin: Some("tool".to_string()),
            lib: None,
            subdir: None,
            features: Vec::new(),
            default_features: None,
            to: "/bin/tool".to_string(),
            output: None,
            hash: "sha256:def".to_string(),
        };
        let toml_str = toml::to_string_pretty(&lock).unwrap();
        assert!(toml_str.contains("type = \"git\""), "expected git type tag");
        assert!(toml_str.contains("https://github.com/example/repo"));

        let deserialized: PackageLock = toml::from_str(&toml_str).unwrap();
        assert_eq!(deserialized.source, Some(source));
    }

    #[test]
    fn lock_legacy_string_source_deserializes() {
        let toml_str = r#"
kind = "cargo"
source = "/Users/someone/absolute/path"
bin = "sh"
hash = "sha256:abc"
"#;
        let lock: PackageLock = toml::from_str(toml_str).unwrap();
        match lock.source {
            Some(LockPackageSource::LegacyPath(s)) => {
                assert_eq!(s, "/Users/someone/absolute/path");
            }
            other => panic!("expected LegacyPath, got {other:?}"),
        }
    }

    #[test]
    fn cdylib_bundle_resolves_and_roundtrips_lock() {
        let bundle: BundleManifest = toml::from_str(
            r#"
[[layers]]
kind = "cargo"
source = "driver"
package = "example-driver"
lib = "custom_driver"
to = "/lib/drivers/custom.so"
"#,
        )
        .unwrap();
        let project = Path::new("/tmp/cargo-scarlet-cdylib");
        let ctx = TemplateContext {
            arch: "aarch64".into(),
            target_triple: "aarch64-unknown-none-elf".into(),
            project: project.display().to_string(),
        };
        let mut layers = Vec::new();
        resolve_layers_into(
            &mut layers,
            &bundle.layers,
            project,
            &ctx,
            &BTreeMap::new(),
            &project.join("cache"),
        )
        .unwrap();
        let ResolvedLayer::Package(mut pkg) = layers.remove(0) else {
            panic!("cargo package")
        };
        assert_eq!(cargo_artifact_name(&pkg).unwrap(), "libcustom_driver.so");
        let lock = package_input_lock(project, &pkg, "sha256:test".into()).unwrap();
        let layer = package_lock_to_layer(lock);
        let encoded = toml::to_string(&layer).unwrap();
        assert!(encoded.contains("lib = \"custom_driver\""));
        let decoded: LayerLock = toml::from_str(&encoded).unwrap();
        let section = SectionLock {
            layers: vec![decoded],
            hash: String::new(),
            files: vec![],
            packages: vec![],
        };
        let lock = section.package_locks().next().unwrap();
        assert!(package_lock_matches_input(project, &lock, &pkg).unwrap());
        pkg.lib = Some("different_driver".into());
        assert!(!package_lock_matches_input(project, &lock, &pkg).unwrap());
        assert!(
            find_package_lock_for_input(project, &section, &pkg)
                .unwrap()
                .is_none()
        );
        pkg.lib = None;
        assert!(!package_lock_matches_input(project, &lock, &pkg).unwrap());
        assert_eq!(cargo_artifact_name(&pkg).unwrap(), "example-driver");
    }

    #[test]
    fn cdylib_rejects_conflicting_and_path_selectors() {
        assert!(validate_cargo_selectors(Some("tool"), Some("driver")).is_err());
        for name in [
            "",
            "../driver",
            "/driver",
            "driver.so",
            "driver-name",
            "a/b",
        ] {
            assert!(
                validate_cargo_selectors(None, Some(name)).is_err(),
                "{name}"
            );
        }
        assert!(validate_cargo_selectors(None, Some("driver_a618")).is_ok());
        assert!(validate_cargo_selectors(Some("tool"), None).is_ok());
    }

    #[test]
    fn bundle_cargo_layer_accepts_feature_controls() {
        let toml_str = r#"
[[layers]]
kind = "cargo"
source = "../../user/video_player"
package = "video_player"
bin = "video_player"
default-features = false
features = ["h264-stateful-hw", "mp4-aac"]
replace = true
to = "/system/scarlet/bin/video_player"
"#;
        let bundle: BundleManifest = toml::from_str(toml_str).unwrap();
        let ManifestLayer::Cargo {
            features,
            default_features,
            replace,
            architectures,
            ..
        } = &bundle.layers[0]
        else {
            panic!("expected cargo layer");
        };

        assert_eq!(default_features, &Some(false));
        assert!(*replace);
        assert!(architectures.is_empty());
        assert_eq!(
            features,
            &vec!["h264-stateful-hw".to_string(), "mp4-aac".to_string()]
        );
    }

    #[test]
    fn bundle_cargo_layer_accepts_git_subdir() {
        let toml_str = r#"
[[layers]]
kind = "cargo"
source = { git = "https://github.com/example/widgets" }
subdir = "examples/widget-factory"
package = "widget-factory"
bin = "widget-factory"
to = "/bin/widget-factory"
"#;
        let bundle: BundleManifest = toml::from_str(toml_str).unwrap();
        let ManifestLayer::Cargo { subdir, .. } = &bundle.layers[0] else {
            panic!("expected cargo layer");
        };

        assert_eq!(subdir.as_deref(), Some("examples/widget-factory"));
    }

    #[test]
    fn cargo_layer_filters_by_target_architecture() {
        let toml_str = r#"
[[layers]]
kind = "cargo"
source = "user/scarlet-ld"
package = "scarlet-ld"
bin = "scarlet-ld"
architectures = ["aarch64", "riscv64"]
to = "/bin/scarlet-ld"
"#;
        let bundle: BundleManifest = toml::from_str(toml_str).unwrap();
        let images = BTreeMap::new();

        let aarch64 = TemplateContext {
            arch: "aarch64".to_string(),
            target_triple: "aarch64-unknown-none-elf".to_string(),
            project: "test".to_string(),
        };
        let resolved =
            resolve_layers(&bundle.layers, Path::new("/tmp/scarlet"), &aarch64, &images).unwrap();
        assert_eq!(resolved.len(), 1);

        let riscv32 = TemplateContext {
            arch: "riscv32".to_string(),
            target_triple: "riscv32imafdc-unknown-none-elf".to_string(),
            project: "test".to_string(),
        };
        let resolved =
            resolve_layers(&bundle.layers, Path::new("/tmp/scarlet"), &riscv32, &images).unwrap();
        assert!(resolved.is_empty());
    }

    #[test]
    fn cargo_layer_replace_removes_previous_same_destination() {
        let layers = vec![
            ManifestLayer::Cargo {
                source: PackageSource::Path("user/video_player".to_string()),
                subdir: None,
                package: Some("video_player".to_string()),
                bin: Some("video_player".to_string()),
                lib: None,
                features: vec!["h264-stateful-hw".to_string(), "mp4-aac".to_string()],
                default_features: Some(false),
                replace: false,
                architectures: Vec::new(),
                to: "/system/scarlet/bin/video_player".to_string(),
            },
            ManifestLayer::Cargo {
                source: PackageSource::Path("user/video_player".to_string()),
                subdir: None,
                package: Some("video_player".to_string()),
                bin: Some("video_player".to_string()),
                lib: None,
                features: vec![
                    "h264-stateful-hw".to_string(),
                    "h264-stateless-hw".to_string(),
                    "mp4-aac".to_string(),
                ],
                default_features: Some(false),
                replace: true,
                architectures: Vec::new(),
                to: "/system/scarlet/bin/video_player".to_string(),
            },
        ];
        let ctx = TemplateContext {
            arch: "aarch64".to_string(),
            target_triple: "aarch64-unknown-none-elf".to_string(),
            project: "test".to_string(),
        };
        let images = BTreeMap::new();

        let resolved = resolve_layers(&layers, Path::new("/tmp/scarlet"), &ctx, &images).unwrap();
        let packages: Vec<_> = resolved
            .iter()
            .filter_map(|layer| match layer {
                ResolvedLayer::Package(pkg) => Some(pkg),
                _ => None,
            })
            .collect();

        assert_eq!(packages.len(), 1);
        assert_eq!(
            packages[0].features,
            vec![
                "h264-stateful-hw".to_string(),
                "h264-stateless-hw".to_string(),
                "mp4-aac".to_string(),
            ]
        );
    }

    #[test]
    fn nested_bundle_cargo_replace_removes_previous_destination() {
        let temp = std::env::temp_dir().join(format!(
            "cargo-scarlet-nested-replace-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(temp.join("bundles/desktop")).unwrap();
        fs::create_dir_all(temp.join("bundles/experimental")).unwrap();
        fs::write(
            temp.join("bundles/desktop/bundle.toml"),
            r#"
[[layers]]
kind = "cargo"
source = "../../user/video_player"
package = "video_player"
bin = "video_player"
default-features = false
features = ["av1-stateful-hw", "h264-stateful-hw", "mp4-aac"]
to = "/system/scarlet/bin/video_player"
"#,
        )
        .unwrap();
        fs::write(
            temp.join("bundles/experimental/bundle.toml"),
            r#"
[[layers]]
kind = "cargo"
source = "../../user/video_player"
package = "video_player"
bin = "video_player"
default-features = false
features = ["av1-stateful-hw", "h264-stateful-hw", "h264-stateless-hw", "mp4-aac"]
replace = true
to = "/system/scarlet/bin/video_player"
"#,
        )
        .unwrap();

        let layers = vec![
            ManifestLayer::Bundle {
                path: Some("bundles/desktop/bundle.toml".to_string()),
                source: None,
                subdir: None,
                bundle: None,
            },
            ManifestLayer::Bundle {
                path: Some("bundles/experimental/bundle.toml".to_string()),
                source: None,
                subdir: None,
                bundle: None,
            },
        ];
        let ctx = TemplateContext {
            arch: "aarch64".to_string(),
            target_triple: "aarch64-unknown-none-elf".to_string(),
            project: "test".to_string(),
        };
        let images = BTreeMap::new();

        let resolved = resolve_layers(&layers, &temp, &ctx, &images).unwrap();
        let packages: Vec<_> = resolved
            .iter()
            .filter_map(|layer| match layer {
                ResolvedLayer::Package(pkg) => Some(pkg),
                _ => None,
            })
            .collect();

        assert_eq!(packages.len(), 1);
        assert_eq!(
            packages[0].features,
            vec![
                "av1-stateful-hw".to_string(),
                "h264-stateful-hw".to_string(),
                "h264-stateless-hw".to_string(),
                "mp4-aac".to_string(),
            ]
        );

        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn package_lock_matches_all_input_fields() {
        let project = Path::new("/Users/foo/project");
        let lock = PackageLock {
            kind: "cargo".to_string(),
            source: Some(LockPackageSource::path("src".to_string())),
            git: None,
            git_ref: None,
            resolved_rev: None,
            package: Some("apps".to_string()),
            bin: Some("sh".to_string()),
            lib: None,
            subdir: Some("apps".to_string()),
            features: vec!["h264-stateful-hw".to_string()],
            default_features: Some(false),
            to: "/bin/sh".to_string(),
            output: None,
            hash: String::new(),
        };
        let mut pkg = ResolvedPackage {
            kind: Some("cargo".to_string()),
            source: Some(PackageSource::Path("src".to_string())),
            local_source: Some(project.join("src")),
            resolved_rev: None,
            package_name: Some("apps".to_string()),
            bin: Some("sh".to_string()),
            lib: None,
            subdir: Some("apps".to_string()),
            features: vec!["h264-stateful-hw".to_string()],
            default_features: Some(false),
            from: None,
            to: "/bin/sh".to_string(),
            output: None,
        };

        assert!(package_lock_matches_input(project, &lock, &pkg).unwrap());

        pkg.to = "/usr/bin/sh".to_string();
        assert!(!package_lock_matches_input(project, &lock, &pkg).unwrap());
        pkg.to = "/bin/sh".to_string();
        pkg.features = vec!["vp9-stateless-hw".to_string()];
        assert!(!package_lock_matches_input(project, &lock, &pkg).unwrap());
        pkg.features = vec!["h264-stateful-hw".to_string()];
        pkg.subdir = Some("other-apps".to_string());
        assert!(!package_lock_matches_input(project, &lock, &pkg).unwrap());
    }

    #[test]
    fn package_build_root_uses_safe_subdir() {
        let source = std::env::temp_dir().join(format!(
            "cargo-scarlet-package-subdir-test-{}",
            std::process::id()
        ));
        let build_root = source.join("examples/widget-factory");
        let _ = fs::remove_dir_all(&source);
        fs::create_dir_all(&build_root).unwrap();
        fs::write(
            build_root.join("Cargo.toml"),
            "[package]\nname = \"test\"\n",
        )
        .unwrap();

        let mut pkg = ResolvedPackage {
            kind: Some("cargo".to_string()),
            source: Some(PackageSource::Path(source.to_string_lossy().to_string())),
            local_source: Some(source.clone()),
            resolved_rev: None,
            package_name: Some("test".to_string()),
            bin: Some("test".to_string()),
            lib: None,
            subdir: Some("examples/widget-factory".to_string()),
            features: Vec::new(),
            default_features: None,
            from: None,
            to: "/bin/test".to_string(),
            output: None,
        };

        assert_eq!(package_build_root(&pkg).unwrap(), build_root);
        pkg.subdir = Some("../outside".to_string());
        assert!(package_build_root(&pkg).is_err());

        fs::remove_dir_all(source).unwrap();
    }

    #[test]
    fn copy_lock_matches_destination_and_template() {
        let lock = FileLock {
            source: "https://example.com/archive.tar".to_string(),
            to: "/opt/archive.tar".to_string(),
            template: false,
            hash: "sha256:abc".to_string(),
        };
        let mut file = ResolvedFile {
            source: FileSource::Url("https://example.com/archive.tar".to_string()),
            to: "/opt/archive.tar".to_string(),
            template: false,
        };

        assert!(copy_lock_matches_input(&lock, &file));

        file.template = true;
        assert!(!copy_lock_matches_input(&lock, &file));
    }

    #[test]
    fn copy_layer_creates_intermediate_directories() {
        let temp = std::env::temp_dir().join(format!(
            "cargo-scarlet-copy-layer-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        let source = temp.join("source");
        let staging = temp.join("staging");
        let cache = temp.join("cache");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&staging).unwrap();

        let file = ResolvedFile {
            source: FileSource::Local(source),
            to: "/data/config/system/linux-aarch64".to_string(),
            template: true,
        };
        let tpl_ctx = TemplateContext {
            arch: "aarch64".to_string(),
            target_triple: "aarch64-unknown-none-elf".to_string(),
            project: "test".to_string(),
        };
        let mut layer_locks = Vec::new();

        apply_copy_layer(
            &file,
            &staging,
            &cache,
            None,
            &tpl_ctx,
            &mut layer_locks,
            &mut CompositionMetadata::default(),
        )
        .unwrap();

        assert!(staging.join("data/config/system/linux-aarch64").is_dir());
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn copy_dir_replaces_existing_dangling_symlink() {
        let temp =
            std::env::temp_dir().join(format!("cargo-scarlet-symlink-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp);
        let source = temp.join("source");
        let dest = temp.join("dest");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&dest).unwrap();
        std::os::unix::fs::symlink("/missing-target", source.join("udevadm")).unwrap();
        std::os::unix::fs::symlink("/old-missing-target", dest.join("udevadm")).unwrap();

        copy_dir_recursive(&source, &dest).unwrap();

        assert_eq!(
            fs::read_link(dest.join("udevadm")).unwrap(),
            Path::new("/missing-target")
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn newc_writer_preserves_symlinks() {
        let temp = std::env::temp_dir().join(format!(
            "cargo-scarlet-newc-symlink-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        let staging = temp.join("staging");
        fs::create_dir_all(staging.join("bin")).unwrap();
        std::os::unix::fs::symlink("busybox", staging.join("bin/sh")).unwrap();
        let output = temp.join("initramfs.cpio");

        build_initramfs_newc_from_staging(&staging, &output, 0).unwrap();
        let archive = fs::read(&output).unwrap();
        let name = b"bin/sh\0";
        let name_pos = archive
            .windows(name.len())
            .position(|window| window == name)
            .expect("symlink path missing from archive");
        let header_start = name_pos - 110;
        let header = core::str::from_utf8(&archive[header_start..header_start + 110]).unwrap();

        let mode = u32::from_str_radix(&header[14..22], 16).unwrap();
        assert_eq!(mode & 0o170000, 0o120000);
        assert_eq!(&header[54..62], "00000007");
        assert!(
            archive
                .windows(b"busybox".len())
                .any(|window| window == b"busybox")
        );

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn ext2_minimum_size_preserves_auto_growth_and_rejects_overflow() {
        assert_eq!(ext2_size_kib(0, None, None).unwrap(), 65536);
        assert_eq!(
            ext2_size_kib(2 * 1024 * 1024, Some(8192), None).unwrap(),
            8 * 1024 * 1024
        );
        // A minimum must never truncate an image whose contents need more space.
        assert_eq!(
            ext2_size_kib(9 * 1024 * 1024, Some(8192), None).unwrap(),
            ext2_size_kib(9 * 1024 * 1024, None, None).unwrap()
        );
        assert_eq!(ext2_size_kib(0, Some(65), None).unwrap(), 80 * 1024);
        assert!(ext2_size_kib(0, Some(0), None).is_err());
        assert!(ext2_size_kib(0, Some(u64::MAX), None).is_err());
        assert!(ext2_size_kib(u64::MAX, None, None).is_err());
        assert!(ext2_size_kib(0, Some(i64::MAX as u64 / (1024 * 1024)), None).is_err());
    }

    #[test]
    fn ext2_fixed_size_is_exact_and_rejects_conflicting_settings() {
        // A fixed size is neither rounded to 16 MiB nor grown from source size.
        assert_eq!(ext2_size_kib(0, None, Some(65)).unwrap(), 65 * 1024);
        assert_eq!(
            ext2_size_kib(9 * 1024 * 1024, None, Some(8192)).unwrap(),
            8 * 1024 * 1024
        );
        assert!(ext2_size_kib(0, Some(8192), Some(8192)).is_err());
        assert!(ext2_size_kib(0, None, Some(0)).is_err());
        assert!(ext2_size_kib(0, None, Some(u64::MAX)).is_err());
        assert!(ext2_size_kib(0, None, Some(i64::MAX as u64 / (1024 * 1024) + 1)).is_err());
    }

    #[test]
    fn image_size_and_metadata_invalidate_cache() {
        let mut legacy = Sha256::new();
        legacy.update(b"format=ext2\nstaging=unchanged\nmetadata=metadata-a\n");
        assert_eq!(
            image_content_hash("ext2", "unchanged", "metadata-a", None, None),
            format!("sha256:{}", hex::encode(legacy.finalize()))
        );
        assert_ne!(
            image_content_hash("ext2", "unchanged", "metadata-a", None, None),
            image_content_hash("ext2", "unchanged", "metadata-b", None, None)
        );
        for format in ["ext2", "gpt-ext2"] {
            assert_ne!(
                image_content_hash(format, "unchanged", "metadata-a", Some(8192), None),
                image_content_hash(format, "unchanged", "metadata-a", None, Some(8192))
            );
            assert_ne!(
                image_content_hash(format, "unchanged", "metadata-a", None, Some(4096)),
                image_content_hash(format, "unchanged", "metadata-a", None, Some(8192))
            );
            assert_ne!(
                image_content_hash(format, "unchanged", "metadata-a", None, None),
                image_content_hash(format, "unchanged", "metadata-a", Some(8192), None)
            );
            assert_ne!(
                image_content_hash(format, "unchanged", "metadata-a", Some(4096), None),
                image_content_hash(format, "unchanged", "metadata-a", Some(8192), None)
            );
        }
    }

    #[test]
    fn fixed_ext2_image_has_requested_filesystem_capacity() {
        if !command_exists("mke2fs") {
            eprintln!("skipping fixed ext2 image test: mke2fs not found");
            return;
        }
        let temp = std::env::temp_dir().join(format!(
            "cargo-scarlet-fixed-ext2-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        let staging = temp.join("staging");
        fs::create_dir_all(staging.join("etc")).unwrap();
        fs::write(staging.join("etc/issue"), "Scarlet\n").unwrap();
        let output = temp.join("rootfs.ext2");
        build_ext2_from_staging(
            &staging,
            &output,
            "rootfs",
            Ext2Options {
                size_mib: Some(65),
                ..Default::default()
            },
        )
        .unwrap();
        let mut file = fs::File::open(&output).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 65 * 1024 * 1024);
        file.seek(SeekFrom::Start(1024)).unwrap();
        let mut superblock = [0u8; 1024];
        file.read_exact(&mut superblock).unwrap();
        let blocks = u32::from_le_bytes(superblock[4..8].try_into().unwrap()) as u64;
        let block_size = 1024u64 << u32::from_le_bytes(superblock[24..28].try_into().unwrap());
        assert_eq!(blocks * block_size, 65 * 1024 * 1024);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn ext2_metadata_preserves_owners_2038_mtime_special_mode_and_binary_xattrs() {
        if !command_exists("mke2fs") || !command_exists("debugfs") {
            eprintln!("skipping ext2 metadata test: mke2fs/debugfs not found");
            return;
        }
        let temp = archive_test_dir("ext2-metadata");
        let staging = temp.join("staging");
        fs::create_dir_all(staging.join("etc")).unwrap();
        fs::write(staging.join("etc/failed"), b"x").unwrap();
        let capability = vec![0, 0, 0, 2, 0x20, 0, 0, 0, 0xff];
        let mut metadata = CompositionMetadata::default();
        metadata
            .set_entry(
                PathBuf::from("etc/failed"),
                NodeMetadata {
                    uid: 1234,
                    gid: 2345,
                    mode: 0o104755,
                    mtime_sec: 2_147_483_648,
                    mtime_nsec: 250_000_000,
                    xattrs: BTreeMap::from([
                        ("security.capability".to_string(), capability.clone()),
                        ("user.scarlet".to_string(), vec![0, 0xff, 7]),
                    ]),
                    inferred: false,
                },
            )
            .unwrap();
        let output = temp.join("rootfs.ext2");
        build_ext2_from_staging(
            &staging,
            &output,
            "rootfs",
            Ext2Options {
                metadata: Some(&metadata),
                min_size_mib: Some(16),
                ..Default::default()
            },
        )
        .unwrap();

        let stat = Command::new("debugfs")
            .args(["-R", "stat \"/etc/failed\"", output.to_str().unwrap()])
            .output()
            .unwrap();
        let stat_text = String::from_utf8_lossy(&stat.stdout);
        assert!(stat.status.success(), "{stat_text}");
        assert!(stat_text.contains("User:  1234"), "{stat_text}");
        assert!(stat_text.contains("Group:  2345"), "{stat_text}");
        let mode = stat_text
            .lines()
            .find_map(|line| line.split_once("Mode:").map(|(_, value)| value))
            .and_then(|value| value.split_whitespace().next())
            .and_then(|value| u32::from_str_radix(value, 8).ok())
            .expect("ext2 mode");
        assert_eq!(mode, 0o4755);
        assert!(
            stat_text.contains("mtime: 0x80000000:3b9aca01"),
            "{stat_text}"
        );

        for (name, expected) in [
            ("security.capability", capability.as_slice()),
            ("user.scarlet", &[0, 0xff, 7][..]),
        ] {
            let value = temp.join(format!("{name}.xattr"));
            let dump = Command::new("debugfs")
                .args([
                    "-R",
                    &format!(
                        "ea_get -f \"{}\" \"/etc/failed\" \"{name}\"",
                        value.display()
                    ),
                    output.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert!(dump.status.success());
            assert_eq!(fs::read(value).unwrap(), expected, "{name}");
        }

        let mut missing = CompositionMetadata::default();
        missing
            .set_entry(
                PathBuf::from("etc/missing"),
                NodeMetadata::directory(1, 2, 0o755),
            )
            .unwrap();
        let error = apply_ext2_metadata(&output, &missing, None)
            .expect_err("debugfs lookup errors must not be ignored");
        assert!(error.contains("File not found"), "{error}");
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn gpt_ext2_image_contains_root_partition() {
        if !command_exists("mke2fs") {
            eprintln!("skipping gpt-ext2 image test: mke2fs not found");
            return;
        }

        let temp = std::env::temp_dir().join(format!(
            "cargo-scarlet-gpt-ext2-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        let staging = temp.join("staging");
        fs::create_dir_all(staging.join("etc")).unwrap();
        fs::write(staging.join("etc/issue"), "Scarlet\n").unwrap();
        let output = temp.join("rootfs.img");

        build_gpt_ext2_from_staging(
            &staging,
            &output,
            "rootfs",
            Ext2Options {
                min_size_mib: Some(128),
                ..Default::default()
            },
        )
        .unwrap();

        let disk = gpt::GptConfig::new().open(&output).unwrap();
        let partition = disk.partitions().get(&1).expect("missing partition 1");
        assert_eq!(partition.name, "SCARLET_ROOT");
        assert_eq!(partition.first_lba, GPT_FIRST_PARTITION_LBA);
        assert_eq!(partition.part_type_guid, gpt::partition_types::LINUX_FS);
        assert_eq!(
            (partition.last_lba - partition.first_lba + 1) * GPT_SECTOR_SIZE,
            128 * 1024 * 1024
        );

        let image_size = fs::metadata(&output).unwrap().len();
        assert!(image_size > partition.last_lba * GPT_SECTOR_SIZE);

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn gpt_image_composes_partition_payloads() {
        let temp = std::env::temp_dir().join(format!(
            "cargo-scarlet-gpt-compose-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        let images_dir = temp.join("images");
        fs::create_dir_all(&images_dir).unwrap();
        fs::write(images_dir.join("boot.img"), b"boot-payload").unwrap();
        fs::write(images_dir.join("rootfs.ext2"), b"root-payload").unwrap();

        let mut images = BTreeMap::new();
        images.insert(
            "boot".to_string(),
            ManifestImageSection {
                output: Some("images/boot.img".to_string()),
                ..Default::default()
            },
        );
        images.insert(
            "rootfs".to_string(),
            ManifestImageSection {
                output: Some("images/rootfs.ext2".to_string()),
                ..Default::default()
            },
        );
        let partitions = vec![
            ManifestGptPartition {
                source: "boot".to_string(),
                name: "SCARLET_BOOT".to_string(),
                type_name: "efi-system".to_string(),
                flags: 0,
                alignment_lba: None,
            },
            ManifestGptPartition {
                source: "rootfs".to_string(),
                name: "SCARLET_ROOT".to_string(),
                type_name: "linux-filesystem".to_string(),
                flags: 0,
                alignment_lba: None,
            },
        ];
        let output = images_dir.join("disk.img");

        build_gpt_image_from_partitions(&temp, &images, &partitions, &output, "disk", None)
            .unwrap();

        let disk = gpt::GptConfig::new().open(&output).unwrap();
        let boot = disk.partitions().get(&1).expect("missing boot partition");
        assert_eq!(boot.name, "SCARLET_BOOT");
        assert_eq!(boot.first_lba, GPT_FIRST_PARTITION_LBA);
        assert_eq!(boot.part_type_guid, gpt::partition_types::EFI);
        let root = disk.partitions().get(&2).expect("missing root partition");
        assert_eq!(root.name, "SCARLET_ROOT");
        assert_eq!(root.first_lba, GPT_FIRST_PARTITION_LBA * 2);
        assert_eq!(root.part_type_guid, gpt::partition_types::LINUX_FS);

        let mut disk_file = fs::File::open(&output).unwrap();
        let mut boot_payload = vec![0; b"boot-payload".len()];
        disk_file
            .seek(SeekFrom::Start(boot.first_lba * GPT_SECTOR_SIZE))
            .unwrap();
        disk_file.read_exact(&mut boot_payload).unwrap();
        assert_eq!(&boot_payload, b"boot-payload");

        let mut root_payload = vec![0; b"root-payload".len()];
        disk_file
            .seek(SeekFrom::Start(root.first_lba * GPT_SECTOR_SIZE))
            .unwrap();
        disk_file.read_exact(&mut root_payload).unwrap();
        assert_eq!(&root_payload, b"root-payload");

        let _ = fs::remove_dir_all(&temp);
    }

    fn command_exists(command: &str) -> bool {
        Command::new("sh")
            .arg("-c")
            .arg(format!("command -v {command} >/dev/null 2>&1"))
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    #[test]
    fn image_stamp_must_match_hash_and_output() {
        let temp = std::env::temp_dir().join(format!(
            "cargo-scarlet-image-stamp-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).unwrap();
        let output = temp.join("images/rootfs.ext2");
        fs::create_dir_all(output.parent().unwrap()).unwrap();
        fs::write(&output, b"rootfs").unwrap();

        let lock = SectionLock {
            hash: "sha256:new".to_string(),
            layers: Vec::new(),
            files: Vec::new(),
            packages: Vec::new(),
        };

        assert!(!image_output_is_current(
            &temp,
            "rootfs",
            &output,
            "sha256:new",
            Some(&lock)
        ));

        write_image_stamp(&temp, "rootfs", &output, "sha256:new").unwrap();
        assert!(image_output_is_current(
            &temp,
            "rootfs",
            &output,
            "sha256:new",
            Some(&lock)
        ));
        assert!(!image_output_is_current(
            &temp,
            "rootfs",
            &output,
            "sha256:old",
            Some(&lock)
        ));
        assert!(!image_output_is_current(
            &temp,
            "rootfs",
            &temp.join("images/other.ext2"),
            "sha256:new",
            Some(&lock)
        ));

        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn normalize_path_lexically_cleans_dots() {
        let input = Path::new("/Users/foo/projects/riscv64/../../bundles/base/../../user/bin");
        let normalized = normalize_path_lexically(input);
        assert_eq!(normalized, Path::new("/Users/foo/user/bin"));
    }

    #[test]
    fn pathdiff_produces_stable_relative() {
        let project = Path::new("/Users/foo/projects/riscv64-limine-full");
        let source = Path::new("/Users/foo/user/bin");
        let relative = pathdiff(source, project).unwrap();
        assert_eq!(relative, Path::new("../../user/bin"));
    }

    #[test]
    fn git_bundle_source_recursively_expands_nested_layers() {
        if !Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            eprintln!("skipping: git binary not available");
            return;
        }
        fn run_git(dir: &Path, args: &[&str]) {
            let status = Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed in {}", dir.display());
        }

        let temp = std::env::temp_dir().join(format!(
            "cargo-scarlet-git-bundle-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        let project = temp.join("project");
        let repo = temp.join("bundle-repo");
        fs::create_dir_all(repo.join("bundles/base/fs")).unwrap();
        fs::create_dir_all(repo.join("bundles/desktop")).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::write(repo.join("bundles/base/fs/.keep"), "").unwrap();
        fs::write(
            repo.join("bundles/base/bundle.toml"),
            r#"
[[layers]]
kind = "copy"
source = "fs"
to = "/"
"#,
        )
        .unwrap();
        fs::write(
            repo.join("bundles/desktop/bundle.toml"),
            r#"
[[layers]]
kind = "bundle"
path = "../base/bundle.toml"
"#,
        )
        .unwrap();
        run_git(&repo, &["init", "--quiet"]);
        run_git(&repo, &["config", "user.email", "test@example.com"]);
        run_git(&repo, &["config", "user.name", "cargo-scarlet test"]);
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "--quiet", "-m", "bundle test"]);
        let revision = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();

        let manifest = format!(
            r#"
[[layers]]
kind = "bundle"
source = {{ git = "{}", rev = "{}" }}
subdir = "bundles/desktop"
"#,
            repo.display(),
            revision.trim()
        );
        let bundle: BundleManifest = toml::from_str(&manifest).unwrap();
        let ctx = TemplateContext {
            arch: "aarch64".to_string(),
            target_triple: "aarch64-unknown-none-elf".to_string(),
            project: "test".to_string(),
        };
        let images = BTreeMap::new();

        let resolved = resolve_layers(&bundle.layers, &project, &ctx, &images).unwrap();
        assert_eq!(resolved.len(), 1);
        match &resolved[0] {
            ResolvedLayer::Copy(ResolvedFile {
                source: FileSource::Local(path),
                ..
            }) => {
                let path = fs::canonicalize(path).unwrap();
                let git_cache_dir = fs::canonicalize(project.join(".scarlet/cache/git")).unwrap();
                assert!(path.starts_with(git_cache_dir));
                assert!(path.ends_with(Path::new("bundles/base/fs")));
            }
            _ => panic!("expected copy layer from nested git bundle"),
        }

        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn bundle_layer_expands_in_place() {
        let temp = std::env::temp_dir().join(format!("cargo-scarlet-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(temp.join("bundle")).unwrap();
        fs::write(
            temp.join("bundle/bundle.toml"),
            r#"
[[layers]]
kind = "copy"
source = "fs"
to = "/"
"#,
        )
        .unwrap();

        let layers = vec![
            ManifestLayer::Bundle {
                path: Some("bundle/bundle.toml".to_string()),
                source: None,
                subdir: None,
                bundle: None,
            },
            ManifestLayer::Copy {
                source: "rootfs".to_string(),
                to: "/".to_string(),
                template: false,
            },
        ];
        let ctx = TemplateContext {
            arch: "aarch64".to_string(),
            target_triple: "aarch64-unknown-none-elf".to_string(),
            project: "test".to_string(),
        };
        let images = BTreeMap::new();

        let resolved = resolve_layers(&layers, &temp, &ctx, &images).unwrap();
        assert_eq!(resolved.len(), 2);
        match &resolved[0] {
            ResolvedLayer::Copy(file) => match &file.source {
                FileSource::Local(path) => assert_eq!(path, &temp.join("bundle/fs")),
                other => panic!("expected local source, got {other:?}"),
            },
            _ => panic!("expected first layer to be bundle copy"),
        }
        match &resolved[1] {
            ResolvedLayer::Copy(file) => match &file.source {
                FileSource::Local(path) => assert_eq!(path, &temp.join("rootfs")),
                other => panic!("expected local source, got {other:?}"),
            },
            _ => panic!("expected second layer to be project copy"),
        }

        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn limine_hash_includes_extra_package_destination_source_and_contents() {
        let temp = std::env::temp_dir().join(format!(
            "cargo-scarlet-limine-package-hash-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).unwrap();
        let kernel = temp.join("kernel.elf");
        let initramfs = temp.join("initramfs.cpio");
        let overlay = temp.join("apple-avd.dtbo");
        fs::write(&kernel, b"kernel").unwrap();
        fs::write(&initramfs, b"initramfs").unwrap();
        fs::write(&overlay, b"first overlay").unwrap();

        let package = PluginRequestPackage {
            source: overlay.display().to_string(),
            to: "/boot/apple-avd.dtbo".to_string(),
        };
        let first = limine_image_hash("", &kernel, &initramfs, None, &[package], true).unwrap();
        fs::write(&overlay, b"changed overlay").unwrap();
        let changed_contents = limine_image_hash(
            "",
            &kernel,
            &initramfs,
            None,
            &[PluginRequestPackage {
                source: overlay.display().to_string(),
                to: "/boot/apple-avd.dtbo".to_string(),
            }],
            true,
        )
        .unwrap();
        assert_ne!(first, changed_contents);

        let changed_destination = limine_image_hash(
            "",
            &kernel,
            &initramfs,
            None,
            &[PluginRequestPackage {
                source: overlay.display().to_string(),
                to: "/boot/avd.dtbo".to_string(),
            }],
            true,
        )
        .unwrap();
        assert_ne!(changed_contents, changed_destination);

        let copied_overlay = temp.join("copied.dtbo");
        fs::write(&copied_overlay, b"changed overlay").unwrap();
        let changed_source = limine_image_hash(
            "",
            &kernel,
            &initramfs,
            None,
            &[PluginRequestPackage {
                source: copied_overlay.display().to_string(),
                to: "/boot/avd.dtbo".to_string(),
            }],
            true,
        )
        .unwrap();
        assert_ne!(changed_destination, changed_source);

        fs::remove_dir_all(&temp).unwrap();
    }

    fn archive_test_dir(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "cargo-scarlet-{name}-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn sha256_bytes(bytes: &[u8]) -> String {
        format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
    }

    fn tar_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Cursor;

        let mut builder = tar::Builder::new(Vec::new());
        for (path, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_uid(0);
            header.set_gid(0);
            header.set_mtime(0);
            header.set_cksum();
            builder
                .append_data(&mut header, path, Cursor::new(content.to_vec()))
                .unwrap();
        }
        builder.finish().unwrap();
        builder.into_inner().unwrap()
    }

    fn tar_with_metadata() -> Vec<u8> {
        use std::io::Cursor;

        let mut builder = tar::Builder::new(Vec::new());
        builder
            .append_pax_extensions([
                ("uid", b"501".as_slice()),
                ("gid", b"502".as_slice()),
                ("hdrcharset", b"BINARY".as_slice()),
                (
                    "SCHILY.xattr.security.selinux",
                    b"u:object_r:system_file:s0".as_slice(),
                ),
            ])
            .unwrap();
        let mut root = tar::Header::new_gnu();
        root.set_entry_type(tar::EntryType::dir());
        root.set_size(0);
        root.set_mode(0o750);
        root.set_uid(0);
        root.set_gid(0);
        root.set_mtime(0);
        root.set_cksum();
        builder
            .append_data(&mut root, "pkg/", Cursor::new(Vec::<u8>::new()))
            .unwrap();

        let capability = [0, 0, 0, 2, 0x20, 0, 0, 0, 0xff];
        builder
            .append_pax_extensions([
                ("uid", b"1234".as_slice()),
                ("gid", b"2345".as_slice()),
                ("mtime", b"1.25".as_slice()),
                ("hdrcharset", b"BINARY".as_slice()),
                ("SCHILY.xattr.security.capability", capability.as_slice()),
            ])
            .unwrap();
        let mut file = tar::Header::new_gnu();
        file.set_size(3);
        file.set_mode(0o4755);
        file.set_uid(0);
        file.set_gid(0);
        file.set_mtime(0);
        file.set_cksum();
        builder
            .append_data(&mut file, "pkg/etc/cap", Cursor::new(b"cap"))
            .unwrap();

        builder
            .append_pax_extensions([
                ("hdrcharset", b"BINARY".as_slice()),
                ("SCHILY.xattr.security.capability", capability.as_slice()),
            ])
            .unwrap();
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::hard_link());
        link.set_size(0);
        link.set_mode(0o4755);
        link.set_uid(0);
        link.set_gid(0);
        link.set_mtime(0);
        link.set_link_name("pkg/etc/cap").unwrap();
        link.set_cksum();
        builder
            .append_data(&mut link, "pkg/etc/cap-link", Cursor::new(Vec::<u8>::new()))
            .unwrap();
        builder.finish().unwrap();
        builder.into_inner().unwrap()
    }

    fn tar_bytes_with_raw_path(path: &str, content: &[u8]) -> Vec<u8> {
        let mut bytes = tar_bytes(&[("safe", content)]);
        assert!(path.len() < 100);
        bytes[..100].fill(0);
        bytes[..path.len()].copy_from_slice(path.as_bytes());
        update_tar_header_checksum(&mut bytes);
        bytes
    }

    fn tar_bytes_with_raw_type(entry_type: u8) -> Vec<u8> {
        let mut bytes = tar_bytes(&[("safe", b"content")]);
        bytes[156] = entry_type;
        update_tar_header_checksum(&mut bytes);
        bytes
    }

    fn update_tar_header_checksum(bytes: &mut [u8]) {
        bytes[148..156].fill(b' ');
        let checksum = bytes[..512]
            .iter()
            .fold(0u32, |sum, byte| sum + u32::from(*byte));
        let encoded = format!("{checksum:06o}\0 ");
        bytes[148..156].copy_from_slice(encoded.as_bytes());
    }

    fn tar_link_bytes(path: &str, target: &str, entry_type: tar::EntryType) -> Vec<u8> {
        use std::io::Cursor;

        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(entry_type);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_link_name(target).unwrap();
        header.set_cksum();
        builder
            .append_data(&mut header, path, Cursor::new(Vec::new()))
            .unwrap();
        builder.finish().unwrap();
        builder.into_inner().unwrap()
    }

    fn write_archive_fixture(temp: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = temp.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    fn resolved_archive(url: &str, sha256: &str) -> ResolvedArchive {
        ResolvedArchive {
            url: url.to_string(),
            sha256: normalize_sha256(sha256).unwrap(),
            format: ArchiveFormat::TarGz,
            strip_components: 1,
            to: "/system/foo".to_string(),
        }
    }

    fn expanded_with_archive(archive: ResolvedArchive) -> ExpandedManifest {
        ExpandedManifest {
            project_dir: PathBuf::from("/tmp/cargo-scarlet-test"),
            manifest: ScarletManifest {
                schema_version: 2,
                project: ManifestProject {
                    name: "test".to_string(),
                },
                userspace: ManifestUserspace::default(),
                bsp: None,
                kernel: None,
                modules: BTreeMap::new(),
                images: BTreeMap::new(),
                hooks: ManifestHooks::default(),
                runner: None,
            },
            sections: BTreeMap::from([(
                "rootfs".to_string(),
                ResolvedSection {
                    layers: vec![ResolvedLayer::Archive(archive)],
                },
            )]),
        }
    }

    fn archive_lock(archive: &ResolvedArchive) -> LayerLock {
        LayerLock::Archive {
            source: LockPackageSource::archive(archive.url.clone(), archive.sha256.clone()),
            to: archive.to.clone(),
            format: archive.format.clone(),
            strip_components: archive.strip_components,
            hash: archive.sha256.clone(),
        }
    }

    fn lock_with_archive(archive: &ResolvedArchive) -> ImageLock {
        ImageLock {
            sections: BTreeMap::from([(
                "rootfs".to_string(),
                SectionLock {
                    hash: String::new(),
                    layers: vec![archive_lock(archive)],
                    files: Vec::new(),
                    packages: Vec::new(),
                },
            )]),
        }
    }

    #[test]
    fn test_normalize_sha256_accepts_bare_hex() {
        let hex = "ab".repeat(32);
        assert_eq!(normalize_sha256(&hex).unwrap(), format!("sha256:{hex}"));
    }

    #[test]
    fn test_normalize_sha256_accepts_prefixed() {
        let hex = "cd".repeat(32);
        assert_eq!(
            normalize_sha256(&format!("sha256:{hex}")).unwrap(),
            format!("sha256:{hex}")
        );
    }

    #[test]
    fn test_normalize_sha256_lowercases() {
        let hex = "AB".repeat(32);
        assert_eq!(
            normalize_sha256(&hex).unwrap(),
            format!("sha256:{}", hex.to_ascii_lowercase())
        );
    }

    #[test]
    fn test_normalize_sha256_rejects_bad_length() {
        assert!(normalize_sha256("abc").is_err());
    }

    #[test]
    fn test_archive_format_serde_kebab_case() {
        let layer: ManifestLayer = toml::from_str(
            r#"
kind = "archive"
url = "https://example.com/rootfs.tar.zst"
sha256 = "aa"
format = "tar-zst"
to = "/system"
"#,
        )
        .unwrap();
        assert!(matches!(
            layer,
            ManifestLayer::Archive {
                format: ArchiveFormat::TarZst,
                ..
            }
        ));
        let serialized = toml::to_string(&layer).unwrap();
        assert!(serialized.contains("format = \"tar-zst\""));
    }

    #[test]
    fn test_archive_layer_accepts_single_sha256() {
        let hash = "aa".repeat(32);
        let layer: ManifestLayer = toml::from_str(&format!(
            r#"
kind = "archive"
url = "https://example.com/rootfs.tar.zst"
sha256 = "sha256:{hash}"
format = "tar-zst"
to = "/system"
"#,
        ))
        .unwrap();
        let ManifestLayer::Archive { sha256, .. } = layer else {
            panic!("expected archive layer");
        };

        assert_eq!(sha256.resolve("aarch64").unwrap(), format!("sha256:{hash}"));
    }

    #[test]
    fn test_archive_layer_accepts_per_arch_sha256_map() {
        let aarch64_hash = "aa".repeat(32);
        let riscv64_hash = "bb".repeat(32);
        let layer: ManifestLayer = toml::from_str(&format!(
            r#"
kind = "archive"
url = "https://example.com/rootfs.tar.zst"
sha256 = {{ aarch64 = "sha256:{aarch64_hash}", riscv64 = "sha256:{riscv64_hash}" }}
format = "tar-zst"
to = "/system"
"#,
        ))
        .unwrap();
        let ManifestLayer::Archive { sha256, .. } = layer else {
            panic!("expected archive layer");
        };

        assert_eq!(
            sha256.resolve("aarch64").unwrap(),
            format!("sha256:{aarch64_hash}")
        );
        assert_eq!(
            sha256.resolve("riscv64").unwrap(),
            format!("sha256:{riscv64_hash}")
        );
    }

    #[test]
    fn test_archive_layer_per_arch_missing_entry_errors() {
        let sha256 = Sha256Spec::PerArch(BTreeMap::from([(
            "aarch64".to_string(),
            format!("sha256:{}", "aa".repeat(32)),
        )]));

        let error = sha256.resolve("riscv64").unwrap_err();
        assert!(error.contains("missing entry for arch 'riscv64'"));
        assert!(error.contains("have: aarch64"));
    }

    #[test]
    fn test_archive_layer_per_arch_extras_ignored() {
        let aarch64_hash = format!("sha256:{}", "aa".repeat(32));
        let sha256 = Sha256Spec::PerArch(BTreeMap::from([
            ("aarch64".to_string(), aarch64_hash.clone()),
            ("x86_64".to_string(), format!("sha256:{}", "bb".repeat(32))),
        ]));

        assert_eq!(sha256.resolve("aarch64").unwrap(), aarch64_hash);
    }

    #[test]
    fn test_archive_layer_lock_serializes_resolved_sha256() {
        let aarch64_hash = "aa".repeat(32);
        let riscv64_hash = "bb".repeat(32);
        let layers = vec![ManifestLayer::Archive {
            url: "https://example.com/rootfs-{arch}.tar.zst".to_string(),
            sha256: Sha256Spec::PerArch(BTreeMap::from([
                ("aarch64".to_string(), format!("sha256:{aarch64_hash}")),
                ("riscv64".to_string(), format!("sha256:{riscv64_hash}")),
            ])),
            format: ArchiveFormat::TarZst,
            strip_components: 0,
            to: "/system".to_string(),
        }];
        let ctx = TemplateContext {
            arch: "aarch64".to_string(),
            target_triple: "aarch64-unknown-none-elf".to_string(),
            project: "test".to_string(),
        };
        let resolved = resolve_layers(&layers, Path::new("."), &ctx, &BTreeMap::new()).unwrap();
        let [ResolvedLayer::Archive(archive)] = resolved.as_slice() else {
            panic!("expected resolved archive layer");
        };

        let lock_toml = toml::to_string(&archive_lock(archive)).unwrap();
        assert!(lock_toml.contains(&format!("sha256:{aarch64_hash}")));
        assert!(!lock_toml.contains(&riscv64_hash));
        assert!(!lock_toml.contains("riscv64"));
    }

    #[test]
    fn test_extract_rejects_absolute_path() {
        let temp = archive_test_dir("archive-absolute");
        let archive = write_archive_fixture(
            &temp,
            "archive.tar",
            &tar_bytes_with_raw_path("/etc/passwd", b"bad"),
        );
        let error = extract_archive_safe(&archive, ArchiveFormat::Tar, 0, &temp.join("dest"))
            .expect_err("absolute paths must be rejected");
        assert!(error.contains("absolute archive path"));
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn test_extract_rejects_dotdot_traversal() {
        let temp = archive_test_dir("archive-dotdot");
        let archive = write_archive_fixture(
            &temp,
            "archive.tar",
            &tar_bytes_with_raw_path("../../etc/passwd", b"bad"),
        );
        let error = extract_archive_safe(&archive, ArchiveFormat::Tar, 0, &temp.join("dest"))
            .expect_err("parent traversal must be rejected");
        assert!(error.contains(".."));
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn test_extract_rejects_symlink_escape() {
        let temp = archive_test_dir("archive-symlink-escape");
        let archive = write_archive_fixture(
            &temp,
            "archive.tar",
            &tar_link_bytes("lib", "../foo", tar::EntryType::symlink()),
        );
        let error = extract_archive_safe(&archive, ArchiveFormat::Tar, 0, &temp.join("dest"))
            .expect_err("escaping symlink must be rejected");
        assert!(error.contains("refusing symlink ../foo (escapes extraction root)"));
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn test_extract_allows_symlink_within_root() {
        let temp = archive_test_dir("archive-symlink-safe");
        let archive = write_archive_fixture(
            &temp,
            "archive.tar",
            &tar_link_bytes("lib", "usr/lib", tar::EntryType::symlink()),
        );
        let dest = temp.join("dest");
        extract_archive_safe(&archive, ArchiveFormat::Tar, 0, &dest).unwrap();
        assert_eq!(
            fs::read_link(dest.join("lib")).unwrap(),
            Path::new("usr/lib")
        );
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn test_extract_readonly_directory_and_replace_readonly_file() {
        use std::os::unix::fs::PermissionsExt;
        let temp = archive_test_dir("archive-readonly-directory");
        let mut builder = tar::Builder::new(Vec::new());
        let mut directory = tar::Header::new_gnu();
        directory.set_entry_type(tar::EntryType::dir());
        directory.set_size(0);
        directory.set_mode(0o555);
        directory.set_uid(0);
        directory.set_gid(0);
        directory.set_mtime(0);
        directory.set_cksum();
        builder
            .append_data(&mut directory, "licenses", std::io::empty())
            .unwrap();
        let mut file = tar::Header::new_gnu();
        file.set_size(7);
        file.set_mode(0o444);
        file.set_uid(0);
        file.set_gid(0);
        file.set_mtime(0);
        file.set_cksum();
        builder
            .append_data(&mut file, "licenses/LICENSE.TXT", &b"license"[..])
            .unwrap();
        builder.finish().unwrap();
        let archive = write_archive_fixture(&temp, "archive.tar", &builder.into_inner().unwrap());
        let dest = temp.join("dest");
        for _ in 0..2 {
            extract_archive_safe(&archive, ArchiveFormat::Tar, 0, &dest).unwrap();
            assert_eq!(
                fs::read(dest.join("licenses/LICENSE.TXT")).unwrap(),
                b"license"
            );
            assert_eq!(
                fs::metadata(dest.join("licenses"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o555
            );
            assert_eq!(
                fs::metadata(dest.join("licenses/LICENSE.TXT"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o444
            );
        }
        cache::remove_tree(&temp).unwrap();
    }

    #[test]
    fn test_extract_materializes_hardlink() {
        use std::io::Cursor;

        let temp = archive_test_dir("archive-hardlink");
        let mut builder = tar::Builder::new(Vec::new());

        let mut target_header = tar::Header::new_gnu();
        target_header.set_size(3);
        target_header.set_mode(0o644);
        target_header.set_uid(0);
        target_header.set_gid(0);
        target_header.set_mtime(0);
        target_header.set_cksum();
        builder
            .append_data(
                &mut target_header,
                "root/kms_swrast_dri.so",
                Cursor::new(b"dri"),
            )
            .unwrap();

        let mut link_header = tar::Header::new_gnu();
        link_header.set_entry_type(tar::EntryType::hard_link());
        link_header.set_size(0);
        link_header.set_mode(0o644);
        link_header.set_uid(0);
        link_header.set_gid(0);
        link_header.set_mtime(0);
        link_header.set_link_name("root/kms_swrast_dri.so").unwrap();
        link_header.set_cksum();
        builder
            .append_data(
                &mut link_header,
                "root/swrast_dri.so",
                Cursor::new(Vec::<u8>::new()),
            )
            .unwrap();
        builder.finish().unwrap();
        let archive = write_archive_fixture(&temp, "archive.tar", &builder.into_inner().unwrap());

        let dest = temp.join("dest");
        extract_archive_safe(&archive, ArchiveFormat::Tar, 1, &dest).unwrap();
        assert_eq!(fs::read(dest.join("kms_swrast_dri.so")).unwrap(), b"dri");
        assert_eq!(fs::read(dest.join("swrast_dri.so")).unwrap(), b"dri");
        assert!(
            fs::symlink_metadata(dest.join("swrast_dri.so"))
                .unwrap()
                .file_type()
                .is_file()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let original = fs::metadata(dest.join("kms_swrast_dri.so")).unwrap();
            let linked = fs::metadata(dest.join("swrast_dri.so")).unwrap();
            assert_eq!(
                (original.dev(), original.ino()),
                (linked.dev(), linked.ino())
            );
        }
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn test_extract_rejects_device_entry() {
        let temp = archive_test_dir("archive-device");
        let archive = write_archive_fixture(&temp, "archive.tar", &tar_bytes_with_raw_type(b'4'));
        let error = extract_archive_safe(&archive, ArchiveFormat::Tar, 0, &temp.join("dest"))
            .expect_err("device entries must be rejected");
        assert!(error.contains("refusing special archive entry"));
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn test_extract_strip_components() {
        let temp = archive_test_dir("archive-strip");
        let archive = write_archive_fixture(
            &temp,
            "archive.tar",
            &tar_bytes(&[("root/foo.txt", b"foo"), ("root/sub/bar.txt", b"bar")]),
        );
        let dest = temp.join("dest");
        extract_archive_safe(&archive, ArchiveFormat::Tar, 1, &dest).unwrap();
        assert_eq!(fs::read(dest.join("foo.txt")).unwrap(), b"foo");
        assert_eq!(fs::read(dest.join("sub/bar.txt")).unwrap(), b"bar");
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn archive_metadata_rebases_root_and_preserves_binary_pax_values() {
        let temp = archive_test_dir("archive-metadata");
        let archive = write_archive_fixture(&temp, "metadata.tar", &tar_with_metadata());
        let staging = temp.join("staging");
        let destination = staging.join("systems/android-aarch64");
        let mut metadata = CompositionMetadata::default();
        extract_archive_safe_with_metadata(
            &archive,
            ArchiveFormat::Tar,
            1,
            &destination,
            &staging,
            &mut metadata,
        )
        .unwrap();

        let root = metadata
            .get(Path::new("systems/android-aarch64"))
            .expect("stripped root metadata");
        assert_eq!((root.uid, root.gid, root.mode), (501, 502, 0o040750));
        assert_eq!(
            root.xattrs.get("security.selinux"),
            Some(&b"u:object_r:system_file:s0".to_vec())
        );

        let file = metadata
            .get(Path::new("systems/android-aarch64/etc/cap"))
            .expect("file metadata");
        assert_eq!((file.uid, file.gid, file.mode), (1234, 2345, 0o104755));
        assert_eq!((file.mtime_sec, file.mtime_nsec), (1, 250_000_000));
        assert_eq!(
            file.xattrs.get("security.capability"),
            Some(&vec![0, 0, 0, 2, 0x20, 0, 0, 0, 0xff])
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let original = fs::metadata(destination.join("etc/cap")).unwrap();
            let linked = fs::metadata(destination.join("etc/cap-link")).unwrap();
            assert_eq!(
                (original.dev(), original.ino()),
                (linked.dev(), linked.ino())
            );
        }
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn stripped_regular_file_does_not_replace_archive_root_directory_metadata() {
        use std::io::Cursor;

        let temp = archive_test_dir("archive-stripped-file-metadata");
        let mut builder = tar::Builder::new(Vec::new());
        let mut root = tar::Header::new_gnu();
        root.set_entry_type(tar::EntryType::dir());
        root.set_size(0);
        root.set_mode(0o750);
        root.set_uid(501);
        root.set_gid(502);
        root.set_mtime(0);
        root.set_cksum();
        builder
            .append_data(&mut root, "pkg/", Cursor::new(Vec::<u8>::new()))
            .unwrap();
        let mut stray = tar::Header::new_gnu();
        stray.set_size(5);
        stray.set_mode(0o600);
        stray.set_uid(999);
        stray.set_gid(999);
        stray.set_mtime(0);
        stray.set_cksum();
        builder
            .append_data(&mut stray, "stray", Cursor::new(b"stray"))
            .unwrap();
        builder.finish().unwrap();
        let archive = write_archive_fixture(&temp, "archive.tar", &builder.into_inner().unwrap());
        let staging = temp.join("staging");
        let destination = staging.join("root");
        let mut metadata = CompositionMetadata::default();
        extract_archive_safe_with_metadata(
            &archive,
            ArchiveFormat::Tar,
            1,
            &destination,
            &staging,
            &mut metadata,
        )
        .unwrap();
        let root = metadata.get(Path::new("root")).expect("root metadata");
        assert_eq!((root.uid, root.gid, root.mode), (501, 502, 0o040750));
        assert!(!destination.join("stray").exists());
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn pax_mtime_parser_is_exact_for_positive_and_negative_fractions() {
        assert_eq!(parse_pax_mtime(b"1.25").unwrap(), (1, 250_000_000));
        assert_eq!(parse_pax_mtime(b"-1.25").unwrap(), (-2, 750_000_000));
        assert_eq!(parse_pax_mtime(b"0.000000001").unwrap(), (0, 1));
        assert_eq!(parse_pax_mtime(b"-1.000").unwrap(), (-1, 0));
        assert!(parse_pax_mtime(b"1.0000000001").is_err());
    }

    #[test]
    fn later_archive_entry_replaces_metadata_and_clears_old_capabilities() {
        let temp = archive_test_dir("archive-metadata-overlay");
        let staging = temp.join("staging");
        let destination = staging.join("root");
        let mut metadata = CompositionMetadata::default();
        let first = write_archive_fixture(&temp, "first.tar", &tar_with_metadata());
        extract_archive_safe_with_metadata(
            &first,
            ArchiveFormat::Tar,
            1,
            &destination,
            &staging,
            &mut metadata,
        )
        .unwrap();
        let replacement = write_archive_fixture(
            &temp,
            "replacement.tar",
            &tar_bytes(&[("pkg/etc/cap", b"replacement")]),
        );
        extract_archive_safe_with_metadata(
            &replacement,
            ArchiveFormat::Tar,
            1,
            &destination,
            &staging,
            &mut metadata,
        )
        .unwrap();
        let file = metadata
            .get(Path::new("root/etc/cap"))
            .expect("replacement metadata");
        assert!(!file.xattrs.contains_key("security.capability"));
        assert_eq!(file.mode, 0o100644);
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn copy_layer_unlinks_hardlinked_replacement_without_mutating_sibling() {
        let temp = archive_test_dir("copy-hardlink-overlay");
        let staging = temp.join("staging");
        let archive = write_archive_fixture(&temp, "hardlinks.tar", &tar_with_metadata());
        let mut metadata = CompositionMetadata::default();
        extract_archive_safe_with_metadata(
            &archive,
            ArchiveFormat::Tar,
            1,
            &staging.join("root"),
            &staging,
            &mut metadata,
        )
        .unwrap();
        let replacement = temp.join("replacement");
        fs::write(&replacement, b"new").unwrap();
        let file = ResolvedFile {
            source: FileSource::Local(replacement),
            to: "/root/etc/cap".to_string(),
            template: false,
        };
        apply_copy_layer(
            &file,
            &staging,
            &temp.join("cache"),
            None,
            &TemplateContext {
                arch: "aarch64".to_string(),
                target_triple: "aarch64-unknown-none-elf".to_string(),
                project: "test".to_string(),
            },
            &mut Vec::new(),
            &mut metadata,
        )
        .unwrap();

        assert_eq!(fs::read(staging.join("root/etc/cap")).unwrap(), b"new");
        assert_eq!(fs::read(staging.join("root/etc/cap-link")).unwrap(), b"cap");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let replaced = fs::metadata(staging.join("root/etc/cap")).unwrap();
            let sibling = fs::metadata(staging.join("root/etc/cap-link")).unwrap();
            assert_ne!(
                (replaced.dev(), replaced.ino()),
                (sibling.dev(), sibling.ino())
            );
        }
        assert!(
            !metadata
                .get(Path::new("root/etc/cap"))
                .unwrap()
                .xattrs
                .contains_key("security.capability")
        );
        assert!(
            metadata
                .get(Path::new("root/etc/cap-link"))
                .unwrap()
                .xattrs
                .contains_key("security.capability")
        );
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn package_assets_unlink_hardlinked_replacements_and_invalidate_their_metadata() {
        let temp = archive_test_dir("package-hardlink-overlay");
        let staging = temp.join("staging");
        let archive = write_archive_fixture(&temp, "hardlinks.tar", &tar_with_metadata());
        let mut metadata = CompositionMetadata::default();
        extract_archive_safe_with_metadata(
            &archive,
            ArchiveFormat::Tar,
            1,
            &staging.join("root"),
            &staging,
            &mut metadata,
        )
        .unwrap();
        let package_source = temp.join("package-source");
        fs::create_dir_all(package_source.join("etc")).unwrap();
        fs::write(package_source.join("etc/cap"), b"package").unwrap();
        let pkg = ResolvedPackage {
            kind: Some("prebuilt".to_string()),
            source: None,
            local_source: None,
            resolved_rev: None,
            package_name: None,
            bin: None,
            lib: None,
            subdir: None,
            features: Vec::new(),
            default_features: None,
            from: Some(package_source),
            to: "/root".to_string(),
            output: None,
        };
        install_package_with_metadata(
            &staging,
            &pkg,
            &temp,
            "aarch64-unknown-none-elf",
            "debug",
            None,
            &mut metadata,
        )
        .unwrap();

        assert_eq!(fs::read(staging.join("root/etc/cap")).unwrap(), b"package");
        assert_eq!(fs::read(staging.join("root/etc/cap-link")).unwrap(), b"cap");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let replaced = fs::metadata(staging.join("root/etc/cap")).unwrap();
            let sibling = fs::metadata(staging.join("root/etc/cap-link")).unwrap();
            assert_ne!(
                (replaced.dev(), replaced.ino()),
                (sibling.dev(), sibling.ino())
            );
        }
        assert!(
            !metadata
                .get(Path::new("root/etc/cap"))
                .unwrap()
                .xattrs
                .contains_key("security.capability")
        );
        assert!(
            metadata
                .get(Path::new("root/etc/cap-link"))
                .unwrap()
                .xattrs
                .contains_key("security.capability")
        );
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn image_accounts_own_recorded_home_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();
        let alice: users::User = toml::from_str("name = \"alice\"\nuid = 1000").unwrap();
        let accounts = users::Accounts::prepare(&[alice], false, temp.path(), &staging).unwrap();

        let mut metadata = CompositionMetadata::default();
        let mut file = NodeMetadata::directory(0, 0, 0o644);
        file.mode = 0o100644;
        file.xattrs
            .insert("security.capability".into(), vec![1, 2, 3]);
        metadata
            .set_entry(PathBuf::from("home/alice/notes"), file)
            .unwrap();
        metadata.ensure_parent_directories(Path::new("home/alice/notes"));
        metadata
            .set_entry(
                PathBuf::from("usr/bin/tool"),
                NodeMetadata::directory(7, 7, 0o750),
            )
            .unwrap();
        let mut host = NodeMetadata::directory(501, 20, 0o755);
        host.inferred = true;
        metadata
            .set_entry(PathBuf::from("usr/share"), host)
            .unwrap();
        accounts.apply_ownership(&mut metadata);

        let notes = metadata.get(Path::new("home/alice/notes")).unwrap();
        assert_eq!((notes.uid, notes.gid, notes.mode), (1000, 1000, 0o100644));
        assert_eq!(notes.xattrs.len(), 1);
        let home = metadata.get(Path::new("home/alice")).unwrap();
        assert_eq!((home.uid, home.gid, home.mode), (1000, 1000, 0o040700));
        let parent = metadata.get(Path::new("home")).unwrap();
        assert_eq!((parent.uid, parent.mode), (0, 0o040755));
        let other = metadata.get(Path::new("usr/bin/tool")).unwrap();
        assert_eq!((other.uid, other.gid, other.mode), (7, 7, 0o040750));
        let host = metadata.get(Path::new("usr/share")).unwrap();
        assert_eq!((host.uid, host.gid, host.mode), (0, 0, 0o040755));
    }

    #[test]
    fn composition_epoch_honours_source_date_epoch_within_fat_range() {
        use std::ffi::OsStr;
        assert_eq!(composition_epoch(None).unwrap(), DEFAULT_IMAGE_EPOCH);
        assert_eq!(
            composition_epoch(Some(OsStr::new(""))).unwrap(),
            DEFAULT_IMAGE_EPOCH
        );
        assert_eq!(
            composition_epoch(Some(OsStr::new("1700000000"))).unwrap(),
            1_700_000_000
        );
        for invalid in ["0", "315532799", "4354819200", "+1700000000", "1.5", "soon"] {
            assert!(
                composition_epoch(Some(OsStr::new(invalid))).is_err(),
                "{invalid}"
            );
        }
        let hash = "sha256:00".to_string();
        assert_eq!(hash_with_epoch(hash.clone(), None), hash);
        assert_ne!(
            hash_with_epoch(hash.clone(), Some(DEFAULT_IMAGE_EPOCH)),
            hash_with_epoch(hash, Some(1_700_000_000))
        );
    }

    #[test]
    fn inferred_metadata_takes_the_epoch_but_declared_values_stay() {
        let mut metadata = CompositionMetadata::default();
        let mut declared = NodeMetadata::directory(1234, 1235, 0o750);
        declared.mode = 0o100750;
        metadata
            .set_entry(PathBuf::from("opt/tool"), declared)
            .unwrap();
        metadata.ensure_parent_directories(Path::new("opt/tool"));
        let mut host = NodeMetadata::directory(501, 20, 0o755);
        host.mtime_sec = 1_234_567;
        host.inferred = true;
        metadata.set_entry(PathBuf::from("etc"), host).unwrap();
        metadata.normalize_inferred_entries(1_700_000_000);

        let tool = metadata.get(Path::new("opt/tool")).unwrap();
        assert_eq!((tool.uid, tool.mtime_sec), (1234, 0));
        for implied in ["opt", "etc"] {
            let node = metadata.get(Path::new(implied)).unwrap();
            assert_eq!(
                (node.uid, node.gid, node.mtime_sec),
                (0, 0, 1_700_000_000),
                "{implied}"
            );
        }
    }

    #[test]
    fn image_metadata_overlay_keeps_source_root_attributes() {
        let mut source = CompositionMetadata::default();
        source
            .set_entry(PathBuf::new(), NodeMetadata::directory(501, 502, 0o750))
            .unwrap();
        let mut destination = CompositionMetadata::default();
        destination
            .overlay_tree(&source, Path::new("systems/imported"))
            .unwrap();
        let root = destination
            .get(Path::new("systems/imported"))
            .expect("rebased image root metadata");
        assert_eq!((root.uid, root.gid, root.mode), (501, 502, 0o040750));
    }

    #[test]
    fn image_layer_replaces_uncatalogued_files_without_inheriting_old_xattrs() {
        let temp = archive_test_dir("image-layer-generated-metadata");
        let source = temp.join("source");
        let staging = temp.join("staging");
        let destination = staging.join("imported");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&destination).unwrap();
        fs::write(source.join("generated"), b"new").unwrap();
        fs::write(destination.join("generated"), b"old").unwrap();
        let mut metadata = CompositionMetadata::default();
        let old = NodeMetadata {
            uid: 111,
            gid: 222,
            mode: 0o100755,
            mtime_sec: 0,
            mtime_nsec: 0,
            xattrs: BTreeMap::from([("security.capability".to_string(), vec![1, 2, 3])]),
            inferred: false,
        };
        metadata
            .set_entry(PathBuf::from("imported/generated"), old)
            .unwrap();
        copy_composed_tree(
            &source,
            &destination,
            &staging,
            Some(&CompositionMetadata::default()),
            &mut metadata,
        )
        .unwrap();
        assert_eq!(fs::read(destination.join("generated")).unwrap(), b"new");
        assert!(
            metadata
                .get(Path::new("imported/generated"))
                .unwrap()
                .xattrs
                .is_empty()
        );
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn test_fetch_archive_by_sha256_populates_missing_cache() {
        let temp = archive_test_dir("archive-cache-miss");
        let bytes = b"archive input";
        let source = temp.join("source.tar");
        fs::write(&source, bytes).unwrap();
        let expected = sha256_bytes(bytes);
        let cache = temp.join("cache");

        let path =
            fetch_archive_by_sha256(&format!("file://{}", source.display()), &expected, &cache)
                .unwrap();

        assert_eq!(path, cache.join(expected.strip_prefix("sha256:").unwrap()));
        assert_eq!(fs::read(path).unwrap(), bytes);
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn test_fetch_archive_by_sha256_cache_hit_skips_network() {
        let temp = archive_test_dir("archive-cache-hit");
        let bytes = b"cached archive";
        let expected = sha256_bytes(bytes);
        let cache = temp.join("cache");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join(expected.strip_prefix("sha256:").unwrap()), bytes).unwrap();
        let path = fetch_archive_by_sha256(
            "https://127.0.0.1:9/must-not-be-requested.tar",
            &expected,
            &cache,
        )
        .unwrap();
        assert_eq!(fs::read(path).unwrap(), bytes);
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn test_fetch_archive_by_sha256_rejects_sha256_mismatch() {
        let temp = archive_test_dir("archive-sha-mismatch");
        let expected = sha256_bytes(b"expected archive");
        let cache = temp.join("cache");
        fs::create_dir_all(&cache).unwrap();
        fs::write(
            cache.join(expected.strip_prefix("sha256:").unwrap()),
            b"tampered archive",
        )
        .unwrap();
        let error = fetch_archive_by_sha256("https://example.com/rootfs.tar", &expected, &cache)
            .expect_err("mismatched cached archive must fail");
        assert!(error.contains("archive SHA-256 mismatch"));
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn test_locked_drift_url_change() {
        let archive = resolved_archive("https://example.com/new-rootfs.tar.gz", &"ab".repeat(32));
        let mut lock_archive =
            resolved_archive("https://example.com/old-rootfs.tar.gz", &"ab".repeat(32));
        lock_archive.to = archive.to.clone();
        let error = validate_locked_archive_layers(
            &expanded_with_archive(archive),
            &lock_with_archive(&lock_archive),
        )
        .expect_err("changed URL must drift");
        assert!(error.contains("differs from scarlet.lock"));
    }

    #[test]
    fn test_locked_drift_sha256_change() {
        let archive = resolved_archive("https://example.com/rootfs.tar.gz", &"ab".repeat(32));
        let lock_archive = resolved_archive("https://example.com/rootfs.tar.gz", &"cd".repeat(32));
        let error = validate_locked_archive_layers(
            &expanded_with_archive(archive),
            &lock_with_archive(&lock_archive),
        )
        .expect_err("changed SHA-256 must drift");
        assert!(error.contains("differs from scarlet.lock"));
    }

    #[test]
    fn test_locked_missing_lock_entry() {
        let archive = resolved_archive("https://example.com/rootfs.tar.gz", &"ab".repeat(32));
        let error =
            validate_locked_archive_layers(&expanded_with_archive(archive), &ImageLock::default())
                .expect_err("missing archive lock must fail");
        assert!(error.contains("is missing from scarlet.lock"));
    }

    #[test]
    fn test_locked_no_drift_succeeds() {
        let archive = resolved_archive("https://example.com/rootfs.tar.gz", &"ab".repeat(32));
        validate_locked_archive_layers(
            &expanded_with_archive(resolved_archive(
                "https://example.com/rootfs.tar.gz",
                &"ab".repeat(32),
            )),
            &lock_with_archive(&archive),
        )
        .unwrap();
    }

    #[test]
    fn test_end_to_end_fake_archive_extraction() {
        use std::io::Write as _;

        let temp = archive_test_dir("archive-end-to-end");
        let tar = tar_bytes(&[("root/etc/issue", b"Scarlet\n"), ("root/bin/tool", b"tool")]);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&tar).unwrap();
        let compressed = encoder.finish().unwrap();
        let source = write_archive_fixture(&temp, "rootfs.tar.gz", &compressed);
        let archive = ResolvedArchive {
            url: format!("file://{}", source.display()),
            sha256: sha256_bytes(&compressed),
            format: ArchiveFormat::TarGz,
            strip_components: 1,
            to: "/system/foo".to_string(),
        };
        let staging = temp.join("staging");
        let mut locks = Vec::new();
        apply_archive_layer(
            &archive,
            &staging,
            &temp.join("cache"),
            &mut locks,
            &mut CompositionMetadata::default(),
        )
        .unwrap();
        assert_eq!(
            fs::read(staging.join("system/foo/etc/issue")).unwrap(),
            b"Scarlet\n"
        );
        assert_eq!(
            fs::read(staging.join("system/foo/bin/tool")).unwrap(),
            b"tool"
        );
        assert!(matches!(locks.as_slice(), [LayerLock::Archive { .. }]));
        fs::remove_dir_all(&temp).unwrap();
    }
}
