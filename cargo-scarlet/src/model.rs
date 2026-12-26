//! Shared manifest, lock and resolved-input types.

use super::*;

#[derive(Debug, Deserialize)]
pub(crate) struct ModuleConfig {
    pub(crate) enabled: bool,
    pub(crate) package: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) path: Option<String>,
    pub(crate) git: Option<String>,
    pub(crate) rev: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) tag: Option<String>,
    pub(crate) registry: Option<String>,
    pub(crate) features: Option<Vec<String>>,
    #[serde(rename = "default-features")]
    pub(crate) default_features: Option<bool>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub(crate) enum PackageSource {
    Path(String),
    PathTable {
        path: String,
    },
    Git {
        git: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        rev: Option<String>,
    },
}

impl PackageSource {
    pub(crate) fn to_local_path(&self, base_dir: &Path) -> Option<PathBuf> {
        match self {
            PackageSource::Path(p) => Some(resolve_path(base_dir, p)),
            PackageSource::PathTable { path } => Some(resolve_path(base_dir, path)),
            PackageSource::Git { .. } => None,
        }
    }

    pub(crate) fn is_git(&self) -> bool {
        matches!(self, PackageSource::Git { .. })
    }

    pub(crate) fn git_url(&self) -> Option<&str> {
        match self {
            PackageSource::Git { git, .. } => Some(git),
            _ => None,
        }
    }

