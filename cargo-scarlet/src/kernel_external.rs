//! External kernel orchestration. Legacy build commands do not call this module.
use super::*;
mod symbols;
use std::io::{BufRead, BufReader};

#[derive(Debug, Subcommand)]
pub(crate) enum KernelCommands {
    /// Resolve BSP/kernel/module inputs without invoking Cargo.
    Resolve {
        #[command(flatten)]
        args: KernelInputs,
        #[arg(long)]
        output: PathBuf,
    },
    /// Build a kernel in --work-dir using the caller's tools and Cargo environment.
    Build {
        #[command(flatten)]
        args: KernelInputs,
        #[arg(long)]
        release: bool,
        #[arg(long, default_value = "scarlet")]
        bin: String,
        #[arg(long, default_value = "cargo")]
        cargo: PathBuf,
        #[arg(long)]
        locked: bool,
        /// Prepend caller-provided tools to child PATH (including SDK-wrapped invocations).
        #[arg(long)]
        toolchain_bin: Option<PathBuf>,
        /// Populate the reserved runtime symbol table before publication.
        #[arg(long, value_enum, default_value = "auto")]
        symbols: symbols::Mode,
    },
}

#[derive(Debug, clap::Args)]
pub(crate) struct KernelInputs {
    #[arg(long)]
    project: PathBuf,
    #[arg(long)]
    work_dir: PathBuf,
    #[arg(long)]
    target: Option<String>,
    #[arg(long)]
    inputs: Option<PathBuf>,
    #[arg(long = "bind", conflicts_with = "frozen")]
    bindings: Vec<String>,
    #[arg(long)]
    no_fetch: bool,
    #[arg(long, requires = "inputs")]
    frozen: bool,
    /// External Cargo configuration, e.g. a pinned vendor directory.
    #[arg(long)]
    cargo_config: Option<PathBuf>,
    /// Lock file for the staged BSP dependency graph; otherwise copy the BSP lock.
    #[arg(long)]
    cargo_lock: Option<PathBuf>,
}

struct Prepared {
    manifest: ScarletManifest,
    files: BTreeMap<PathBuf, PathBuf>,
    bsp_source: PathBuf,
    target: String,
    disabled_features: Vec<String>,
    kernel_package: String,
    cargo_config: Option<PathBuf>,
    bindings: inputs::InputSet,
}

pub(crate) fn run(command: KernelCommands) -> Result<(), String> {
    let args = match &command {
        KernelCommands::Resolve { args, .. } | KernelCommands::Build { args, .. } => args,
    };
    let project =
        fs::canonicalize(&args.project).map_err(|e| format!("resolve kernel project: {e}"))?;
    let work = inputs::writable_path(&args.work_dir)?;
    if work.starts_with(&project) || project.starts_with(&work) {
        return Err("--work-dir must not overlap the source project".into());
    }
    fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let _lock = cache::ProjectLock::maintenance(&work)?;
    let prepared = prepare(args, &project, &work)?;
    validate_work(&prepared, &work)?;
    match &command {
        KernelCommands::Resolve { output, .. } => {
            let output = inputs::writable_path(output)?;
            if output.starts_with(&project)
                || prepared.bindings.inputs.values().any(|input| {
                    output == input.path || (input.path.is_dir() && output.starts_with(&input.path))
                })
            {
                return Err("kernel bindings output overlaps a source input".into());
            }
            if args.frozen
                && args
                    .inputs
                    .as_ref()
                    .is_some_and(|path| inputs::writable_path(path).ok().as_ref() == Some(&output))
            {
                return Err("--frozen cannot overwrite its input bindings".into());
            }
            fs::write(
                output,
                serde_json::to_vec_pretty(&prepared.bindings).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())
        }
        KernelCommands::Build {
            release,
            bin,
            cargo,
            locked,
            toolchain_bin,
            symbols,
            ..
        } => {
            if bin.is_empty()
                || !bin
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            {
                return Err("--bin must name a Cargo binary target".into());
            }
            let offline = args.no_fetch || args.frozen;
            let cargo = if cargo.is_relative() && cargo.components().count() > 1 {
                fs::canonicalize(cargo).map_err(|e| format!("resolve caller Cargo: {e}"))?
            } else {
                cargo.clone()
            };
            let toolchain_bin = toolchain_bin
                .as_ref()
                .map(|path| {
                    fs::canonicalize(path).map_err(|e| format!("resolve toolchain directory: {e}"))
                })
                .transpose()?;
            if toolchain_bin.as_ref().is_some_and(|path| !path.is_dir()) {
                return Err("--toolchain-bin must be a directory".into());
            }
            build(
                prepared,
                &work,
                BuildOptions {
                    cargo: &cargo,
                    bin,
                    release: *release,
                    locked: *locked,
                    offline,
                    toolchain_bin: toolchain_bin.as_deref(),
                    symbols: *symbols,
                },
            )
        }
    }
}

