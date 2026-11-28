//! Legacy image orchestration; build and fetch adapters will move outside composition.

use super::*;

pub(crate) fn build_manifest_image(
    project: &Path,
    target: Option<String>,
    release: bool,
    kernel_elf: Option<PathBuf>,
    no_build: bool,
    locked: bool,
    selected: &[String],
) -> Result<(), String> {
    let mut expanded = generate_from_manifest_for_images(project, selected)?;
    let existing_lock = load_lock(project);
    if locked {
        validate_locked_archive_layers(&expanded, &existing_lock)?;
    }

    if !no_build {
        cargo_build_manifest(
            project,
            &expanded,
            target.as_deref(),
            release,
            "build",
            &[],
            locked,
        )?;
        inject_ksym_section_manifest(project, &expanded, target.as_deref(), release)?;
    }

    let kernel_elf = match kernel_elf {
        Some(path) => absolutize_from_current_dir(&path)?,
        None => {
            let bsp = manifest_bsp_config(&expanded.manifest, project)?;
            let build_target = target.as_deref().unwrap_or(&bsp.build_target);
            let target_triple = target_triple_from_build_target(build_target)?;
            let profile = if release { "release" } else { "debug" };
            let path = bsp
                .root
                .join("target")
                .join(&target_triple)
                .join(profile)
                .join("scarlet");
            if !path.exists() {
                return Err(format!("BSP executable not found: {}", path.display()));
            }
            path
        }
    };

    let bsp = manifest_bsp_config(&expanded.manifest, project)?;
    let build_target = target.as_deref().unwrap_or(&bsp.build_target);
    let target_triple = target_triple_from_build_target(build_target)?;
    resolve_git_sources(&mut expanded, project, &existing_lock)?;
    compose_images(
        project,
        &expanded,
        ImageComposition {
            target_triple,
            release,
            kernel_elf,
            existing_lock,
            selected: !selected.is_empty(),
            artifacts: None,
        },
    )
}

pub(crate) struct ImageComposition<'a> {
    pub target_triple: String,
    pub release: bool,
    pub kernel_elf: PathBuf,
    pub existing_lock: ImageLock,
    pub selected: bool,
    pub artifacts: Option<&'a inputs::ResolvedArtifacts>,
}