    pub(crate) fn git_ref(&self) -> Option<String> {
        match self {
            PackageSource::Git {
                branch: Some(b), ..
            } => Some(format!("refs/heads/{b}")),
            PackageSource::Git { tag: Some(t), .. } => Some(format!("refs/tags/{t}")),
            PackageSource::Git { rev: Some(r), .. } => Some(r.clone()),
            _ => None,
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ScarletManifest {
    pub(crate) schema_version: u32,
    #[allow(dead_code)]
    pub(crate) project: ManifestProject,
    #[serde(default)]
    pub(crate) userspace: ManifestUserspace,
    #[serde(default)]
    pub(crate) bsp: Option<ManifestBsp>,
    #[serde(default)]
    pub(crate) kernel: Option<ManifestKernel>,
    #[serde(default)]
    pub(crate) modules: BTreeMap<String, ModuleConfig>,
    #[serde(default)]
    pub(crate) images: BTreeMap<String, ManifestImageSection>,
    #[serde(default)]
    pub(crate) hooks: ManifestHooks,
    #[serde(default)]
    pub(crate) runner: Option<ManifestRunner>,
}

impl ScarletManifest {
    /// Enable a kernel feature the project did not name.
    pub(crate) fn enable_kernel_feature(&mut self, feature: &str) {
        if let Some(bsp) = &mut self.bsp {
            bsp.kernel.features.enable(feature);
        } else if let Some(kernel) = &mut self.kernel {
            kernel.features.insert(feature.to_string(), true);
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ManifestHooks {
    #[serde(default, rename = "post-image")]
    pub(crate) post_image: Option<ManifestHook>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ManifestHook {
    pub(crate) command: String,
    #[serde(default)]
    pub(crate) args: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ManifestRunner {
    pub(crate) command: String,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub(crate) struct ManifestProject {
    pub(crate) name: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ManifestUserspace {
    /// Cargo configuration shared by every userspace package build. This is
    /// separate from the BSP's kernel target and linker configuration.
    #[serde(default, rename = "cargo-config")]
    pub(crate) cargo_config: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ManifestBsp {
    pub(crate) path: String,
    pub(crate) package: String,
    pub(crate) kernel: ManifestBspKernel,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ManifestBspKernel {
    pub(crate) source: PackageSource,
    #[serde(default)]
    pub(crate) features: KernelFeatureConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum KernelFeatureConfig {
    List(Vec<String>),
    States(BTreeMap<String, bool>),
}

impl Default for KernelFeatureConfig {
    fn default() -> Self {
        Self::List(Vec::new())
    }
}

impl KernelFeatureConfig {
    pub(crate) fn enabled(&self) -> Vec<String> {
        match self {
            Self::List(features) => features.clone(),
            Self::States(features) => enabled_feature_names(features),
        }
    }

    pub(crate) fn enable(&mut self, feature: &str) {
        match self {
            Self::List(features) => features.push(feature.to_string()),
            Self::States(features) => {
                features.insert(feature.to_string(), true);
            }
        }
    }

    pub(crate) fn disabled(&self) -> Vec<String> {
        match self {
            Self::List(_) => Vec::new(),
            Self::States(features) => disabled_feature_names(features),
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ManifestKernel {
    pub(crate) package: String,
    pub(crate) source: PackageSource,
    pub(crate) target_json: String,
    #[serde(default)]
    pub(crate) features: BTreeMap<String, bool>,
}

pub(crate) struct BspConfig<'a> {
    pub(crate) root: PathBuf,
    pub(crate) package: &'a str,
    pub(crate) kernel_source: &'a PackageSource,
    pub(crate) kernel_features: Vec<String>,
    pub(crate) disabled_kernel_features: Vec<String>,
    pub(crate) build_target: String,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub(crate) struct ManifestImageSection {
    #[serde(default, rename = "console-root")]
    pub(crate) console_root: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) users: Vec<crate::users::User>,
    pub(crate) format: Option<String>,
    pub(crate) output: Option<String>,
    /// Minimum ext2 filesystem size; the content-based estimate can exceed it.
    #[serde(
        default,
        rename = "min-size-mib",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) min_size_mib: Option<u64>,
    /// Exact ext2 filesystem size, without content-based growth or rounding.
    #[serde(default, rename = "size-mib", skip_serializing_if = "Option::is_none")]
    pub(crate) size_mib: Option<u64>,
    #[serde(default)]
    pub(crate) cmdline: String,
    #[serde(default)]
    pub(crate) dtb: Option<String>,
    #[serde(default)]
    pub(crate) layers: Vec<ManifestLayer>,
    #[serde(default)]
    pub(crate) deps: Vec<String>,
    #[serde(default)]
    pub(crate) partitions: Vec<ManifestGptPartition>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct ManifestGptPartition {
    pub(crate) source: String,
    pub(crate) name: String,
    #[serde(rename = "type")]
    pub(crate) type_name: String,
    #[serde(default)]
    pub(crate) flags: u64,
    #[serde(default)]
    pub(crate) alignment_lba: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(crate) enum ManifestLayer {
    App {
        source: String,
        to: String,
    },
    Bundle {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<PackageSource>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subdir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bundle: Option<String>,
    },
    Copy {
        source: String,
        to: String,
        #[serde(default)]
        template: bool,
    },
    Archive {
        url: String,
        sha256: Sha256Spec,
        format: ArchiveFormat,
        #[serde(default)]
        strip_components: usize,
        to: String,
    },
    Cargo {
        source: PackageSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subdir: Option<String>,
        package: Option<String>,
        bin: Option<String>,
        lib: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
        #[serde(rename = "default-features")]
        #[serde(skip_serializing_if = "Option::is_none")]
        default_features: Option<bool>,
        #[serde(default, skip_serializing_if = "is_false")]
        replace: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        architectures: Vec<String>,
        to: String,
    },
    Script {
        source: String,
        output: Option<String>,
        to: String,
    },
    Image {
        source: String,
        to: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ArchiveFormat {
    Tar,
    TarGz,
    TarZst,
    TarXz,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub(crate) enum Sha256Spec {
    Single(String),
    PerArch(BTreeMap<String, String>),
}

impl Sha256Spec {
    pub(crate) fn resolve(&self, arch: &str) -> Result<String, String> {
        match self {
            Sha256Spec::Single(s) => Ok(s.clone()),
            Sha256Spec::PerArch(map) => map.get(arch).cloned().ok_or_else(|| {
                format!(
                    "archive layer sha256 map is missing entry for arch '{arch}'; have: {}",
                    map.keys().cloned().collect::<Vec<_>>().join(", ")
                )
            }),
        }
    }
}

pub(crate) struct ResolvedSection {
    pub(crate) layers: Vec<ResolvedLayer>,
}

pub(crate) struct ExpandedManifest {
    #[allow(dead_code)]
    pub(crate) project_dir: PathBuf,
    pub(crate) manifest: ScarletManifest,
    pub(crate) sections: BTreeMap<String, ResolvedSection>,
}

#[derive(Serialize)]
pub(crate) struct PluginRequest<'a> {
    pub(crate) project_dir: String,
    pub(crate) section_name: &'a str,
    pub(crate) format: &'a str,
    pub(crate) arch: String,
    pub(crate) kernel_elf: String,
    pub(crate) initramfs: Option<String>,
    pub(crate) output: String,
    pub(crate) section: PluginRequestSection,
}

#[derive(Serialize)]
pub(crate) struct PluginRequestSection {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) limine_efi: Option<String>,
    #[serde(skip_serializing_if = "is_false")]
    pub(crate) no_fetch: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) volume_id: Option<u32>,
    /// FAT timestamps for reproducible images.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source_date_epoch: Option<u64>,
    pub(crate) cmdline: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dtb: Option<String>,
    pub(crate) packages: Vec<PluginRequestPackage>,
}

#[derive(Serialize)]
pub(crate) struct PluginRequestPackage {
    pub(crate) source: String,
    pub(crate) to: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
pub(crate) struct ImageLock {
    #[serde(default)]
    pub(crate) sections: BTreeMap<String, SectionLock>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct SectionLock {
    pub(crate) hash: String,
    #[serde(default)]
    pub(crate) layers: Vec<LayerLock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) files: Vec<FileLock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) packages: Vec<PackageLock>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileLock {
    pub(crate) source: String,
    #[serde(default)]
    pub(crate) to: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) template: bool,
    pub(crate) hash: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PackageLock {
    pub(crate) kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<LockPackageSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) git: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) git_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) resolved_rev: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) package: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) lib: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) subdir: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) features: Vec<String>,
    #[serde(rename = "default-features")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) default_features: Option<bool>,
    #[serde(default)]
    pub(crate) to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) output: Option<String>,
    pub(crate) hash: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(crate) enum LayerLock {
    App {
        source: String,
        to: String,
        hash: String,
    },
    Copy {
        source: String,
        #[serde(default)]
        to: String,
        #[serde(default, skip_serializing_if = "is_false")]
        template: bool,
        hash: String,
    },
    Archive {
        source: LockPackageSource,
        #[serde(default)]
        to: String,
        format: ArchiveFormat,
        #[serde(default)]
        strip_components: usize,
        hash: String,
    },
    Cargo {
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<LockPackageSource>,
        #[serde(skip_serializing_if = "Option::is_none")]
        git: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        git_ref: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        resolved_rev: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        package: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        bin: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lib: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        subdir: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
        #[serde(rename = "default-features")]
        #[serde(skip_serializing_if = "Option::is_none")]
        default_features: Option<bool>,
        #[serde(default)]
        to: String,
        hash: String,
    },
    Script {
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<LockPackageSource>,
        #[serde(default)]
        to: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        hash: String,
    },
}

pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub(crate) enum LockPackageSource {
    Structured(StructuredPackageSource),
    LegacyPath(String),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub(crate) enum StructuredPackageSource {
    Path { path: String },
    Git { url: String, rev: String },
    Archive { url: String, sha256: String },
}

impl LockPackageSource {
    pub(crate) fn path(path: String) -> Self {
        Self::Structured(StructuredPackageSource::Path { path })
    }

    pub(crate) fn git(url: String, rev: String) -> Self {
        Self::Structured(StructuredPackageSource::Git { url, rev })
    }

    pub(crate) fn archive(url: String, sha256: String) -> Self {
        Self::Structured(StructuredPackageSource::Archive { url, sha256 })
    }
}

impl SectionLock {
    pub(crate) fn package_locks(&self) -> impl Iterator<Item = PackageLock> + '_ {
        self.packages
            .iter()
            .cloned()
            .chain(self.layers.iter().filter_map(|layer| match layer {
                LayerLock::Cargo {
                    source,
                    git,
                    git_ref,
                    resolved_rev,
                    package,
                    bin,
                    lib,
                    subdir,
                    features,
                    default_features,
                    to,
                    hash,
                } => Some(PackageLock {
                    kind: "cargo".to_string(),
                    source: source.clone(),
                    git: git.clone(),
                    git_ref: git_ref.clone(),
                    resolved_rev: resolved_rev.clone(),
                    package: package.clone(),
                    bin: bin.clone(),
                    lib: lib.clone(),
                    subdir: subdir.clone(),
                    features: features.clone(),
                    default_features: *default_features,
                    to: to.clone(),
                    output: None,
                    hash: hash.clone(),
                }),
                LayerLock::Script {
                    source,
                    to,
                    output,
                    hash,
                } => Some(PackageLock {
                    kind: "script".to_string(),
                    source: source.clone(),
                    git: None,
                    git_ref: None,
                    resolved_rev: None,
                    package: None,
                    bin: None,
                    lib: None,
                    subdir: None,
                    features: Vec::new(),
                    default_features: None,
                    to: to.clone(),
                    output: output.clone(),
                    hash: hash.clone(),
                }),
                LayerLock::Copy { .. } | LayerLock::Archive { .. } | LayerLock::App { .. } => None,
            }))
    }

    pub(crate) fn copy_locks(&self) -> impl Iterator<Item = FileLock> + '_ {
        self.files
            .iter()
            .cloned()
            .chain(self.layers.iter().filter_map(|layer| match layer {
                LayerLock::Copy {
                    source,
                    to,
                    template,
                    hash,
                } => Some(FileLock {
                    source: source.clone(),
                    to: to.clone(),
                    template: *template,
                    hash: hash.clone(),
                }),
                _ => None,
            }))
    }
}

pub(crate) struct ResolvedPackage {
    pub(crate) kind: Option<String>,
    pub(crate) source: Option<PackageSource>,
    pub(crate) local_source: Option<PathBuf>,
    pub(crate) resolved_rev: Option<String>,
    pub(crate) package_name: Option<String>,
    pub(crate) bin: Option<String>,
    pub(crate) lib: Option<String>,
    pub(crate) subdir: Option<String>,
    pub(crate) features: Vec<String>,
    pub(crate) default_features: Option<bool>,
    pub(crate) from: Option<PathBuf>,
    pub(crate) to: String,
    pub(crate) output: Option<PathBuf>,
}

pub(crate) struct PackageLayerSpec {
    pub(crate) kind: String,
    pub(crate) source: Option<PackageSource>,
    pub(crate) package: Option<String>,
    pub(crate) bin: Option<String>,
    pub(crate) lib: Option<String>,
    pub(crate) subdir: Option<String>,
    pub(crate) features: Vec<String>,
    pub(crate) default_features: Option<bool>,
    pub(crate) from: Option<String>,
    pub(crate) to: String,
    pub(crate) output: Option<String>,
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum ResolvedLayer {
    App { source: PathBuf, to: String },
    Copy(ResolvedFile),
    Archive(ResolvedArchive),
    Package(ResolvedPackage),
    Image { source: String, to: String },
}

pub(crate) struct ResolvedArchive {
    pub(crate) url: String,
    pub(crate) sha256: String,
    pub(crate) format: ArchiveFormat,
    pub(crate) strip_components: usize,
    pub(crate) to: String,
}

impl ResolvedSection {
    pub(crate) fn packages_mut(&mut self) -> impl Iterator<Item = &mut ResolvedPackage> {
        self.layers.iter_mut().filter_map(|layer| match layer {
            ResolvedLayer::Package(pkg) => Some(pkg),
            _ => None,
        })
    }
}

pub(crate) struct TemplateContext {
    pub(crate) arch: String,
    pub(crate) target_triple: String,
    pub(crate) project: String,
}

impl TemplateContext {
    pub(crate) fn arch(&self) -> &str {
        &self.arch
    }

    pub(crate) fn expand(&self, s: &str) -> String {
        s.replace("{target_triple}", &self.target_triple)
            .replace("{arch}", &self.arch)
            .replace("{project}", &self.project)
    }
}

pub(crate) fn expand_templates(s: &str, target_triple: &str, arch: &str) -> String {
    s.replace("{target_triple}", target_triple)
        .replace("{arch}", arch)
}

pub(crate) fn userspace_target_triple(kernel_triple: &str) -> String {
    let arch = kernel_triple.split('-').next().unwrap_or("unknown");
    match arch {
        "aarch64" => "aarch64-unknown-scarlet".to_string(),
        v if v.starts_with("riscv32") => "riscv32gc-unknown-scarlet".to_string(),
        v if v.starts_with("riscv64") => "riscv64gc-unknown-scarlet".to_string(),
        "x86_64" => "x86_64-unknown-scarlet".to_string(),
        _ => kernel_triple.to_string(),
    }
}

#[derive(Debug)]
pub(crate) enum FileSource {
    Local(PathBuf),
    Url(String),
}

pub(crate) struct ResolvedFile {
    pub(crate) source: FileSource,
    pub(crate) to: String,
    pub(crate) template: bool,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct BundleManifest {
    #[serde(default)]
    pub(crate) layers: Vec<ManifestLayer>,
}