fn prepare(args: &KernelInputs, project: &Path, work: &Path) -> Result<Prepared, String> {
    let mut supplied = inputs::read(args.inputs.as_deref())?;
    for binding in &args.bindings {
        let (id, path) = binding
            .rsplit_once('=')
            .ok_or("--bind requires IDENTITY=ABSOLUTE_PATH")?;
        if id.is_empty() || !Path::new(path).is_absolute() {
            return Err("--bind requires a nonempty identity and absolute path".into());
        }
        let path = fs::canonicalize(path).map_err(|e| path_error(path, e))?;
        let revision = if id.starts_with("git:") {
            Some(
                id.rsplit_once("#rev:")
                    .map(|(_, rev)| rev)
                    .filter(|rev| is_full_git_commit_id(rev))
                    .ok_or("Git --bind requires #rev:<full-commit>")?
                    .to_string(),
            )
        } else {
            None
        };
        supplied.inputs.insert(
            id.into(),
            inputs::Input {
                sha256: inputs::digest(&path)?,
                path,
                revision,
            },
        );
    }
    let mut resolver =
        inputs::Resolver::new(supplied, work, args.no_fetch || args.frozen, args.frozen);
    // A manifest binding verifies the source being parsed, rather than substituting another manifest.
    for name in ["scarlet.toml", "scarlet.local.toml"] {
        if project.join(name).exists() {
            let path = resolver.file(name, project)?;
            if path
                != fs::canonicalize(project.join(name))
                    .map_err(|e| path_error(project.join(name), e))?
            {
                return Err("kernel project bindings must identify the actual manifest".into());
            }
        }
    }
    let mut manifest = load_manifest(project)?;
    let bsp = manifest_bsp_config(&manifest, project)?;
    let bsp_source = fs::canonicalize(&bsp.root).map_err(|e| format!("BSP source: {e}"))?;
    let raw_target = args.target.as_deref().unwrap_or(&bsp.build_target);
    let target = if raw_target.ends_with(".json") || raw_target.starts_with("input:") {
        let base = if args.target.is_some() {
            std::env::current_dir().map_err(|e| e.to_string())?
        } else {
            bsp_source.clone()
        };
        resolver.file(raw_target, &base)?.display().to_string()
    } else {
        raw_target.to_string()
    };
    let triple = target_triple_from_build_target(&target)?;
    let spec_arch = if target.ends_with(".json") {
        let spec: serde_json::Value = serde_json::from_slice(
            &fs::read(&target).map_err(|e| format!("read target specification: {e}"))?,
        )
        .map_err(|e| format!("invalid target JSON: {e}"))?;
        Some(
            spec["arch"]
                .as_str()
                .ok_or("target JSON must define arch")?
                .to_string(),
        )
    } else {
        None
    };
    let raw_arch = spec_arch
        .as_deref()
        .unwrap_or_else(|| triple.split('-').next().unwrap_or("unknown"));
    let arch = if raw_arch.starts_with("riscv64") {
        "riscv64"
    } else if raw_arch.starts_with("riscv32") {
        "riscv32"
    } else {
        raw_arch
    };
    let ctx = TemplateContext {
        arch: arch.into(),
        target_triple: triple,
        project: manifest.project.name.clone(),
    };
    let kernel_package = bsp.package.to_string();
    let disabled_features = bsp.disabled_kernel_features.clone();
    let kernel = resolve_crate_source(
        &mut resolver,
        bsp.kernel_source,
        project,
        &ctx,
        &kernel_package,
    )?;
    require_crate(&kernel)?;
    let mut visited = BTreeSet::new();
    collect_crate_graph(&kernel, &mut resolver, &mut visited)?;
    let mut files = BTreeMap::new();
    collect_bsp(&bsp_source, &bsp_source, &mut resolver, &mut files)?;
    collect_crate_graph(&bsp_source, &mut resolver, &mut visited)?;
    if args.target.is_none() && manifest.bsp.is_some() {
        let config = bsp_source.join(".cargo/config.toml");
        if files.get(Path::new(".cargo/config.toml"))
            != Some(&fs::canonicalize(&config).map_err(|e| path_error(&config, e))?)
        {
            return Err(
                "BSP target configuration binding must identify the actual configuration".into(),
            );
        }
    }
    if let Some(path) = &args.cargo_lock {
        let path = resolver.file(
            &path.display().to_string(),
            &std::env::current_dir().map_err(|e| e.to_string())?,
        )?;
        files.insert(PathBuf::from("Cargo.lock"), path);
    }
    let cargo_config = args
        .cargo_config
        .as_ref()
        .map(|path| {
            resolver.file(
                &path.display().to_string(),
                &std::env::current_dir().map_err(|e| e.to_string())?,
            )
        })
        .transpose()?;
    for (name, module) in manifest.modules.iter_mut().filter(|(_, v)| v.enabled) {
        let source = if let Some(path) = &module.path {
            Some(PackageSource::Path(path.clone()))
        } else {
            module.git.as_ref().map(|git| PackageSource::Git {
                git: git.clone(),
                rev: module.rev.clone(),
                branch: module.branch.clone(),
                tag: module.tag.clone(),
            })
        };
        if let Some(source) = source {
            let path = resolve_crate_source(
                &mut resolver,
                &source,
                project,
                &ctx,
                module.package.as_deref().unwrap_or(name),
            )?;
            require_crate(&path)?;
            collect_crate_graph(&path, &mut resolver, &mut visited)?;
            module.path = Some(path.display().to_string());
            module.git = None;
            module.rev = None;
            module.branch = None;
            module.tag = None;
        }
    }
    if let Some(bsp) = &mut manifest.bsp {
        bsp.path = "bsp".into();
        bsp.kernel.source = PackageSource::Path(kernel.display().to_string());
    } else if let Some(config) = &mut manifest.kernel {
        config.source = PackageSource::Path(kernel.display().to_string());
        config.target_json = target.clone();
        // The staged BSP uses the same modern layout for either source-manifest form.
        manifest.bsp = Some(ManifestBsp {
            path: "bsp".into(),
            package: config.package.clone(),
            kernel: ManifestBspKernel {
                source: config.source.clone(),
                features: KernelFeatureConfig::States(config.features.clone()),
            },
        });
    }
    Ok(Prepared {
        manifest,
        files,
        bsp_source,
        target,
        disabled_features,
        kernel_package,
        cargo_config,
        bindings: resolver.finish(),
    })
}

