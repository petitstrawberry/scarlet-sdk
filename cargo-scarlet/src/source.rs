//! Manifest loading, source acquisition and recursive bundle resolution.

use super::*;

pub(crate) fn load_manifest(project_dir: &Path) -> Result<ScarletManifest, String> {
    let manifest_path = project_dir.join("scarlet.toml");
    let text = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("failed to read {}: {e}", manifest_path.display()))?;
    let mut root: toml::Value = toml::from_str(&text)
        .map_err(|e| format!("failed to parse {}: {e}", manifest_path.display()))?;

    let local_path = project_dir.join("scarlet.local.toml");
    if local_path.exists() {
        let local_text = fs::read_to_string(&local_path)
            .map_err(|e| format!("failed to read {}: {e}", local_path.display()))?;
        let local_value: toml::Value = toml::from_str(&local_text)
            .map_err(|e| format!("failed to parse {}: {e}", local_path.display()))?;
        merge_toml_into(&mut root, local_value);
        eprintln!("cargo-scarlet: applied overrides from scarlet.local.toml");
    }

    let merged_text = toml::to_string(&root)
        .map_err(|e| format!("failed to re-serialize merged manifest: {e}"))?;
    let manifest: ScarletManifest =
        toml::from_str(&merged_text).map_err(|e| format!("failed to deserialize manifest: {e}"))?;

    if manifest.schema_version != 2 {
        return Err(format!(
            "unsupported schema_version {} (expected 2)",
            manifest.schema_version
        ));
    }

    for (name, image) in &manifest.images {
        if image.min_size_mib.is_some() || image.size_mib.is_some() {
            if !matches!(image.format.as_deref(), Some("ext2" | "gpt-ext2")) {
                return Err(format!(
                    "images.{name}: min-size-mib and size-mib require ext2 or gpt-ext2"
                ));
            }
            ext2_size_kib(0, image.min_size_mib, image.size_mib)
                .map_err(|error| format!("images.{name}: {error}"))?;
        }
    }

    Ok(manifest)
}

pub(crate) fn merge_toml_into(parent: &mut toml::Value, child: toml::Value) {
    match (parent, child) {
        (toml::Value::Table(parent_table), toml::Value::Table(child_table)) => {
            for (key, child_val) in child_table {
                match parent_table.get_mut(&key) {
                    Some(parent_existing) => merge_toml_into(parent_existing, child_val),
                    None => {
                        parent_table.insert(key, child_val);
                    }
                }
            }
        }
        (toml::Value::Array(parent_arr), toml::Value::Array(child_arr)) => {
            parent_arr.extend(child_arr);
        }
        (parent, child) => *parent = child,
    }
}

pub(crate) fn resolve_package(
    pkg: &PackageLayerSpec,
    base_dir: &Path,
    target_triple: &str,
    images: &BTreeMap<String, ManifestImageSection>,
) -> ResolvedPackage {
    let arch = target_triple.split('-').next().unwrap_or("unknown");
    let source = pkg.source.as_ref().map(|s| match s {
        PackageSource::Path(p) => {
            let expanded = expand_templates(p, target_triple, arch);
            PackageSource::Path(expanded)
        }
        PackageSource::PathTable { path } => {
            let expanded = expand_templates(path, target_triple, arch);
            PackageSource::PathTable { path: expanded }
        }
        PackageSource::Git {
            git,
            branch,
            tag,
            rev,
        } => PackageSource::Git {
            git: git.clone(),
            branch: branch.clone(),
            tag: tag.clone(),
            rev: rev.clone(),
        },
    });
    let local_source = source.as_ref().and_then(|s| s.to_local_path(base_dir));
    ResolvedPackage {
        kind: Some(pkg.kind.clone()),
        source,
        local_source,
        resolved_rev: None,
        package_name: pkg.package.clone(),
        bin: pkg.bin.clone(),
        lib: pkg.lib.clone(),
        subdir: pkg
            .subdir
            .as_ref()
            .map(|subdir| expand_templates(subdir, target_triple, arch)),
        features: pkg.features.clone(),
        default_features: pkg.default_features,
        from: pkg.from.as_ref().and_then(|s| {
            if images.contains_key(s.as_str()) {
                None
            } else {
                Some(resolve_path(
                    base_dir,
                    &expand_templates(s, target_triple, arch),
                ))
            }
        }),
        to: expand_templates(&pkg.to, target_triple, arch),
        output: pkg.output.as_ref().map(|o| resolve_path(base_dir, o)),
    }
}

