//! External input bindings and artifact-only resolution. No build commands.
use super::*;

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InputSet {
    pub version: u32,
    pub inputs: BTreeMap<String, Input>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub path: PathBuf,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

pub(crate) struct ResolvedArtifacts {
    pub expanded: ExpandedManifest,
    pub target: String,
    pub bindings: InputSet,
    pub limine_efi: Option<PathBuf>,
    pub frozen: bool,
    archives: BTreeMap<String, PathBuf>,
}

pub(crate) struct Resolver {
    supplied: InputSet,
    resolved: InputSet,
    no_fetch: bool,
    frozen: bool,
    cache: PathBuf,
    stack: Vec<PathBuf>,
    archives: BTreeMap<String, PathBuf>,
}

pub(crate) fn read(path: Option<&Path>) -> Result<InputSet, String> {
    let Some(path) = path else {
        return Ok(InputSet {
            version: 1,
            ..InputSet::default()
        });
    };
    let mut set: InputSet = serde_json::from_slice(&fs::read(path).map_err(|e| e.to_string())?)
        .map_err(|e| format!("invalid resolved inputs: {e}"))?;
    if set.version != 1 {
        return Err(format!(
            "unsupported resolved inputs version {}",
            set.version
        ));
    }
    for (identity, input) in &mut set.inputs {
        if !input.path.is_absolute() {
            return Err(format!("resolved input {identity} needs an absolute path"));
        }
        input.path = fs::canonicalize(&input.path).map_err(|e| format!("input {identity}: {e}"))?;
        if digest(&input.path)? != normalize_sha256(&input.sha256)? {
            return Err(format!("resolved input hash mismatch: {identity}"));
        }
    }
    Ok(set)
}

impl Resolver {
    pub fn new(supplied: InputSet, work: &Path, no_fetch: bool, frozen: bool) -> Self {
        Self {
            supplied,
            resolved: InputSet {
                version: 1,
                ..InputSet::default()
            },
            no_fetch,
            frozen,
            cache: work.join(".scarlet/cache"),
            stack: Vec::new(),
            archives: BTreeMap::new(),
        }
    }

    fn bind(
        &mut self,
        identity: String,
        fallback: Option<PathBuf>,
        revision: Option<String>,
    ) -> Result<PathBuf, String> {
        let input = if let Some(input) = self.supplied.inputs.get(&identity) {
            if let Some(expected) = revision.as_deref()
                && input.revision.as_deref() != Some(expected)
            {
                return Err(format!("revision mismatch for {identity}"));
            }
            input.clone()
        } else {
            if self.frozen {
                return Err(format!("frozen inputs missing {identity}"));
            }
            let path = fallback.ok_or_else(|| {
                format!("unresolved input {identity}; supply a resolved input binding")
            })?;
            let path =
                fs::canonicalize(&path).map_err(|e| format!("input {}: {e}", path.display()))?;
            Input {
                sha256: digest(&path)?,
                path,
                revision,
            }
        };
        let path = input.path.clone();
        self.resolved.inputs.insert(identity, input);
        Ok(path)
    }

    pub fn file(&mut self, source: &str, base: &Path) -> Result<PathBuf, String> {
        let remote = source.starts_with("http://") || source.starts_with("https://");
        let identity = if remote || source.starts_with("input:") {
            source.to_string()
        } else {
            format!(
                "file:{}",
                normalize_path_lexically(&resolve_path(base, source)).display()
            )
        };
        let path = if self.supplied.inputs.contains_key(&identity) || self.frozen {
            None
        } else if remote {
            if self.no_fetch {
                return Err(format!("--no-fetch: unresolved URL {source}"));
            }
            Some(fetch_url_cached(source, &self.cache.join("files"), None)?.0)
        } else if source.starts_with("input:") {
            None
        } else {
            Some(resolve_path(base, source))
        };
        self.bind(identity, path, None)
    }

    pub fn source_tree(
        &mut self,
        source: &PackageSource,
        base: &Path,
        ctx: &TemplateContext,
    ) -> Result<PathBuf, String> {
        if let PackageSource::Git {
            git,
            rev,
            branch,
            tag,
        } = source
        {
            if [rev.is_some(), branch.is_some(), tag.is_some()]
                .into_iter()
                .filter(|v| *v)
                .count()
                > 1
            {
                return Err("Git inputs must specify only one of rev, branch or tag".into());
            }
            let selector = if let Some(rev) = rev {
                format!("rev:{rev}")
            } else if let Some(branch) = branch {
                format!("branch:{branch}")
            } else if let Some(tag) = tag {
                format!("tag:{tag}")
            } else {
                "HEAD".into()
            };
            let identity = format!("git:{git}#{selector}");
            let expected = rev.as_ref().filter(|r| is_full_git_commit_id(r)).cloned();
            let (fallback, revision) = if self.supplied.inputs.contains_key(&identity)
                || self.frozen
            {
                let bound = self.supplied.inputs.get(&identity);
                if !bound
                    .and_then(|v| v.revision.as_deref())
                    .is_some_and(is_full_git_commit_id)
                {
                    return Err(format!(
                        "Git binding requires an exact revision: {identity}"
                    ));
                }
                (None, expected)
            } else {
                if self.no_fetch {
                    return Err(format!("--no-fetch: unresolved Git input {identity}"));
                }
                let (path, revision) = resolve_git_source(source, &self.cache.join("git"), None)?;
                (Some(path), Some(revision))
            };
            self.bind(identity, fallback, revision)
        } else {
            let path = match source {
                PackageSource::Path(path) | PackageSource::PathTable { path } => path,
                PackageSource::Git { .. } => unreachable!(),
            };
            self.file(&ctx.expand(path), base)
        }
    }

    pub fn has_binding(&self, identity: &str) -> bool {
        self.supplied.inputs.contains_key(identity)
    }

    pub fn finish(self) -> InputSet {
        self.resolved
    }

    fn bundle(
        &mut self,
        layer: &ManifestLayer,
        base: &Path,
        ctx: &TemplateContext,
    ) -> Result<PathBuf, String> {
        let ManifestLayer::Bundle {
            path,
            source,
            subdir,
            bundle,
        } = layer
        else {
            unreachable!()
        };
        if let Some(source @ PackageSource::Git { .. }) = source {
            let checkout = self.source_tree(source, base, ctx)?;
            let subdir = ctx.expand(subdir.as_deref().unwrap_or(""));
            let bundle = ctx.expand(bundle.as_deref().unwrap_or("bundle.toml"));
            let path = normalize_path_lexically(&checkout.join(subdir).join(bundle));
            let canonical = fs::canonicalize(path).map_err(|e| e.to_string())?;
            if !canonical.starts_with(fs::canonicalize(checkout).map_err(|e| e.to_string())?) {
                return Err("Git bundle path escapes its resolved checkout".into());
            }
            Ok(canonical)
        } else if source.is_some() {
            Err("bundle source must be Git; use path for local bundles".into())
        } else {
            self.file(
                &ctx.expand(path.as_deref().ok_or("bundle requires path or source")?),
                base,
            )
        }
    }

    fn layers(
        &mut self,
        layers: &[ManifestLayer],
        base: &Path,
        ctx: &TemplateContext,
        images: &BTreeMap<String, ManifestImageSection>,
    ) -> Result<Vec<ResolvedLayer>, String> {
        let mut result = Vec::new();
        for layer in layers {
            match layer {
                ManifestLayer::Cargo { .. } | ManifestLayer::Script { .. } =>
                    return Err("artifact composition rejects Cargo/script build layers; use externally built copy inputs or the legacy image command".into()),
                ManifestLayer::Bundle { .. } => {
                    let path = self.bundle(layer, base, ctx)?;
                    let identity = fs::canonicalize(&path).map_err(|e| e.to_string())?;
                    if self.stack.contains(&identity) { return Err(format!("bundle cycle detected: {}", path.display())); }
                    if self.stack.len() >= 128 { return Err("bundle nesting exceeds 128 levels".into()); }
                    self.stack.push(identity);
                    let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
                    let bundle: BundleManifest = toml::from_str(&text).map_err(|e| format!("bundle {}: {e}", path.display()))?;
                    result.extend(self.layers(&bundle.layers, path.parent().unwrap(), ctx, images)?);
                    self.stack.pop();
                }
                ManifestLayer::Copy { source, to, template } => result.push(ResolvedLayer::Copy(ResolvedFile {
                    source: FileSource::Local(self.file(&ctx.expand(source), base)?), to: ctx.expand(to), template: *template,
                })),
                ManifestLayer::App { source, to } => {
                    let path = self.file(&ctx.expand(source), base)?;
                    if path.extension().is_none_or(|v| v != "app") { return Err("artifact composition requires a prebuilt .app directory".into()); }
                    app::validate(&path, &userspace_target_triple(&ctx.target_triple))?;
                    result.push(ResolvedLayer::Copy(ResolvedFile { source: FileSource::Local(path), to: ctx.expand(to), template: false }));
                }
                ManifestLayer::Archive { url, sha256, format, strip_components, to } => {
                    let url = ctx.expand(url);
                    let expected = normalize_sha256(&sha256.resolve(ctx.arch())?)?;
                    let path = if self.supplied.inputs.contains_key(&url) || self.frozen { self.bind(url.clone(), None, None)? }
                        else {
                            if self.no_fetch { return Err(format!("--no-fetch: unresolved archive {url}")); }
                            let path = fetch_archive_by_sha256(&url, &expected, &self.cache.join("files"))?;
                            self.bind(url.clone(), Some(path), None)?
                        };
                    if sha256_file(&path)? != expected { return Err(format!("archive hash mismatch: {url}")); }
                    self.archives.insert(format!("{url}\n{expected}"), path);
                    result.push(ResolvedLayer::Archive(ResolvedArchive { url, sha256: expected, format: format.clone(), strip_components: *strip_components, to: ctx.expand(to) }));
                }
                ManifestLayer::Image { source, to } => {
                    if !images.contains_key(source) { return Err(format!("unknown image {source}")); }
                    result.push(ResolvedLayer::Image { source: source.clone(), to: ctx.expand(to) });
                }
            }
        }
        Ok(result)
    }

    pub fn resolve(
        mut self,
        project: &Path,
        target: Option<&str>,
        selected: &[String],
        limine_efi: Option<&Path>,
    ) -> Result<ResolvedArtifacts, String> {
        // These identities also pin manifest edits and local overrides in frozen mode.
        for file in ["scarlet.toml", "scarlet.local.toml"] {
            if file == "scarlet.toml" || project.join(file).exists() {
                let bound = self.file(file, project)?;
                if fs::canonicalize(bound).map_err(|e| e.to_string())?
                    != fs::canonicalize(project.join(file)).map_err(|e| e.to_string())?
                {
                    return Err(
                        "project manifest bindings must identify the actual manifest".into(),
                    );
                }
            }
        }
        let mut manifest = load_manifest(project)?;
        select_manifest_images(&mut manifest.images, selected)?;
        let target = match target {
            Some(value) => target_triple_from_build_target(value)?,
            None => {
                if let Some(bsp) = &manifest.bsp {
                    let path = format!("{}/.cargo/config.toml", bsp.path);
                    let bound = self.file(&path, project)?;
                    if fs::canonicalize(bound).map_err(|e| e.to_string())?
                        != fs::canonicalize(project.join(path)).map_err(|e| e.to_string())?
                    {
                        return Err(
                            "BSP target binding must identify the actual configuration".into()
                        );
                    }
                }
                target_triple_from_build_target(
                    &manifest_bsp_config(&manifest, project)?.build_target,
                )?
            }
        };
        let raw_arch = target.split('-').next().unwrap_or("unknown");
        let arch = if raw_arch.starts_with("riscv64") {
            "riscv64"
        } else if raw_arch.starts_with("riscv32") {
            "riscv32"
        } else {
            raw_arch
        };
        let ctx = TemplateContext {
            arch: arch.into(),
            target_triple: target.clone(),
            project: manifest.project.name.clone(),
        };
        let mut sections = BTreeMap::new();
        for (name, section) in &manifest.images {
            sections.insert(
                name.clone(),
                ResolvedSection {
                    layers: self.layers(&section.layers, project, &ctx, &manifest.images)?,
                },
            );
        }
        for section in manifest.images.values_mut() {
            if let Some(dtb) = &section.dtb {
                section.dtb = Some(self.file(&ctx.expand(dtb), project)?.display().to_string());
            }
        }
        let limine_efi = limine_efi
            .map(|p| self.file(&p.display().to_string(), project))
            .transpose()?;
        Ok(ResolvedArtifacts {
            expanded: ExpandedManifest {
                project_dir: project.to_path_buf(),
                manifest,
                sections,
            },
            target,
            bindings: self.resolved,
            archives: self.archives,
            limine_efi,
            frozen: self.frozen,
        })
    }
}

impl ResolvedArtifacts {
    pub fn archive_path(&self, archive: &ResolvedArchive) -> Result<&Path, String> {
        self.archives
            .get(&format!("{}\n{}", archive.url, archive.sha256))
            .map(PathBuf::as_path)
            .ok_or_else(|| format!("unresolved archive {}", archive.url))
    }

    pub fn validate(
        &self,
        expanded: &ExpandedManifest,
        work: &Path,
        kernel: &Path,
    ) -> Result<(), String> {
        topo_sort_images(&expanded.manifest.images)?;
        let mut outputs = BTreeSet::new();
        for (name, cfg) in &expanded.manifest.images {
            if name.is_empty() || name.contains(['/', '\\']) || name == "." || name == ".." {
                return Err("invalid image name".into());
            }
            let output = cfg.output.as_deref().unwrap_or(".scarlet/images/output");
            if !safe_relative(Path::new(output)) || Path::new(output).file_name().is_none() {
                return Err(format!("image {name} output must stay within --work-dir"));
            }
            let output_path = normalize_path_lexically(&work.join(output));
            let staging = work.join(".scarlet/staging");
            if output_path.starts_with(work.join(".scarlet/image-stamps"))
                || output_path.starts_with(work.join(".scarlet/cache"))
                || output_path.starts_with(&staging)
                || staging.starts_with(&output_path)
                || output_path == work.join("scarlet.lock")
                || output_path == work.join(".scarlet-operation.lock")
            {
                return Err("image output overlaps SDK working state".into());
            }
            if !outputs.insert(output_path.clone()) {
                return Err("multiple images share an output path".into());
            }
            for input in self.bindings.inputs.values() {
                if output_path == input.path
                    || (input.path.is_dir() && output_path.starts_with(&input.path))
                    || input.path.starts_with(&output_path)
                    || input.path.starts_with(&staging)
                {
                    return Err("image output/staging overlaps an input".into());
                }
            }
            ensure_no_symlink_ancestors(work, &work.join(output))?;
            check_not_symlink(&work.join(output))?;
            ensure_no_symlink_ancestors(
                work,
                &work.join(format!(".scarlet/staging/{name}/placeholder")),
            )?;
            if !matches!(
                cfg.format.as_deref(),
                Some("newc" | "ext2" | "gpt-ext2" | "gpt" | "limine-uefi")
            ) {
                return Err(format!("unsupported image format for {name}"));
            }
            if cfg.format.as_deref() == Some("limine-uefi")
                && (!kernel.is_file() || self.limine_efi.as_ref().is_none_or(|p| !p.is_file()))
            {
                return Err(
                    "Limine composition requires explicit --kernel-elf and --limine-efi artifacts"
                        .into(),
                );
            }
            if cfg.format.as_deref() == Some("limine-uefi")
                && initramfs_path_from_layers(
                    work,
                    &expanded.manifest.images,
                    &expanded.sections[name],
                )
                .is_none()
            {
                return Err("Limine composition requires an explicit /boot/initramfs input".into());
            }
            if cfg.format.as_deref() != Some("gpt") && !cfg.partitions.is_empty() {
                return Err("partition declarations require gpt format".into());
            }
            if cfg.format.as_deref() == Some("gpt") && !expanded.sections[name].layers.is_empty() {
                return Err("gpt composition accepts partition references, not file layers".into());
            }
            if let Some(dtb) = &cfg.dtb
                && !Path::new(dtb).is_file()
            {
                return Err("resolved DTB must be a file".into());
            }
            if cfg.format.as_deref() == Some("limine-uefi") {
                let parent = output_path.parent().ok_or("invalid boot image output")?;
                let plugin_work = parent.join(".limine-work");
                ensure_no_symlink_ancestors(work, &plugin_work.join("placeholder"))?;
                if self.bindings.inputs.values().any(|input| {
                    input.path.starts_with(&plugin_work)
                        || (input.path.is_dir() && plugin_work.starts_with(&input.path))
                }) {
                    return Err("Limine working state overlaps an input".into());
                }
            }
            for partition in &cfg.partitions {
                if !cfg.deps.contains(&partition.source) {
                    return Err(format!(
                        "image {name} must declare dependency {}",
                        partition.source
                    ));
                }
            }
            for layer in &expanded
                .sections
                .get(name)
                .ok_or("image not resolved")?
                .layers
            {
                let to = match layer {
                    ResolvedLayer::Copy(file) => {
                        if cfg.format.as_deref() == Some("limine-uefi")
                            && !matches!(&file.source, FileSource::Local(path) if path.is_file())
                        {
                            return Err("Limine composition requires file inputs".into());
                        }
                        if !matches!(file.source, FileSource::Local(_)) {
                            return Err("composition received unresolved URL".into());
                        }
                        &file.to
                    }
                    ResolvedLayer::Archive(archive) => {
                        if cfg.format.as_deref() == Some("limine-uefi") {
                            return Err("extract archives into a filesystem image before Limine composition".into());
                        }
                        self.archive_path(archive)?;
                        &archive.to
                    }
                    ResolvedLayer::Image { source, to } => {
                        if !cfg.deps.contains(source) {
                            return Err(format!("image {name} must declare dependency {source}"));
                        }
                        to
                    }
                    ResolvedLayer::App { .. } | ResolvedLayer::Package(_) => {
                        return Err("composition received a build layer".into());
                    }
                };
                if !safe_relative(Path::new(to.trim_start_matches('/'))) {
                    return Err(format!("invalid image destination {to}"));
                }
            }
        }
        for input in self.bindings.inputs.values() {
            if input.path == work.join("scarlet.lock")
                || input.path == work.join(".scarlet-operation.lock")
            {
                return Err("input overlaps SDK lock state".into());
            }
            if input.path.is_dir() && work.starts_with(&input.path) {
                return Err("work directory must not be inside an input tree".into());
            }
        }
        Ok(())
    }
}

fn safe_relative(path: &Path) -> bool {
    !path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// Hash content, file types, symlink targets and permission bits, never host mtimes.
pub(crate) fn digest(path: &Path) -> Result<String, String> {
    fn walk(path: &Path, hash: &mut Sha256) -> Result<(), String> {
        let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        hash.update(unix_mode(&meta).to_le_bytes());
        if meta.file_type().is_symlink() {
            hash.update(b"link\0");
            let target = fs::read_link(path).map_err(|e| e.to_string())?;
            let bytes = target.as_os_str().as_encoded_bytes();
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        } else if meta.is_dir() {
            hash.update(b"dir\0");
            let entries = sorted_dir_entries(path)?;
            hash.update((entries.len() as u64).to_le_bytes());
            for entry in entries {
                let name = entry.file_name();
                let bytes = name.as_encoded_bytes();
                hash.update((bytes.len() as u64).to_le_bytes());
                hash.update(bytes);
                walk(&entry.path(), hash)?;
            }
        } else if meta.is_file() {
            hash.update(b"file\0");
            hash.update(meta.len().to_le_bytes());
            let mut file =
                fs::File::open(path).map_err(|e| format!("read input {}: {e}", path.display()))?;
            let mut buf = [0; 8192];
            loop {
                let count = file.read(&mut buf).map_err(|e| e.to_string())?;
                if count == 0 {
                    break;
                }
                hash.update(&buf[..count]);
            }
        } else {
            return Err(format!("unsupported input file type: {}", path.display()));
        }
        Ok(())
    }
    let mut hash = Sha256::new();
    walk(path, &mut hash)?;
    Ok(format!("sha256:{:x}", hash.finalize()))
}

/// Resolve existing symlink ancestors before creating an external work/output path.
pub(crate) fn writable_path(path: &Path) -> Result<PathBuf, String> {
    let absolute = absolutize_from_current_dir(path)?;
    let mut ancestor = absolute.as_path();
    let mut tail = Vec::new();
    while !ancestor.exists() {
        tail.push(
            ancestor
                .file_name()
                .ok_or("invalid writable path")?
                .to_os_string(),
        );
        ancestor = ancestor.parent().ok_or("invalid writable parent")?;
    }
    let mut resolved = fs::canonicalize(ancestor)
        .map_err(|e| format!("resolve writable ancestor {}: {e}", ancestor.display()))?;
    for component in tail.into_iter().rev() {
        resolved.push(component);
    }
    Ok(normalize_path_lexically(&resolved))
}