// Local development trees may contain gigabytes of Cargo output. Pin the source
// inventory, excluding generated state, instead of hashing those caches.
fn resolve_crate_source(
    resolver: &mut inputs::Resolver,
    source: &PackageSource,
    base: &Path,
    ctx: &TemplateContext,
    package: &str,
) -> Result<PathBuf, String> {
    if let PackageSource::Path(path) | PackageSource::PathTable { path } = source {
        let path = ctx.expand(path);
        let absolute = normalize_path_lexically(&resolve_path(base, &path));
        let identity = format!("file:{}", absolute.display());
        if !path.starts_with("input:") && !resolver.has_binding(&identity) {
            let root = fs::canonicalize(&absolute).map_err(|e| path_error(&absolute, e))?;
            require_crate(&root)?;
            pin_source_inventory(&root, resolver)?;
            return Ok(root);
        }
    }
    let root = resolver.source_tree(source, base, ctx)?;
    if matches!(source, PackageSource::Git { .. }) {
        let mut matches = Vec::new();
        find_git_package(&root, package, &mut matches)?;
        if matches.len() != 1 {
            return Err(format!(
                "Git source must contain exactly one package named {package}; found {}",
                matches.len()
            ));
        }
        Ok(matches.remove(0))
    } else {
        Ok(root)
    }
}