pub(crate) fn git_resolve_rev(url: &str, refspec: &str) -> Result<String, String> {
    let output = Command::new("git")
        .arg("ls-remote")
        .arg(url)
        .arg(refspec)
        .output()
        .map_err(|e| format!("failed to run git ls-remote: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git ls-remote failed for {url}: {stderr}"));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .next()
        .ok_or_else(|| format!("git ls-remote returned no output for {url} {refspec}"))?;
    let rev = line
        .split_whitespace()
        .next()
        .ok_or_else(|| format!("git ls-remote unexpected output: {line}"))?;
    if rev.len() < 40 {
        return Err(format!("git ls-remote unexpected rev: {rev}"));
    }
    Ok(rev[..40].to_string())
}

pub(crate) fn git_cache_dir_for_url(url: &str, cache_base: &Path) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(url.as_bytes());
    let hash = hex::encode(hasher.finalize());
    cache_base.join(&hash[..16])
}

pub(crate) fn git_ensure_checkout(
    url: &str,
    rev: &str,
    cache_base: &Path,
) -> Result<PathBuf, String> {
    let dir = git_cache_dir_for_url(url, cache_base);
    if dir.join(".git").exists() {
        let head_rev = git_current_rev(&dir)?;
        if head_rev == rev {
            return Ok(dir);
        }
        let status = Command::new("git")
            .arg("fetch")
            .arg("origin")
            .current_dir(&dir)
            .status()
            .map_err(|e| format!("git fetch failed: {e}"))?;
        if !status.success() {
            return Err(format!("git fetch failed in {}", dir.display()));
        }
    } else {
        if let Some(parent) = dir.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("failed to create cache dir: {e}"))?;
        }
        let status = Command::new("git")
            .arg("clone")
            .arg(url)
            .arg(&dir)
            .status()
            .map_err(|e| format!("git clone failed: {e}"))?;
        if !status.success() {
            return Err(format!("git clone failed for {url}"));
        }
    }
    let status = Command::new("git")
        .arg("checkout")
        .arg(rev)
        .current_dir(&dir)
        .status()
        .map_err(|e| format!("git checkout failed: {e}"))?;
    if !status.success() {
        return Err(format!("git checkout {rev} failed in {}", dir.display()));
    }
    Ok(dir)
}

pub(crate) fn git_current_rev(dir: &Path) -> Result<String, String> {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .map_err(|e| format!("failed to run git rev-parse: {e}"))?;
    if !output.status.success() {
        return Err(format!("git rev-parse failed in {}", dir.display()));
    }
    let rev = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if rev.len() < 40 {
        return Err(format!("git rev-parse unexpected output: {rev}"));
    }
    Ok(rev[..40].to_string())
}