/// All acquisition/build operations stay in the caller for artifact composition.
pub(crate) fn compose_images(
    project: &Path,
    expanded: &ExpandedManifest,
    options: ImageComposition<'_>,
) -> Result<(), String> {
    let ImageComposition {
        target_triple,
        release,
        kernel_elf,
        existing_lock,
        selected,
        artifacts,
    } = options;
    // One generation epoch per composition; legacy images keep their behaviour.
    let epoch = artifacts
        .map(|_| composition_epoch(std::env::var_os("SOURCE_DATE_EPOCH").as_deref()))
        .transpose()?;
    if let Some(inputs) = artifacts {
        inputs.validate(expanded, project, &kernel_elf)?;
        if expanded
            .manifest
            .images
            .values()
            .any(|cfg| cfg.format.as_deref() == Some("limine-uefi"))
        {
            verify_limine_artifact_plugin()?;
        }
    }
    let images_dir = project.join(".scarlet/images");
    fs::create_dir_all(&images_dir)
        .map_err(|e| format!("failed to create {}: {e}", images_dir.display()))?;
    let profile = if release { "release" } else { "debug" };

    let raw_arch = target_triple.split('-').next().unwrap_or("unknown");
    let arch = match raw_arch {
        v if v.starts_with("riscv64") => "riscv64".to_string(),
        v if v.starts_with("riscv32") => "riscv32".to_string(),
        v if v.starts_with("aarch64") => "aarch64".to_string(),
        v => v.to_string(),
    };
    let tpl_ctx = TemplateContext {
        arch,
        target_triple: target_triple.clone(),
        project: expanded.manifest.project.name.clone(),
    };

    let build_order = topo_sort_images(&expanded.manifest.images)?;

    let mut new_lock = if !selected {
        ImageLock::default()
    } else {
        existing_lock.clone()
    };
    let mut metadata_by_section: BTreeMap<String, CompositionMetadata> = BTreeMap::new();

    for section_name in build_order {
        let section_cfg = expanded
            .manifest
            .images
            .get(&section_name)
            .ok_or_else(|| format!("section '{}' not in manifest", section_name))?;
        let resolved = expanded
            .sections
            .get(&section_name)
            .ok_or_else(|| format!("section '{}' not resolved", section_name))?;

        let output = section_cfg
            .output
            .as_deref()
            .unwrap_or(".scarlet/images/output");
        let output_path = project.join(output);
        let staging_dir = project.join(format!(".scarlet/staging/{}", section_name));
        let format = section_cfg.format.as_deref().unwrap_or("");

        if (section_cfg.console_root || !section_cfg.users.is_empty())
            && !matches!(format, "ext2" | "gpt-ext2")
        {
            return Err(format!(
                "image {section_name}: users require an ext2 filesystem"
            ));
        }

        eprintln!("cargo-scarlet: staging {}...", section_name);

        match format {
            "newc" | "ext2" | "gpt-ext2" => {
                if staging_dir.exists() {
                    cache::remove_tree(&staging_dir)
                        .map_err(|e| format!("failed to clean staging: {e}"))?;
                }
                fs::create_dir_all(&staging_dir)
                    .map_err(|e| format!("failed to create staging: {e}"))?;

                let cache_dir = project.join(".scarlet/cache/files");
                let prev_section_lock = existing_lock.sections.get(&section_name);
                let mut layer_locks: Vec<LayerLock> = Vec::new();
                let mut metadata = CompositionMetadata::default();

                for layer in &resolved.layers {
                    match layer {
                        ResolvedLayer::Copy(file) => {
                            if artifacts.is_some() {
                                let destination = archive_destination(&staging_dir, &file.to)?;
                                ensure_no_symlink_ancestors(&staging_dir, &destination)?;
                                check_not_symlink(&destination)?;
                            }
                            apply_copy_layer(
                                file,
                                &staging_dir,
                                &cache_dir,
                                prev_section_lock,
                                &tpl_ctx,
                                &mut layer_locks,
                                &mut metadata,
                            )?;
                        }
                        ResolvedLayer::Archive(archive) => {
                            if let Some(inputs) = artifacts {
                                let path = inputs.archive_path(archive)?;
                                apply_local_archive_layer(
                                    archive,
                                    path,
                                    &staging_dir,
                                    &mut layer_locks,
                                    &mut metadata,
                                )?;
                            } else {
                                apply_archive_layer(
                                    archive,
                                    &staging_dir,
                                    &cache_dir,
                                    &mut layer_locks,
                                    &mut metadata,
                                )?;
                            }
                        }
                        ResolvedLayer::Package(pkg) => {
                            let prev_pkg =
                                existing_lock.sections.get(&section_name).and_then(|s| {
                                    s.package_locks().find(|p| {
                                        package_lock_matches_input(project, p, pkg).unwrap_or(false)
                                    })
                                });
                            if let Some(lock) = install_package_with_metadata(
                                &staging_dir,
                                pkg,
                                project,
                                &target_triple,
                                profile,
                                prev_pkg.as_ref(),
                                &mut metadata,
                            )? {
                                layer_locks.push(package_lock_to_layer(lock));
                            }
                        }
                        ResolvedLayer::App { source, to } => {
                            let destination = staging_dir.join(to.trim_start_matches('/'));
                            ensure_no_symlink_ancestors(&staging_dir, &destination)?;
                            metadata.invalidate(Path::new(to.trim_start_matches('/')));
                            app::build(
                                source,
                                &destination,
                                &userspace_target_triple(&target_triple),
                                release,
                                project,
                            )?;
                            layer_locks.push(LayerLock::App {
                                source: pathdiff(source, project)?.to_string_lossy().to_string(),
                                to: to.clone(),
                                hash: sha256_dir(&destination)?,
                            });
                        }
                        ResolvedLayer::Image { source, to } => {
                            let from_staging = project.join(format!(".scarlet/staging/{}", source));
                            let dest = staging_dir.join(to.trim_start_matches('/'));
                            if artifacts.is_some() {
                                ensure_no_symlink_ancestors(&staging_dir, &dest)?;
                                check_not_symlink(&dest)?;
                            }
                            if from_staging.is_dir() {
                                copy_composed_tree(
                                    &from_staging,
                                    &dest,
                                    &staging_dir,
                                    metadata_by_section.get(source),
                                    &mut metadata,
                                )?;
                            } else {
                                let image_path =
                                    image_output_path(project, &expanded.manifest.images, source)?;
                                copy_path_or_dir(&image_path, &dest)?;
                                metadata.invalidate(Path::new(to.trim_start_matches('/')));
                            }
                        }
                    }
                }

                let accounts = if !section_cfg.console_root && section_cfg.users.is_empty() {
                    None
                } else {
                    Some(users::Accounts::prepare(
                        &section_cfg.users,
                        section_cfg.console_root,
                        project,
                        &staging_dir,
                    )?)
                };
                // Reproducible composition replaces host-read owners and mtimes;
                // image accounts own their home trees. Reconcile recorded layer
                // metadata so debugfs does not undo what the guest stream wrote.
                let mut image_metadata = metadata.clone();
                if let Some(epoch) = epoch {
                    image_metadata.normalize_inferred_entries(epoch);
                }
                if let Some(users) = &accounts {
                    users.apply_ownership(&mut image_metadata);
                }
                let staging_hash = if let Some(users) = &accounts {
                    let mut hash = Sha256::new();
                    hash.update(b"scarlet-image-users-v2");
                    let mtime = epoch.unwrap_or(0);
                    write_guest_tree(&staging_dir, Some(users), mtime, &mut hash)
                        .map_err(|e| format!("hash guest tree: {e}"))?;
                    format!("sha256:{:x}", hash.finalize())
                } else if artifacts.is_some() {
                    inputs::digest(&staging_dir)?
                } else {
                    sha256_dir(&staging_dir)?
                };
                let metadata_hash = image_metadata.digest();
                let image_hash = hash_with_epoch(
                    image_content_hash(
                        format,
                        &staging_hash,
                        &metadata_hash,
                        section_cfg.min_size_mib,
                        section_cfg.size_mib,
                    ),
                    epoch,
                );
                metadata_by_section.insert(section_name.clone(), metadata.clone());

                let existing_section_lock = existing_lock.sections.get(&section_name);
                if artifacts.is_none()
                    && image_output_is_current(
                        project,
                        &section_name,
                        &output_path,
                        &image_hash,
                        existing_section_lock,
                    )
                {
                    eprintln!(
                        "cargo-scarlet: {} unchanged, skipping image generation",
                        section_name
                    );
                    let mut updated = existing_section_lock.unwrap().clone();
                    updated.layers = layer_locks;
                    updated.packages = Vec::new();
                    updated.files = Vec::new();
                    new_lock.sections.insert(section_name.clone(), updated);
                    continue;
                }

                eprintln!("cargo-scarlet: generating {} image...", section_name);

                let seed = artifacts.map(|_| format!("{section_name}\0{image_hash}"));
                // Publish provisioned images only after all content and ownership
                // have been written, retaining the prior bootable image on failure.
                let temporary = if accounts.is_some() {
                    let parent = output_path.parent().ok_or("image output has no parent")?;
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("create image directory: {e}"))?;
                    Some(tempfile::tempdir_in(parent).map_err(|e| format!("stage image: {e}"))?)
                } else {
                    None
                };
                let pending = temporary
                    .as_ref()
                    .map(|dir| dir.path().join("filesystem.img"));
                let destination = pending.as_deref().unwrap_or(&output_path);
                let ext2_options = Ext2Options {
                    metadata: Some(&image_metadata),
                    accounts: accounts.as_ref(),
                    min_size_mib: section_cfg.min_size_mib,
                    size_mib: section_cfg.size_mib,
                    reproducible: seed
                        .as_deref()
                        .zip(epoch)
                        .map(|(seed, epoch)| Reproducible { seed, epoch }),
                };
                match format {
                    "newc" => {
                        // newc stores 32-bit mtimes; the epoch range check keeps it in bounds.
                        let mtime = u32::try_from(epoch.unwrap_or(0))
                            .map_err(|_| "newc cannot store the generation epoch")?;
                        build_initramfs_newc_from_staging(&staging_dir, &output_path, mtime)?;
                        eprintln!(
                            "cargo-scarlet: wrote {} to {}",
                            section_name,
                            output_path.display()
                        );
                    }
                    "ext2" => {
                        build_ext2_from_staging(
                            &staging_dir,
                            destination,
                            &section_name,
                            ext2_options,
                        )?;
                    }
                    "gpt-ext2" => {
                        build_gpt_ext2_from_staging(
                            &staging_dir,
                            destination,
                            &section_name,
                            ext2_options,
                        )?;
                    }
                    _ => unreachable!(),
                }

                if let Some(pending) = pending {
                    fs::rename(pending, &output_path)
                        .map_err(|e| format!("publish provisioned image: {e}"))?;
                }

                write_image_stamp(project, &section_name, &output_path, &image_hash)?;

                new_lock.sections.insert(
                    section_name.clone(),
                    SectionLock {
                        hash: image_hash,
                        layers: layer_locks,
                        files: Vec::new(),
                        packages: Vec::new(),
                    },
                );
            }
            "gpt" => {
                let gpt_hash = gpt_image_hash(
                    project,
                    &expanded.manifest.images,
                    section_cfg,
                    artifacts.is_none(),
                )?;
                let seed = artifacts.map(|_| format!("{section_name}\0{gpt_hash}"));

                let existing_section_lock = existing_lock.sections.get(&section_name);
                if artifacts.is_none()
                    && image_output_is_current(
                        project,
                        &section_name,
                        &output_path,
                        &gpt_hash,
                        existing_section_lock,
                    )
                {
                    eprintln!("cargo-scarlet: {} unchanged, skipping", section_name);
                    new_lock
                        .sections
                        .insert(section_name.clone(), existing_section_lock.unwrap().clone());
                    continue;
                }

                eprintln!("cargo-scarlet: building {}...", section_name);
                build_gpt_image_from_partitions(
                    project,
                    &expanded.manifest.images,
                    &section_cfg.partitions,
                    &output_path,
                    &section_name,
                    seed.as_deref(),
                )?;

                write_image_stamp(project, &section_name, &output_path, &gpt_hash)?;

                new_lock.sections.insert(
                    section_name.clone(),
                    SectionLock {
                        hash: gpt_hash,
                        layers: Vec::new(),
                        files: Vec::new(),
                        packages: Vec::new(),
                    },
                );
            }
            "limine-uefi" => {
                let arch_name = match target_triple.split('-').next() {
                    Some("aarch64") => "aarch64",
                    Some(v) if v.starts_with("riscv64") => "riscv64",
                    _ => &target_triple,
                };

                let initramfs_path =
                    initramfs_path_from_layers(project, &expanded.manifest.images, resolved)
                        .unwrap_or_else(|| project.join(".scarlet/images/initramfs.cpio"));

                let dtb_path = section_cfg
                    .dtb
                    .as_deref()
                    .map(|dtb| resolve_path(project, dtb));
                let packages =
                    plugin_packages_from_layers(project, &expanded.manifest.images, resolved)?;
                let mut limine_hash = limine_image_hash(
                    &section_cfg.cmdline,
                    &kernel_elf,
                    &initramfs_path,
                    dtb_path.as_deref(),
                    &packages,
                    artifacts.is_none(),
                )?;

                if let Some(efi) = artifacts.and_then(|v| v.limine_efi.as_deref()) {
                    limine_hash = format!(
                        "sha256:{:x}",
                        Sha256::digest(format!("{limine_hash}\n{}", sha256_file(efi)?))
                    );
                }
                limine_hash = hash_with_epoch(limine_hash, epoch);
                let existing_section_lock = existing_lock.sections.get(&section_name);
                if artifacts.is_none()
                    && image_output_is_current(
                        project,
                        &section_name,
                        &output_path,
                        &limine_hash,
                        existing_section_lock,
                    )
                {
                    eprintln!("cargo-scarlet: {} unchanged, skipping", section_name);
                    new_lock
                        .sections
                        .insert(section_name.clone(), existing_section_lock.unwrap().clone());
                    continue;
                }

                eprintln!("cargo-scarlet: building {}...", section_name);

                if let Some(parent) = output_path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
                }

                let volume_id = artifacts.map(|_| {
                    let digest =
                        Sha256::digest(format!("{section_name}\0{arch_name}\0{limine_hash}"));
                    u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]])
                });
                let request = PluginRequest {
                    project_dir: project.display().to_string(),
                    section_name: &section_name,
                    format,
                    arch: arch_name.to_string(),
                    kernel_elf: kernel_elf.display().to_string(),
                    initramfs: Some(initramfs_path.display().to_string()),
                    output: output_path.display().to_string(),
                    section: PluginRequestSection {
                        limine_efi: artifacts
                            .and_then(|v| v.limine_efi.as_ref())
                            .map(|p| p.display().to_string()),
                        no_fetch: artifacts.is_some(),
                        volume_id,
                        source_date_epoch: epoch,
                        cmdline: Some(section_cfg.cmdline.clone()),
                        dtb: dtb_path.as_ref().map(|path| path.display().to_string()),
                        packages,
                    },
                };
                run_plugin("limine", &request)?;

                eprintln!(
                    "cargo-scarlet: wrote {} to {}",
                    section_name,
                    output_path.display()
                );

                write_image_stamp(project, &section_name, &output_path, &limine_hash)?;

                new_lock.sections.insert(
                    section_name.clone(),
                    SectionLock {
                        hash: limine_hash,
                        layers: Vec::new(),
                        files: Vec::new(),
                        packages: Vec::new(),
                    },
                );
            }
            _ => {
                return Err(format!(
                    "unsupported format '{}' for section '{}'",
                    format, section_name
                ));
            }
        }
    }

    eprintln!(
        "cargo-scarlet: saving lock with {} sections",
        new_lock.sections.len()
    );
    if artifacts.is_some_and(|v| v.frozen) {
        return Ok(());
    }
    save_lock(project, &new_lock)?;
    if artifacts.is_some() {
        return Ok(());
    }
    run_post_image_hook(
        project,
        expanded.manifest.hooks.post_image.as_ref(),
        &target_triple,
        profile,
    )?;

    Ok(())
}

/// Older plugins ignore unknown JSON fields; negotiate before sending no-fetch work.
fn verify_limine_artifact_plugin() -> Result<(), String> {
    let output = Command::new("cargo-scarlet-plugin-limine")
        .arg("--capabilities")
        .output()
        .map_err(|e| format!("cannot query Limine plugin capabilities: {e}"))?;
    let capabilities: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_default();
    if !output.status.success()
        || capabilities["artifact_protocol"] != 1
        || capabilities["resolved_efi"] != true
        || capabilities["no_fetch"] != true
        || capabilities["reproducible_fat"] != true
        || capabilities["source_date_epoch"] != true
    {
        return Err("Limine artifact composition requires a matching plugin with resolved-EFI/no-fetch, reproducible FAT and SOURCE_DATE_EPOCH support".into());
    }
    Ok(())
}