// Cargo Git dependencies select a package inside a repository, not necessarily
// a Cargo.toml at its root (Scarlet's kernel lives in kernel/).
fn find_git_package(root: &Path, package: &str, found: &mut Vec<PathBuf>) -> Result<(), String> {
    if let Ok(text) = fs::read_to_string(root.join("Cargo.toml"))
        && let Ok(value) = toml::from_str::<toml::Value>(&text)
        && value
            .get("package")
            .and_then(|value| value.get("name"))
            .and_then(toml::Value::as_str)
            == Some(package)
    {
        found.push(root.to_path_buf());
    }
    for entry in sorted_dir_entries(root)? {
        let name = entry.file_name();
        if name == ".git"
            || name == ".scarlet"
            || (name == "target" && root.join("Cargo.toml").is_file())
        {
            continue;
        }
        let meta = fs::symlink_metadata(entry.path()).map_err(|e| path_error(entry.path(), e))?;
        if meta.is_dir() {
            find_git_package(&entry.path(), package, found)?;
        }
    }
    Ok(())
}

fn pin_source_inventory(root: &Path, resolver: &mut inputs::Resolver) -> Result<(), String> {
    let mut files = BTreeMap::new();
    collect_bsp(root, root, resolver, &mut files)?;
    for (relative, bound) in files {
        if fs::canonicalize(root.join(&relative))
            .map_err(|e| path_error(root.join(&relative), e))?
            != bound
        {
            return Err("source crate files must identify their actual source; rebind the whole crate tree instead".into());
        }
    }
    Ok(())
}

fn collect_crate_graph(
    root: &Path,
    resolver: &mut inputs::Resolver,
    seen: &mut BTreeSet<PathBuf>,
) -> Result<(), String> {
    let root = fs::canonicalize(root).map_err(|e| path_error(root, e))?;
    if !seen.insert(root.clone()) {
        return Ok(());
    }
    pin_source_inventory(&root, resolver)?;
    let value: toml::Value = toml::from_str(
        &fs::read_to_string(root.join("Cargo.toml"))
            .map_err(|e| path_error(root.join("Cargo.toml"), e))?,
    )
    .map_err(|e| e.to_string())?;
    fn paths(value: &toml::Value, out: &mut Vec<String>) {
        if let Some(table) = value.as_table() {
            for section in ["dependencies", "build-dependencies", "dev-dependencies"] {
                if let Some(deps) = table.get(section).and_then(toml::Value::as_table) {
                    for (name, spec) in deps {
                        if name == "scarlet_modules"
                            || name == "scarlet-modules"
                            || spec.get("package").and_then(toml::Value::as_str)
                                == Some("scarlet-modules")
                        {
                            continue;
                        }
                        if let Some(path) = spec.get("path").and_then(toml::Value::as_str) {
                            out.push(path.to_string());
                        }
                    }
                }
            }
            if let Some(targets) = table.get("target").and_then(toml::Value::as_table) {
                for target in targets.values() {
                    paths(target, out);
                }
            }
        }
    }
    let mut dependencies = Vec::new();
    paths(&value, &mut dependencies);
    for dependency in dependencies {
        collect_crate_graph(&resolve_path(&root, &dependency), resolver, seen)?;
    }
    Ok(())
}

fn require_crate(path: &Path) -> Result<(), String> {
    if !path.is_dir() || !path.join("Cargo.toml").is_file() {
        return Err(format!(
            "kernel/module source must be a crate directory: {}",
            path.display()
        ));
    }
    Ok(())
}