pub(crate) fn resolve_git_source(
    source: &PackageSource,
    cache_dir: &Path,
    locked_rev: Option<String>,
) -> Result<(PathBuf, String), String> {
    let PackageSource::Git {
        git,
        branch,
        tag,
        rev,
    } = source
    else {
        return Err("source is not a git source".to_string());
    };

    let resolved_rev = if let Some(rev) = locked_rev {
        eprintln!("cargo-scarlet: using locked {} -> {rev}", git);
        rev
    } else {
        let refspec = rev
            .as_deref()
            .or(tag.as_deref())
            .or(branch.as_deref())
            .unwrap_or("HEAD");
        let resolved_rev = if is_full_git_commit_id(refspec) {
            refspec.to_string()
        } else {
            git_resolve_rev(git, refspec)?
        };
        eprintln!(
            "cargo-scarlet: resolved {} {} -> {resolved_rev}",
            git, refspec
        );
        resolved_rev
    };
    let checkout_dir = git_ensure_checkout(git, &resolved_rev, cache_dir)?;
    Ok((checkout_dir, resolved_rev))
}

pub(crate) fn is_full_git_commit_id(revision: &str) -> bool {
    revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn resolve_git_sources(
    expanded: &mut ExpandedManifest,
    project: &Path,
    existing_lock: &ImageLock,
) -> Result<(), String> {
    let cache_dir = project.join(".scarlet/cache/git");
    for (section_name, section) in expanded.sections.iter_mut() {
        for pkg in section.packages_mut() {
            let Some(source @ PackageSource::Git { .. }) = pkg.source.as_ref() else {
                continue;
            };
            if pkg.local_source.is_some() {
                continue;
            }

            let locked_rev = existing_lock
                .sections
                .get(section_name)
                .and_then(|s| {
                    s.package_locks()
                        .find(|p| package_lock_matches_input(project, p, pkg).unwrap_or(false))
                })
                .and_then(|p| p.resolved_rev.clone());
            let (checkout_dir, resolved_rev) = resolve_git_source(source, &cache_dir, locked_rev)?;
            pkg.local_source = Some(checkout_dir);
            pkg.resolved_rev = Some(resolved_rev);
        }
    }
    Ok(())
}

pub(crate) fn resolve_section(
    section: &ManifestImageSection,
    base_dir: &Path,
    ctx: &TemplateContext,
    images: &BTreeMap<String, ManifestImageSection>,
) -> Result<ResolvedSection, String> {
    let layers = resolve_layers(&section.layers, base_dir, ctx, images)?;
    Ok(ResolvedSection { layers })
}

pub(crate) fn resolve_layers(
    layers: &[ManifestLayer],
    base_dir: &Path,
    ctx: &TemplateContext,
    images: &BTreeMap<String, ManifestImageSection>,
) -> Result<Vec<ResolvedLayer>, String> {
    let mut resolved = Vec::new();
    let git_cache_dir = base_dir.join(".scarlet/cache/git");
    resolve_layers_into(&mut resolved, layers, base_dir, ctx, images, &git_cache_dir)?;
    Ok(resolved)
}

pub(crate) fn resolve_bundle_path(
    path: Option<&str>,
    source: Option<&PackageSource>,
    subdir: Option<&str>,
    bundle: Option<&str>,
    base_dir: &Path,
    git_cache_dir: &Path,
) -> Result<PathBuf, String> {
    match source {
        Some(source @ PackageSource::Git { .. }) => {
            let (checkout_dir, _) = resolve_git_source(source, git_cache_dir, None)
                .map_err(|error| format!("failed to resolve git bundle source: {error}"))?;
            let subdir = Path::new(subdir.unwrap_or(""));
            let bundle = Path::new(bundle.unwrap_or("bundle.toml"));
            if subdir.is_absolute() || bundle.is_absolute() {
                return Err(
                    "git bundle source subdir and bundle must be relative to the checkout root"
                        .to_string(),
                );
            }
            Ok(checkout_dir.join(subdir).join(bundle))
        }
        Some(_) => Err(
            "bundle layer source must be a git source; use path for a local bundle file"
                .to_string(),
        ),
        None => path
            .map(|path| resolve_path(base_dir, path))
            .ok_or_else(|| "bundle layer requires path or a git source".to_string()),
    }
}

pub(crate) fn resolve_layers_into(
    resolved: &mut Vec<ResolvedLayer>,
    layers: &[ManifestLayer],
    base_dir: &Path,
    ctx: &TemplateContext,
    images: &BTreeMap<String, ManifestImageSection>,
    git_cache_dir: &Path,
) -> Result<(), String> {
    expand_layers(
        resolved,
        layers,
        base_dir,
        ctx,
        images,
        git_cache_dir,
        &mut Vec::new(),
    )
}

fn expand_layers(
    resolved: &mut Vec<ResolvedLayer>,
    layers: &[ManifestLayer],
    base_dir: &Path,
    ctx: &TemplateContext,
    images: &BTreeMap<String, ManifestImageSection>,
    git_cache_dir: &Path,
    bundle_stack: &mut Vec<PathBuf>,
) -> Result<(), String> {
    for layer in layers {
        match layer {
            ManifestLayer::App { source, to } => {
                let to = ctx.expand(to);
                let name = to
                    .strip_prefix("/applications/")
                    .ok_or("app layers must stage under /applications")?;
                if name.contains('/') || !name.ends_with(".app") {
                    return Err("app layer destination must be /applications/<slug>.app".into());
                }
                resolved.push(ResolvedLayer::App {
                    source: resolve_path(base_dir, &ctx.expand(source)),
                    to,
                });
            }
            ManifestLayer::Bundle {
                path,
                source,
                subdir,
                bundle,
            } => {
                let path = path.as_deref().map(|path| ctx.expand(path));
                let subdir = subdir.as_deref().map(|subdir| ctx.expand(subdir));
                let bundle = bundle.as_deref().map(|bundle| ctx.expand(bundle));
                let bundle_path = resolve_bundle_path(
                    path.as_deref(),
                    source.as_ref(),
                    subdir.as_deref(),
                    bundle.as_deref(),
                    base_dir,
                    git_cache_dir,
                )?;
                let identity = fs::canonicalize(&bundle_path).map_err(|e| {
                    format!("failed to resolve bundle {}: {e}", bundle_path.display())
                })?;
                if bundle_stack.contains(&identity) {
                    let chain = bundle_stack
                        .iter()
                        .chain(std::iter::once(&identity))
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join(" -> ");
                    return Err(format!("bundle cycle detected: {chain}"));
                }
                if bundle_stack.len() >= 128 {
                    return Err("bundle nesting exceeds 128 levels".into());
                }
                let bundle_dir = bundle_path.parent().unwrap_or(Path::new("."));
                let text = fs::read_to_string(&bundle_path)
                    .map_err(|e| format!("failed to read bundle {}: {e}", bundle_path.display()))?;
                let bundle: BundleManifest = toml::from_str(&text).map_err(|e| {
                    format!("failed to parse bundle {}: {e}", bundle_path.display())
                })?;
                bundle_stack.push(identity);
                expand_layers(
                    resolved,
                    &bundle.layers,
                    bundle_dir,
                    ctx,
                    images,
                    git_cache_dir,
                    bundle_stack,
                )?;
                bundle_stack.pop();
            }
            ManifestLayer::Copy {
                source,
                to,
                template,
            } => {
                let expanded_source = ctx.expand(source);
                let source = if expanded_source.starts_with("https://")
                    || expanded_source.starts_with("http://")
                {
                    FileSource::Url(expanded_source)
                } else {
                    FileSource::Local(resolve_path(base_dir, &expanded_source))
                };
                resolved.push(ResolvedLayer::Copy(ResolvedFile {
                    source,
                    to: ctx.expand(to),
                    template: *template,
                }));
            }
            ManifestLayer::Archive {
                url,
                sha256,
                format,
                strip_components,
                to,
            } => {
                let url = ctx.expand(url);
                let sha256 = sha256
                    .resolve(ctx.arch())
                    .and_then(|sha256| normalize_sha256(&sha256))
                    .map_err(|error| format!("archive layer {url}: {error}"))?;
                resolved.push(ResolvedLayer::Archive(ResolvedArchive {
                    url,
                    sha256,
                    format: format.clone(),
                    strip_components: *strip_components,
                    to: ctx.expand(to),
                }));
            }
            ManifestLayer::Cargo {
                source,
                subdir,
                package,
                bin,
                lib,
                features,
                default_features,
                replace,
                architectures,
                to,
            } => {
                if !architectures.is_empty() && !architectures.iter().any(|arch| arch == ctx.arch())
                {
                    continue;
                }
                validate_cargo_selectors(bin.as_deref(), lib.as_deref())?;
                let pkg = PackageLayerSpec {
                    kind: "cargo".to_string(),
                    source: Some(source.clone()),
                    package: package.clone(),
                    bin: bin.clone(),
                    lib: lib.clone(),
                    subdir: subdir.clone(),
                    features: features.clone(),
                    default_features: *default_features,
                    from: None,
                    to: to.clone(),
                    output: None,
                };
                let resolved_pkg = resolve_package(&pkg, base_dir, &ctx.target_triple, images);
                if *replace {
                    resolved.retain(|layer| {
                        !matches!(
                            layer,
                            ResolvedLayer::Package(existing)
                                if existing.kind.as_deref() == Some("cargo")
                                    && existing.to == resolved_pkg.to
                        )
                    });
                }
                resolved.push(ResolvedLayer::Package(resolved_pkg));
            }
            ManifestLayer::Script { source, output, to } => {
                let pkg = PackageLayerSpec {
                    kind: "script".to_string(),
                    source: Some(PackageSource::Path(source.clone())),
                    package: None,
                    bin: None,
                    lib: None,
                    subdir: None,
                    features: Vec::new(),
                    default_features: None,
                    from: None,
                    to: to.clone(),
                    output: output.clone(),
                };
                resolved.push(ResolvedLayer::Package(resolve_package(
                    &pkg,
                    base_dir,
                    &ctx.target_triple,
                    images,
                )));
            }
            ManifestLayer::Image { source, to } => {
                if !images.contains_key(source) {
                    return Err(format!("image layer references unknown image '{}'", source));
                }
                resolved.push(ResolvedLayer::Image {
                    source: source.clone(),
                    to: ctx.expand(to),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn expand_manifest(project_dir: &Path) -> Result<ExpandedManifest, String> {
    expand_manifest_for_images(project_dir, &[])
}

pub(crate) fn fetch_url_to_path(url: &str, dest: &Path) -> Result<(), String> {
    if let Some(rest) = url.strip_prefix("file://") {
        let source = Path::new(rest);
        fs::copy(source, dest).map_err(|e| {
            format!(
                "failed to copy file:// URL {url} to {}: {e}",
                dest.display()
            )
        })?;
        return Ok(());
    }

    let dest_str = dest
        .to_str()
        .ok_or_else(|| format!("destination path is not UTF-8: {}", dest.display()))?;
    let status = Command::new("curl")
        .args(["-fsSL", "-o", dest_str, url])
        .status()
        .map_err(|e| format!("failed to run curl: {e}"))?;
    if !status.success() {
        return Err(format!("curl failed to fetch {url}"));
    }
    Ok(())
}

pub(crate) fn fetch_url_cached(
    url: &str,
    cache_dir: &Path,
    expected_hash: Option<&str>,
) -> Result<(PathBuf, String), String> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut hasher);
    let hash = format!("{:016x}", hasher.finish());

    let url_path = url.split('?').next().unwrap_or(url);
    let basename = url_path.rsplit('/').next().unwrap_or("download");
    let cached_name = format!("{}-{}", &hash[..12], basename);
    let cached_path = cache_dir.join(&cached_name);

    if !cached_path.exists() {
        fs::create_dir_all(cache_dir)
            .map_err(|e| format!("failed to create cache dir {}: {e}", cache_dir.display()))?;

        eprintln!("cargo-scarlet: fetching {}", url);
        if let Err(e) = fetch_url_to_path(url, &cached_path) {
            let _ = fs::remove_file(&cached_path);
            return Err(e);
        }
    }

    let actual_hash = sha256_file(&cached_path)?;
    if let Some(expected) = expected_hash
        && actual_hash != expected
    {
        return Err(format!(
            "hash mismatch for {}: expected {}, got {}",
            url, expected, actual_hash
        ));
    }

    Ok((cached_path, actual_hash))
}

pub(crate) fn fetch_archive_by_sha256(
    url: &str,
    expected_sha256: &str,
    cache_dir: &Path,
) -> Result<PathBuf, String> {
    let expected_sha256 = normalize_sha256(expected_sha256)?;
    let hash = expected_sha256
        .strip_prefix("sha256:")
        .ok_or("normalized SHA-256 is missing sha256: prefix")?;
    let cached_path = cache_dir.join(hash);

    if cached_path.exists() {
        let actual_sha256 = sha256_file(&cached_path)?;
        if actual_sha256 != expected_sha256 {
            return Err(format!(
                "archive SHA-256 mismatch for {url}: expected {expected_sha256}, got {actual_sha256}"
            ));
        }
        return Ok(cached_path);
    }

    fs::create_dir_all(cache_dir).map_err(|error| {
        format!(
            "failed to create cache dir {}: {error}",
            cache_dir.display()
        )
    })?;
    let temporary_path = cache_dir.join(format!(".{hash}.tmp-{}", std::process::id()));

    if let Err(e) = fetch_url_to_path(url, &temporary_path) {
        let _ = fs::remove_file(&temporary_path);
        return Err(e);
    }
    let actual_sha256 = sha256_file(&temporary_path)?;
    if actual_sha256 != expected_sha256 {
        let _ = fs::remove_file(&temporary_path);
        return Err(format!(
            "archive SHA-256 mismatch for {url}: expected {expected_sha256}, got {actual_sha256}"
        ));
    }

    fs::rename(&temporary_path, &cached_path).map_err(|error| {
        format!(
            "failed to move downloaded archive {} into {}: {error}",
            temporary_path.display(),
            cached_path.display()
        )
    })?;
    Ok(cached_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundles_detect_cycles_but_allow_repeated_noncyclic_includes() {
        let root =
            std::env::temp_dir().join(format!("scarlet-bundle-cycles-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let ctx = TemplateContext {
            arch: "aarch64".into(),
            target_triple: "aarch64-unknown-none-elf".into(),
            project: "cycles".into(),
        };
        let layers: BundleManifest =
            toml::from_str("[[layers]]\nkind = 'bundle'\npath = 'a.toml'\n").unwrap();
        fs::write(
            root.join("a.toml"),
            "[[layers]]\nkind = 'bundle'\npath = './b.toml'\n",
        )
        .unwrap();
        fs::write(
            root.join("b.toml"),
            "[[layers]]\nkind = 'bundle'\npath = './a.toml'\n",
        )
        .unwrap();
        let cycle = resolve_layers(&layers.layers, &root, &ctx, &BTreeMap::new())
            .err()
            .unwrap();
        fs::write(
            root.join("b.toml"),
            "[[layers]]\nkind = 'copy'\nsource = 'data'\nto = '/data'\n",
        )
        .unwrap();
        let repeated: BundleManifest = toml::from_str("[[layers]]\nkind = 'bundle'\npath = 'a.toml'\n[[layers]]\nkind = 'bundle'\npath = 'a.toml'\n").unwrap();
        let result = resolve_layers(&repeated.layers, &root, &ctx, &BTreeMap::new());
        fs::remove_dir_all(root).unwrap();
        assert!(cycle.contains("bundle cycle detected"), "{cycle}");
        assert_eq!(result.unwrap().len(), 2);
    }
}
