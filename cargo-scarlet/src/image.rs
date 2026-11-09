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
                return Err(format!("kernel ELF not found: {}", path.display()));
            }
            path
        }
    };

    let images_dir = project.join(".scarlet/images");
    fs::create_dir_all(&images_dir)
        .map_err(|e| format!("failed to create {}: {e}", images_dir.display()))?;

    let bsp = manifest_bsp_config(&expanded.manifest, project)?;
    let build_target = target.as_deref().unwrap_or(&bsp.build_target);
    let target_triple = target_triple_from_build_target(build_target)?;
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

    resolve_git_sources(&mut expanded, project, &existing_lock)?;
    let mut new_lock = if selected.is_empty() {
        ImageLock::default()
    } else {
        existing_lock.clone()
    };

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

                for layer in &resolved.layers {
                    match layer {
                        ResolvedLayer::Copy(file) => {
                            apply_copy_layer(
                                file,
                                &staging_dir,
                                &cache_dir,
                                prev_section_lock,
                                &tpl_ctx,
                                &mut layer_locks,
                            )?;
                        }
                        ResolvedLayer::Archive(archive) => {
                            apply_archive_layer(
                                archive,
                                &staging_dir,
                                &cache_dir,
                                &mut layer_locks,
                            )?;
                        }
                        ResolvedLayer::Package(pkg) => {
                            let prev_pkg =
                                existing_lock.sections.get(&section_name).and_then(|s| {
                                    s.package_locks().find(|p| {
                                        package_lock_matches_input(project, p, pkg).unwrap_or(false)
                                    })
                                });
                            if let Some(lock) = install_package(
                                &staging_dir,
                                pkg,
                                project,
                                &target_triple,
                                profile,
                                prev_pkg.as_ref(),
                            )? {
                                layer_locks.push(package_lock_to_layer(lock));
                            }
                        }
                        ResolvedLayer::App { source, to } => {
                            let destination = staging_dir.join(to.trim_start_matches('/'));
                            ensure_no_symlink_ancestors(&staging_dir, &destination)?;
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
                            if from_staging.is_dir() {
                                copy_dir_recursive(&from_staging, &dest)?;
                            } else {
                                let image_path =
                                    image_output_path(project, &expanded.manifest.images, source)?;
                                copy_path_or_dir(&image_path, &dest)?;
                            }
                        }
                    }
                }

                let staging_hash = sha256_dir(&staging_dir)?;
                let image_hash = image_content_hash(
                    format,
                    &staging_hash,
                    section_cfg.min_size_mib,
                    section_cfg.size_mib,
                );

                let existing_section_lock = existing_lock.sections.get(&section_name);
                if image_output_is_current(
                    project,
                    &section_name,
                    &output_path,
                    &image_hash,
                    existing_section_lock,
                ) {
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

                match format {
                    "newc" => {
                        build_initramfs_newc_from_staging(&staging_dir, &output_path)?;
                        eprintln!(
                            "cargo-scarlet: wrote {} to {}",
                            section_name,
                            output_path.display()
                        );
                    }
                    "ext2" => {
                        build_ext2_from_staging(
                            &staging_dir,
                            &output_path,
                            &section_name,
                            section_cfg.min_size_mib,
                            section_cfg.size_mib,
                        )?;
                    }
                    "gpt-ext2" => {
                        build_gpt_ext2_from_staging(
                            &staging_dir,
                            &output_path,
                            &section_name,
                            section_cfg.min_size_mib,
                            section_cfg.size_mib,
                        )?;
                    }
                    _ => unreachable!(),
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
                let gpt_hash = gpt_image_hash(project, &expanded.manifest.images, section_cfg)?;

                let existing_section_lock = existing_lock.sections.get(&section_name);
                if image_output_is_current(
                    project,
                    &section_name,
                    &output_path,
                    &gpt_hash,
                    existing_section_lock,
                ) {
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
                let limine_hash = limine_image_hash(
                    &section_cfg.cmdline,
                    &kernel_elf,
                    &initramfs_path,
                    dtb_path.as_deref(),
                    &packages,
                )?;

                let existing_section_lock = existing_lock.sections.get(&section_name);
                if image_output_is_current(
                    project,
                    &section_name,
                    &output_path,
                    &limine_hash,
                    existing_section_lock,
                ) {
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

                let request = PluginRequest {
                    project_dir: project.display().to_string(),
                    section_name: &section_name,
                    format,
                    arch: arch_name.to_string(),
                    kernel_elf: kernel_elf.display().to_string(),
                    initramfs: Some(initramfs_path.display().to_string()),
                    output: output_path.display().to_string(),
                    section: PluginRequestSection {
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
    save_lock(project, &new_lock)?;
    run_post_image_hook(
        project,
        expanded.manifest.hooks.post_image.as_ref(),
        &target_triple,
        profile,
    )?;

    Ok(())
}