fn collect_bsp(
    root: &Path,
    dir: &Path,
    resolver: &mut inputs::Resolver,
    files: &mut BTreeMap<PathBuf, PathBuf>,
) -> Result<(), String> {
    let entries = sorted_dir_entries(dir)?;
    if entries.is_empty() && dir != root {
        let relative = dir
            .strip_prefix(root)
            .map_err(|e| e.to_string())?
            .to_path_buf();
        files.insert(relative, resolver.file(&dir.display().to_string(), root)?);
    }
    for entry in entries {
        let name = entry.file_name();
        if name == ".git"
            || name == ".scarlet"
            || (name == "target" && (dir == root || dir.join("Cargo.toml").is_file()))
        {
            continue;
        }
        let meta = fs::symlink_metadata(entry.path()).map_err(|e| path_error(entry.path(), e))?;
        if meta.file_type().is_symlink() && entry.path().is_dir() {
            return Err(format!(
                "BSP directory symlinks must be materialized before building: {}",
                entry.path().display()
            ));
        }
        if meta.is_dir() {
            collect_bsp(root, &entry.path(), resolver, files)?;
        } else {
            let relative = entry
                .path()
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_path_buf();
            let path = resolver.file(&entry.path().display().to_string(), root)?;
            if !path.is_file() {
                return Err("BSP input must be a regular file".into());
            }
            files.insert(relative, path);
        }
    }
    Ok(())
}

fn validate_work(prepared: &Prepared, work: &Path) -> Result<(), String> {
    let stage = work.join("kernel-build");
    for input in prepared.bindings.inputs.values() {
        if input.path.starts_with(&stage)
            || (input.path.is_dir() && stage.starts_with(&input.path))
            || input.path == work.join("kernel.elf")
            || input.path == work.join("kernel.json")
            || input.path == work.join("kernel.elf.tmp")
            || input.path == work.join("kernel.json.tmp")
            || input.path == work.join(".scarlet-operation.lock")
        {
            return Err("kernel work/output paths overlap an input".into());
        }
    }
    ensure_no_symlink_ancestors(work, &stage.join("placeholder"))?;
    for name in [
        "kernel.elf",
        "kernel.json",
        "kernel.elf.tmp",
        "kernel.json.tmp",
    ] {
        let path = work.join(name);
        check_not_symlink(&path)?;
        if path.exists() && !path.is_file() {
            return Err(format!(
                "kernel output must be a regular file: {}",
                path.display()
            ));
        }
    }
    Ok(())
}

struct BuildOptions<'a> {
    cargo: &'a Path,
    bin: &'a str,
    release: bool,
    locked: bool,
    offline: bool,
    toolchain_bin: Option<&'a Path>,
    symbols: symbols::Mode,
}

fn build(prepared: Prepared, work: &Path, options: BuildOptions<'_>) -> Result<(), String> {
    let BuildOptions {
        cargo,
        bin,
        release,
        locked,
        offline,
        toolchain_bin,
        symbols,
    } = options;
    let child_path = toolchain_bin
        .map(|bin| {
            let inherited = std::env::var_os("PATH").unwrap_or_default();
            std::env::join_paths(
                std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&inherited)),
            )
            .map_err(|e| format!("invalid toolchain PATH: {e}"))
        })
        .transpose()?;
    let stage = work.join("kernel-build");
    if stage.exists() {
        cache::remove_tree(&stage)?;
    }
    let bsp = stage.join("bsp");
    fs::create_dir_all(&bsp).map_err(|e| e.to_string())?;
    for (relative, source) in &prepared.files {
        let dest = bsp.join(relative);
        fs::create_dir_all(dest.parent().unwrap()).map_err(|e| e.to_string())?;
        if source.is_dir() {
            fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
            continue;
        }
        fs::copy(source, &dest).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&dest)
                .map_err(|e| e.to_string())?
                .permissions()
                .mode();
            fs::set_permissions(&dest, fs::Permissions::from_mode(mode | 0o200))
                .map_err(|e| e.to_string())?;
        }
    }
    // The generated crate lives inside the BSP's directory, so it is a member
    // of the BSP workspace. Cargo hashes a member's path relative to the
    // workspace root into its crate disambiguator, but the absolute path of a
    // path dependency outside it; the work directory is often a fresh
    // temporary one, so outside it the kernel's symbols would differ per build.
    let aggregation = bsp.join(".scarlet/scarlet-modules");
    rewrite_bsp_manifest(&bsp, &prepared.bsp_source, &aggregation)?;
    let config_dir = bsp.join(".cargo");
    fs::create_dir_all(&config_dir).map_err(|e| e.to_string())?;
    let config_path = config_dir.join("config.toml");
    let mut config: toml::Value = if config_path.exists() {
        toml::from_str(&fs::read_to_string(&config_path).map_err(|e| path_error(&config_path, e))?)
            .map_err(|e| e.to_string())?
    } else {
        toml::Value::Table(Default::default())
    };
    config
        .as_table_mut()
        .ok_or("BSP Cargo config must be a table")?
        .entry("build")
        .or_insert_with(|| toml::Value::Table(Default::default()))
        .as_table_mut()
        .ok_or("Cargo build config must be a table")?
        .insert(
            "target".into(),
            toml::Value::String(prepared.target.clone()),
        );
    fs::write(
        &config_path,
        toml::to_string(&config).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    fs::create_dir_all(aggregation.join("src")).map_err(|e| e.to_string())?;
    let mut aggregation_toml: toml::Value =
        toml::from_str(&render_manifest_cargo_toml(&prepared.manifest, &stage)?)
            .map_err(|e| e.to_string())?;
    // The manifest renders paths relative to a crate at the project's
    // `.scarlet/scarlet-modules`; every staged source is absolute, so make the
    // paths absolute again for the crate's actual location.
    absolutize_dependency_paths(&mut aggregation_toml, &stage.join(".scarlet/scarlet-modules"));
    fs::write(
        aggregation.join("Cargo.toml"),
        toml::to_string(&aggregation_toml).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    fs::write(
        aggregation.join("src/lib.rs"),
        render_manifest_lib_rs(&prepared.manifest),
    )
    .map_err(|e| e.to_string())?;
    let target_dir = stage.join("target");
    let command = |verb: &str| {
        let mut cmd = Command::new(cargo);
        if let Some(path) = &child_path {
            cmd.env("PATH", path);
        }
        if let Some(config) = &prepared.cargo_config {
            cmd.arg("--config").arg(config);
        }
        // Debug info and panic locations would otherwise record the work
        // directory, which is often a fresh temporary one.
        cmd.arg("-Ztrim-paths")
            .args(["--config", "profile.dev.trim-paths=\"all\""])
            .args(["--config", "profile.release.trim-paths=\"all\""]);
        cmd.arg(verb)
            .arg("--manifest-path")
            .arg(bsp.join("Cargo.toml"))
            .current_dir(&bsp)
            .env("CARGO_TARGET_DIR", &target_dir);
        if locked {
            cmd.arg("--locked");
        }
        if offline {
            cmd.arg("--offline").env("CARGO_NET_OFFLINE", "true");
        }
        cmd
    };
    eprintln!(
        "cargo-scarlet: kernel: checking dependencies with {}",
        cargo.display()
    );
    let metadata = command("metadata")
        .args(["--format-version", "1", "--filter-platform"])
        .arg(&prepared.target)
        .output()
        .map_err(|e| format!("external cargo metadata: {e}"))?;
    if !metadata.status.success() {
        return Err(format!(
            "external cargo metadata failed: {}",
            String::from_utf8_lossy(&metadata.stderr)
        ));
    }
    let parsed: CargoMetadata =
        serde_json::from_slice(&metadata.stdout).map_err(|e| e.to_string())?;
    if parsed
        .packages
        .iter()
        .filter(|pkg| pkg.name == prepared.kernel_package)
        .count()
        != 1
    {
        return Err("kernel dependency graph must contain exactly one selected kernel package; align module/kernel sources".into());
    }
    ensure_disabled_kernel_features(
        &parsed,
        &prepared.kernel_package,
        &prepared.disabled_features,
    )?;
    let value: serde_json::Value =
        serde_json::from_slice(&metadata.stdout).map_err(|e| e.to_string())?;
    let root_id = value["packages"]
        .as_array()
        .ok_or("Cargo metadata missing packages")?
        .iter()
        .find(|pkg| {
            pkg["manifest_path"]
                .as_str()
                .is_some_and(|path| Path::new(path) == bsp.join("Cargo.toml"))
        })
        .and_then(|pkg| pkg["id"].as_str())
        .ok_or("Cargo metadata missing BSP package")?;
    eprintln!(
        "cargo-scarlet: kernel: building BSP {bin} for {}",
        prepared.target
    );
    let mut cmd = command("build");
    cmd.arg("--target")
        .arg(&prepared.target)
        .arg("--bin")
        .arg(bin)
        .arg("--message-format=json-render-diagnostics");
    if release {
        cmd.arg("--release");
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::inherit());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("external cargo build: {e}"))?;
    let mut artifacts = BTreeSet::new();
    let mut read_error = None;
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = match line {
            Ok(line) => line,
            Err(e) => {
                read_error = Some(e);
                break;
            }
        };
        let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
            eprintln!("{line}");
            continue;
        };
        if let Some(rendered) = message["message"]["rendered"].as_str() {
            eprint!("{rendered}");
        }
        if message["reason"] == "compiler-artifact"
            && message["package_id"] == root_id
            && message["target"]["name"] == bin
            && message["profile"]["test"] != true
            && let Some(path) = message["executable"].as_str()
        {
            artifacts.insert(PathBuf::from(path));
        }
    }
    if read_error.is_some() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if let Some(e) = read_error {
        return Err(format!("read Cargo artifacts: {e}"));
    }
    if !status.success() {
        return Err(format!("external cargo build failed: {status}"));
    }
    if artifacts.len() != 1 {
        return Err(format!(
            "Cargo reported {} BSP artifacts; expected one for {bin}",
            artifacts.len()
        ));
    }
    let artifact =
        fs::canonicalize(artifacts.into_iter().next().unwrap()).map_err(|e| e.to_string())?;
    if !artifact.starts_with(&target_dir) || !artifact.is_file() {
        return Err("BSP artifact must be a file in the kernel work directory".into());
    }
    // The resolved inputs are frozen, so report what `cargo scarlet build` would
    // add instead of building something the caller did not describe.
    let rules = link_features::rules(&parsed, &prepared.kernel_package)?;
    if !rules.is_empty() && is_elf_binary(&artifact)? {
        let (nm, _) = cross_tools_for_target(&target_triple_from_build_target(&prepared.target)?);
        if let Some((feature, symbol)) = link_features::needed(
            &parsed,
            &prepared.kernel_package,
            &rules,
            &prepared.disabled_features,
            &link_features::linked_symbols(&nm, &artifact)?,
        )
        .first()
        {
            return Err(format!(
                "the image links {symbol}, which needs kernel feature `{feature}`: set it in scarlet.toml (false builds without it)"
            ));
        }
    }
    let temporary = work.join("kernel.elf.tmp");
    check_not_symlink(&temporary)?;
    fs::copy(&artifact, &temporary).map_err(|e| e.to_string())?;
    let symbol_report = symbols::process(&temporary, symbols)
        .map_err(|e| format!("kernel symbol postprocessing failed: {e}"))?;
    let info = serde_json::json!({ "symbols": symbol_report, "version": 1, "kernel_elf": "kernel.elf", "target": target_triple_from_build_target(&prepared.target)?, "bin": bin,
        "profile": if release { "release" } else { "debug" }, "sha256": sha256_file(&temporary)? });
    fs::write(
        work.join("kernel.json.tmp"),
        serde_json::to_vec_pretty(&info).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    fs::rename(&temporary, work.join("kernel.elf")).map_err(|e| e.to_string())?;
    fs::rename(work.join("kernel.json.tmp"), work.join("kernel.json"))
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn absolutize_dependency_paths(manifest: &mut toml::Value, base: &Path) {
    fn deps(table: &mut toml::value::Table, base: &Path) {
        for section in ["dependencies", "build-dependencies", "dev-dependencies"] {
            if let Some(deps) = table.get_mut(section).and_then(toml::Value::as_table_mut) {
                for spec in deps.iter_mut().filter_map(|(_, spec)| spec.as_table_mut()) {
                    if let Some(path) = spec.get("path").and_then(toml::Value::as_str) {
                        let absolute = normalize_path_lexically(&base.join(path));
                        spec.insert("path".into(), toml::Value::String(absolute.display().to_string()));
                    }
                }
            }
        }
    }
    if let Some(table) = manifest.as_table_mut() {
        deps(table, base);
        if let Some(targets) = table.get_mut("target").and_then(toml::Value::as_table_mut) {
            for target in targets.iter_mut().filter_map(|(_, target)| target.as_table_mut()) {
                deps(target, base);
            }
        }
    }
}

fn rewrite_bsp_manifest(bsp: &Path, source: &Path, aggregation: &Path) -> Result<(), String> {
    fn deps(table: &mut toml::value::Table, source: &Path, aggregation: &Path) -> Result<(), String> {
        for section in ["dependencies", "build-dependencies", "dev-dependencies"] {
            if let Some(deps) = table.get_mut(section).and_then(toml::Value::as_table_mut) {
                for (name, spec) in deps {
                    if let Some(spec) = spec.as_table_mut() {
                        if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                            return Err("external kernel BSP must not inherit workspace dependencies; supply a standalone BSP".into());
                        }
                        if name == "scarlet_modules"
                            || name == "scarlet-modules"
                            || spec.get("package").and_then(toml::Value::as_str)
                                == Some("scarlet-modules")
                        {
                            spec.insert(
                                "path".into(),
                                toml::Value::String(aggregation.display().to_string()),
                            );
                            for key in ["git", "branch", "rev", "tag", "registry"] {
                                spec.remove(key);
                            }
                        } else if let Some(path) = spec.get("path").and_then(toml::Value::as_str) {
                            spec.insert(
                                "path".into(),
                                toml::Value::String(
                                    resolve_path(source, path).display().to_string(),
                                ),
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }
    let path = bsp.join("Cargo.toml");
    let mut manifest: toml::Value =
        toml::from_str(&fs::read_to_string(&path).map_err(|e| path_error(&path, e))?)
            .map_err(|e| e.to_string())?;
    let table = manifest
        .as_table_mut()
        .ok_or("BSP Cargo manifest must be a table")?;
    let package = table
        .get("package")
        .and_then(toml::Value::as_table)
        .ok_or("BSP must be a Cargo package")?;
    if package.contains_key("workspace")
        || package
            .values()
            .any(|v| v.get("workspace").and_then(toml::Value::as_bool) == Some(true))
        || table
            .get("workspace")
            .and_then(|v| v.get("members"))
            .and_then(toml::Value::as_array)
            .is_some_and(|members| !members.is_empty())
    {
        return Err(
            "external kernel BSP must be a standalone Cargo package without workspace inheritance"
                .into(),
        );
    }
    deps(table, source, aggregation)?;
    if let Some(targets) = table.get_mut("target").and_then(toml::Value::as_table_mut) {
        for target in targets
            .iter_mut()
            .filter_map(|(_, value)| value.as_table_mut())
        {
            deps(target, source, aggregation)?;
        }
    }
    table
        .entry("workspace")
        .or_insert_with(|| toml::Value::Table(Default::default()));
    fs::write(path, toml::to_string(&manifest).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())
}

/// An I/O error with the path it concerns, e.g. a path dependency the caller
/// left out of the supplied source tree.
fn path_error(path: impl AsRef<Path>, error: std::io::Error) -> String {
    format!("{}: {error}", path.as_ref().display())
}
