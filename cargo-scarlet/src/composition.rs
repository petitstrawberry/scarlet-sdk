//! Filesystem/image generation and legacy layer application.

use super::*;

pub(crate) fn topo_sort_images(
    images: &BTreeMap<String, ManifestImageSection>,
) -> Result<Vec<String>, String> {
    let mut in_degree: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for name in images.keys() {
        in_degree.insert(name.clone(), 0);
        dependents.insert(name.clone(), Vec::new());
    }

    for (name, section) in images {
        for dep in &section.deps {
            if !images.contains_key(dep) {
                return Err(format!(
                    "image '{}' depends on unknown image '{}'",
                    name, dep
                ));
            }
            *in_degree.entry(name.clone()).or_insert(0) += 1;
            dependents
                .entry(dep.clone())
                .or_default()
                .push(name.clone());
        }
    }

    let mut queue: Vec<String> = in_degree
        .iter()
        .filter(|(_, deg)| **deg == 0)
        .map(|(name, _)| name.clone())
        .collect();

    let mut result = Vec::new();
    while let Some(name) = queue.pop() {
        result.push(name.clone());
        for dep in dependents.get(&name).unwrap_or(&Vec::new()) {
            let degree = in_degree.get_mut(dep).unwrap();
            *degree -= 1;
            if *degree == 0 {
                queue.push(dep.clone());
            }
        }
    }

    if result.len() != images.len() {
        return Err("circular dependency detected in images".to_string());
    }

    Ok(result)
}

pub(crate) fn image_content_hash(
    format: &str,
    staging_hash: &str,
    metadata_hash: &str,
    min_size_mib: Option<u64>,
    size_mib: Option<u64>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("format={format}\n").as_bytes());
    hasher.update(format!("staging={staging_hash}\n").as_bytes());
    hasher.update(format!("metadata={metadata_hash}\n").as_bytes());
    // Size constraints participate only when explicitly selected. Composed
    // metadata is always hashed because it changes the sealed filesystem.
    if let Some(size) = min_size_mib {
        hasher.update(format!("min-size-mib={size}\n").as_bytes());
    }
    if let Some(size) = size_mib {
        hasher.update(format!("size-mib={size}\n").as_bytes());
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

pub(crate) fn limine_image_hash(
    cmdline: &str,
    kernel_elf: &Path,
    initramfs_path: &Path,
    dtb_path: Option<&Path>,
    packages: &[PluginRequestPackage],
    include_paths: bool,
) -> Result<String, String> {
    let mut hasher = Sha256::new();
    hasher.update(b"format=limine-uefi\n");
    hasher.update(format!("cmdline={cmdline}\n").as_bytes());
    let mut hash_payload = |role: &str, path: &Path| -> Result<(), String> {
        hasher.update(role);
        hasher.update(b":");
        if include_paths {
            hasher.update(format!("{}:", path.display()));
        }
        hasher.update(sha256_file(path)?);
        hasher.update(b"\n");
        Ok(())
    };
    if kernel_elf.exists() {
        hash_payload("kernel", kernel_elf)?;
    }
    if initramfs_path.exists() {
        hash_payload("initramfs", initramfs_path)?;
    }
    if let Some(dtb_path) = dtb_path {
        hash_payload("dtb", dtb_path)?;
    }
    for package in packages {
        let source = Path::new(&package.source);
        if !source.is_file() {
            return Err(format!(
                "Limine boot package source must be a file: {}",
                source.display()
            ));
        }
        hash_payload(&format!("package:{}", package.to), source)?;
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

pub(crate) fn image_output_is_current(
    project: &Path,
    section_name: &str,
    output_path: &Path,
    expected_hash: &str,
    existing_lock: Option<&SectionLock>,
) -> bool {
    output_path.exists()
        && existing_lock.is_some_and(|existing| existing.hash == expected_hash)
        && image_stamp_matches(project, section_name, output_path, expected_hash)
}

pub(crate) fn image_stamp_matches(
    project: &Path,
    section_name: &str,
    output_path: &Path,
    expected_hash: &str,
) -> bool {
    let Ok(text) = fs::read_to_string(image_stamp_path(project, section_name)) else {
        return false;
    };

    let expected_output = output_path.display().to_string();
    let mut hash_matches = false;
    let mut output_matches = false;
    for line in text.lines() {
        if let Some(hash) = line.strip_prefix("hash = ") {
            hash_matches = hash == expected_hash;
        } else if let Some(output) = line.strip_prefix("output = ") {
            output_matches = output == expected_output;
        }
    }
    hash_matches && output_matches
}

pub(crate) fn write_image_stamp(
    project: &Path,
    section_name: &str,
    output_path: &Path,
    hash: &str,
) -> Result<(), String> {
    let stamp_path = image_stamp_path(project, section_name);
    if let Some(parent) = stamp_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let text = format!("hash = {hash}\noutput = {}\n", output_path.display());
    fs::write(&stamp_path, text)
        .map_err(|e| format!("failed to write {}: {e}", stamp_path.display()))
}

pub(crate) fn image_stamp_path(project: &Path, section_name: &str) -> PathBuf {
    let safe_name: String = section_name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    project
        .join(".scarlet/image-stamps")
        .join(format!("{safe_name}.stamp"))
}

pub(crate) fn gpt_image_hash(
    project: &Path,
    images: &BTreeMap<String, ManifestImageSection>,
    section: &ManifestImageSection,
    include_paths: bool,
) -> Result<String, String> {
    let mut hasher = Sha256::new();
    hasher.update(b"format=gpt\n");
    for partition in &section.partitions {
        let source_path = image_output_path(project, images, &partition.source)?;
        hasher.update(format!("source={}\n", partition.source).as_bytes());
        if include_paths {
            hasher.update(format!("path={}\n", source_path.display()).as_bytes());
        }
        hasher.update(format!("hash={}\n", sha256_file(&source_path)?).as_bytes());
        hasher.update(format!("name={}\n", partition.name).as_bytes());
        hasher.update(format!("type={}\n", partition.type_name).as_bytes());
        hasher.update(format!("flags={}\n", partition.flags).as_bytes());
        hasher.update(format!("alignment_lba={:?}\n", partition.alignment_lba).as_bytes());
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

pub(crate) fn build_gpt_image_from_partitions(
    project: &Path,
    images: &BTreeMap<String, ManifestImageSection>,
    partitions: &[ManifestGptPartition],
    output_path: &Path,
    section_name: &str,
    seed: Option<&str>,
) -> Result<(), String> {
    if partitions.is_empty() {
        return Err(format!(
            "GPT image section '{section_name}' has no partitions"
        ));
    }

    let output_parent = output_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(output_parent)
        .map_err(|e| format!("failed to create {}: {e}", output_parent.display()))?;

    let mut planned = Vec::new();
    let mut next_lba = GPT_FIRST_PARTITION_LBA;
    for (index, partition) in partitions.iter().enumerate() {
        let source_path = image_output_path(project, images, &partition.source)?;
        let size = file_size(&source_path)?;
        if size == 0 {
            return Err(format!(
                "GPT partition '{}' source {} is empty",
                partition.name,
                source_path.display()
            ));
        }

        let alignment_lba = partition.alignment_lba.unwrap_or(GPT_FIRST_PARTITION_LBA);
        if alignment_lba == 0 {
            return Err(format!(
                "GPT partition '{}' alignment_lba must be greater than zero",
                partition.name
            ));
        }
        let length_lba = size.div_ceil(GPT_SECTOR_SIZE);
        let first_lba = align_up(next_lba, alignment_lba)?;
        let last_lba = first_lba
            .checked_add(length_lba)
            .and_then(|value| value.checked_sub(1))
            .ok_or("GPT partition LBA range overflow")?;
        planned.push(PlannedGptPartition {
            id: u32::try_from(index + 1).map_err(|_| "too many GPT partitions")?,
            source_path,
            name: partition.name.clone(),
            part_type: gpt_partition_type(&partition.type_name)?,
            flags: partition.flags,
            first_lba,
            length_lba,
            size,
        });
        next_lba = last_lba
            .checked_add(1)
            .ok_or("GPT disk LBA count overflow")?;
    }

    let disk_lbas = next_lba
        .checked_add(GPT_TRAILING_PADDING_LBAS)
        .ok_or("GPT disk LBA count overflow")?;
    let disk_size = disk_lbas
        .checked_mul(GPT_SECTOR_SIZE)
        .ok_or("GPT disk size overflow")?;

    let _ = fs::remove_file(output_path);
    let disk_file = fs::File::create(output_path)
        .map_err(|e| format!("failed to create {}: {e}", output_path.display()))?;
    disk_file
        .set_len(disk_size)
        .map_err(|e| format!("failed to size {}: {e}", output_path.display()))?;
    drop(disk_file);

    let mut disk_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(output_path)
        .map_err(|e| format!("failed to open {}: {e}", output_path.display()))?;
    let pmbr_size = u32::try_from(disk_lbas.saturating_sub(1)).unwrap_or(u32::MAX);
    let pmbr = gpt::mbr::ProtectiveMBR::with_lb_size(pmbr_size);
    pmbr.overwrite_lba0(&mut disk_file)
        .map_err(|e| format!("failed to write protective MBR: {e}"))?;

    let mut gpt_disk = gpt::GptConfig::new()
        .writable(true)
        .logical_block_size(gpt::disk::LogicalBlockSize::Lb512)
        .create_from_device(disk_file, seed.map(|seed| image_uuid(seed, "gpt-disk")))
        .map_err(|e| format!("failed to create GPT: {e}"))?;
    for partition in &planned {
        gpt_disk
            .add_partition_at(
                &partition.name,
                partition.id,
                partition.first_lba,
                partition.length_lba,
                partition.part_type.clone(),
                partition.flags,
            )
            .map_err(|e| format!("failed to add GPT partition '{}': {e}", partition.name))?;
    }
    set_partition_guids(&mut gpt_disk, seed)?;
    let mut disk_file = gpt_disk
        .write()
        .map_err(|e| format!("failed to write GPT: {e}"))?;

    for partition in &planned {
        disk_file
            .seek(SeekFrom::Start(partition.first_lba * GPT_SECTOR_SIZE))
            .map_err(|e| format!("failed to seek {}: {e}", output_path.display()))?;
        let mut source = fs::File::open(&partition.source_path)
            .map_err(|e| format!("failed to open {}: {e}", partition.source_path.display()))?;
        std::io::copy(&mut source, &mut disk_file).map_err(|e| {
            format!(
                "failed to copy {} into GPT image: {e}",
                partition.source_path.display()
            )
        })?;
        eprintln!(
            "cargo-scarlet: {} p{} {} first_lba={} size={}KB",
            section_name,
            partition.id,
            partition.name,
            partition.first_lba,
            partition.size.div_ceil(1024)
        );
    }
    disk_file
        .sync_all()
        .map_err(|e| format!("failed to sync {}: {e}", output_path.display()))?;

    eprintln!(
        "cargo-scarlet: wrote {} to {} (GPT, {} partitions, {}KB)",
        section_name,
        output_path.display(),
        planned.len(),
        disk_size.div_ceil(1024)
    );
    Ok(())
}

fn set_partition_guids(
    disk: &mut gpt::GptDisk<fs::File>,
    seed: Option<&str>,
) -> Result<(), String> {
    if let Some(seed) = seed {
        let mut partitions = disk.take_partitions();
        for (id, partition) in &mut partitions {
            partition.part_guid = image_uuid(seed, &format!("gpt-partition-{id}"));
        }
        disk.update_partitions(partitions)
            .map_err(|e| format!("failed to set GPT partition GUIDs: {e}"))?;
    }
    Ok(())
}

fn image_uuid(seed: &str, purpose: &str) -> uuid::Uuid {
    let digest = Sha256::digest(format!("{purpose}\0{seed}"));
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

struct PlannedGptPartition {
    id: u32,
    source_path: PathBuf,
    name: String,
    part_type: gpt::partition_types::Type,
    flags: u64,
    first_lba: u64,
    length_lba: u64,
    size: u64,
}

pub(crate) fn align_up(value: u64, alignment: u64) -> Result<u64, String> {
    if alignment == 0 {
        return Err("alignment must be greater than zero".to_string());
    }
    let remainder = value % alignment;
    if remainder == 0 {
        Ok(value)
    } else {
        value
            .checked_add(alignment - remainder)
            .ok_or("alignment overflow".to_string())
    }
}

pub(crate) fn gpt_partition_type(type_name: &str) -> Result<gpt::partition_types::Type, String> {
    let normalized = type_name.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "efi" | "efi-system" | "esp" => Ok(gpt::partition_types::EFI),
        "linux" | "linux-filesystem" | "linux-fs" => Ok(gpt::partition_types::LINUX_FS),
        "basic" | "basic-data" => Ok(gpt::partition_types::BASIC),
        other => Err(format!("unsupported GPT partition type '{other}'")),
    }
}

/// Inputs that make artifact composition byte-reproducible.
#[derive(Clone, Copy)]
pub(crate) struct Reproducible<'a> {
    /// Derives filesystem UUIDs, hash seeds and partition GUIDs.
    pub(crate) seed: &'a str,
    /// Timestamp of every file and filesystem record not declared by a layer.
    pub(crate) epoch: u64,
}

/// How one ext2 filesystem is sized, populated and sealed.
#[derive(Clone, Copy, Default)]
pub(crate) struct Ext2Options<'a> {
    /// Recorded layer ownership, modes, mtimes and xattrs applied after mke2fs.
    pub(crate) metadata: Option<&'a CompositionMetadata>,
    pub(crate) accounts: Option<&'a users::Accounts>,
    pub(crate) min_size_mib: Option<u64>,
    pub(crate) size_mib: Option<u64>,
    /// Reproducible composition; `None` keeps the legacy host-tree copy.
    pub(crate) reproducible: Option<Reproducible<'a>>,
}

pub(crate) fn build_gpt_ext2_from_staging(
    staging_dir: &Path,
    output_path: &Path,
    section_name: &str,
    options: Ext2Options<'_>,
) -> Result<(), String> {
    let output_parent = output_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(output_parent)
        .map_err(|e| format!("failed to create {}: {e}", output_parent.display()))?;

    let output_name = output_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("image");
    let work_dir = output_parent.join(format!(
        ".{output_name}.gpt-ext2-work.{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir)
        .map_err(|e| format!("failed to create {}: {e}", work_dir.display()))?;

    let result = (|| {
        let partition_image = work_dir.join("rootfs.ext2");
        build_ext2_from_staging(staging_dir, &partition_image, section_name, options)?;

        let partition_size = file_size(&partition_image)?;
        let partition_lbas = partition_size.div_ceil(GPT_SECTOR_SIZE);
        if partition_lbas == 0 {
            return Err("generated ext2 partition image is empty".to_string());
        }

        let first_lba = GPT_FIRST_PARTITION_LBA;
        let last_lba = first_lba
            .checked_add(partition_lbas)
            .and_then(|value| value.checked_sub(1))
            .ok_or("GPT partition LBA range overflow")?;
        let disk_lbas = last_lba
            .checked_add(1)
            .and_then(|value| value.checked_add(GPT_TRAILING_PADDING_LBAS))
            .ok_or("GPT disk LBA count overflow")?;
        let disk_size = disk_lbas
            .checked_mul(GPT_SECTOR_SIZE)
            .ok_or("GPT disk size overflow")?;

        let _ = fs::remove_file(output_path);
        let disk_file = fs::File::create(output_path)
            .map_err(|e| format!("failed to create {}: {e}", output_path.display()))?;
        disk_file
            .set_len(disk_size)
            .map_err(|e| format!("failed to size {}: {e}", output_path.display()))?;
        drop(disk_file);

        let mut disk_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(output_path)
            .map_err(|e| format!("failed to open {}: {e}", output_path.display()))?;
        let pmbr_size = u32::try_from(disk_lbas.saturating_sub(1)).unwrap_or(u32::MAX);
        let pmbr = gpt::mbr::ProtectiveMBR::with_lb_size(pmbr_size);
        pmbr.overwrite_lba0(&mut disk_file)
            .map_err(|e| format!("failed to write protective MBR: {e}"))?;

        let mut gpt_disk = gpt::GptConfig::new()
            .writable(true)
            .logical_block_size(gpt::disk::LogicalBlockSize::Lb512)
            .create_from_device(
                disk_file,
                options
                    .reproducible
                    .map(|reproducible| image_uuid(reproducible.seed, "gpt-disk")),
            )
            .map_err(|e| format!("failed to create GPT: {e}"))?;
        gpt_disk
            .add_partition_at(
                "SCARLET_ROOT",
                1,
                first_lba,
                partition_lbas,
                gpt::partition_types::LINUX_FS,
                0,
            )
            .map_err(|e| format!("failed to add GPT partition: {e}"))?;
        set_partition_guids(&mut gpt_disk, options.reproducible.map(|r| r.seed))?;
        let mut disk_file = gpt_disk
            .write()
            .map_err(|e| format!("failed to write GPT: {e}"))?;

        disk_file
            .seek(SeekFrom::Start(first_lba * GPT_SECTOR_SIZE))
            .map_err(|e| format!("failed to seek {}: {e}", output_path.display()))?;
        let mut partition_file = fs::File::open(&partition_image)
            .map_err(|e| format!("failed to open {}: {e}", partition_image.display()))?;
        std::io::copy(&mut partition_file, &mut disk_file)
            .map_err(|e| format!("failed to copy ext2 partition into GPT image: {e}"))?;
        disk_file
            .sync_all()
            .map_err(|e| format!("failed to sync {}: {e}", output_path.display()))?;

        eprintln!(
            "cargo-scarlet: wrote {} to {} (GPT, p1={}KB, offset={}KB)",
            section_name,
            output_path.display(),
            partition_size.div_ceil(1024),
            (first_lba * GPT_SECTOR_SIZE) / 1024
        );
        Ok(())
    })();

    let _ = fs::remove_dir_all(&work_dir);
    result
}

pub(crate) const GPT_SECTOR_SIZE: u64 = 512;
pub(crate) const GPT_FIRST_PARTITION_LBA: u64 = 2048;
pub(crate) const GPT_TRAILING_PADDING_LBAS: u64 = 2048;

pub(crate) fn ext2_size_kib(
    source_kib: u64,
    min_size_mib: Option<u64>,
    size_mib: Option<u64>,
) -> Result<u64, String> {
    if min_size_mib.is_some() && size_mib.is_some() {
        return Err("size-mib and min-size-mib cannot be combined".to_string());
    }
    if let Some(size) = size_mib {
        if size == 0 {
            return Err("size-mib must be greater than zero".to_string());
        }
        let size_kib = size.checked_mul(1024).ok_or("ext2 size overflow")?;
        if size_kib > i64::MAX as u64 / 1024 {
            return Err("ext2 size exceeds the host file size limit".to_string());
        }
        // mke2fs reports insufficient capacity when populating the filesystem.
        // Do not inflate a fixed size using the conservative staging estimate.
        return Ok(size_kib);
    }
    if min_size_mib == Some(0) {
        return Err("min-size-mib must be greater than zero".to_string());
    }
    let minimum_kib = min_size_mib
        .unwrap_or(0)
        .checked_mul(1024)
        .ok_or("ext2 size overflow")?;
    let estimated_kib = source_kib
        .checked_add(source_kib / 3)
        .and_then(|size| size.checked_add(65536))
        .ok_or("ext2 size overflow")?;
    let size_kib = align_up(estimated_kib.max(minimum_kib), 16384)?;
    // Host file offsets are signed, even though the manifest size is unsigned.
    if size_kib > i64::MAX as u64 / 1024 {
        return Err("ext2 size exceeds the host file size limit".to_string());
    }
    Ok(size_kib)
}

pub(crate) fn build_ext2_from_staging(
    staging_dir: &Path,
    output_path: &Path,
    section_name: &str,
    options: Ext2Options<'_>,
) -> Result<(), String> {
    let Ext2Options {
        metadata,
        accounts,
        min_size_mib,
        size_mib,
        reproducible,
    } = options;
    let empty = CompositionMetadata::default();
    let metadata = metadata.unwrap_or(&empty);
    let source_kb = if reproducible.is_some() {
        staging_size_kib(staging_dir)?
    } else {
        let source_kb_output = Command::new("du")
            .args(["-sk", staging_dir.to_str().unwrap_or("")])
            .output()
            .map_err(|e| format!("failed to run du: {e}"))?;
        let source_kb_str = String::from_utf8_lossy(&source_kb_output.stdout);
        source_kb_str
            .split_whitespace()
            .next()
            .unwrap_or("0")
            .parse()
            .unwrap_or(0)
    };
    let source_kb = source_kb
        .checked_add(metadata.ext2_overhead_kib())
        .ok_or("ext2 metadata size overflow")?;
    let size_kb = ext2_size_kib(source_kb, min_size_mib, size_mib)?;

    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }

    let _ = fs::remove_file(output_path);
    let truncate_status = Command::new("truncate")
        .args([
            "-s",
            &format!("{size_kb}K"),
            output_path.to_str().unwrap_or(""),
        ])
        .status()
        .map_err(|e| format!("failed to run truncate: {e}"))?;
    if !truncate_status.success() {
        return Err("truncate failed".to_string());
    }

    let mut mke2fs = Command::new("mke2fs");
    mke2fs.args([
        "-q",
        "-F",
        "-t",
        "ext2",
        "-b",
        "4096",
        "-i",
        "2048",
        "-m",
        "1",
        "-L",
        "SCARLET_ROOT",
    ]);
    // Reproducible composition and image accounts stream a guest tree that
    // does not carry host owners; legacy images copy the staging directory.
    let streamed_mtime = if let Some(Reproducible { seed, epoch }) = reproducible {
        let uuid = image_uuid(seed, "ext2-filesystem");
        let hash_seed = image_uuid(seed, "ext2-directory");
        mke2fs
            .args(["-U", &uuid.to_string()])
            .args([
                "-E",
                &format!("no_copy_xattrs,root_owner=0:0,hash_seed={hash_seed}"),
            ])
            .env("E2FSPROGS_FAKE_TIME", epoch.to_string())
            .env("SOURCE_DATE_EPOCH", epoch.to_string())
            .env("LC_ALL", "C");
        Some(epoch)
    } else if accounts.is_some() {
        mke2fs.args(["-E", "no_copy_xattrs"]);
        Some(0)
    } else {
        mke2fs.args(["-E", "no_copy_xattrs", "-d"]).arg(staging_dir);
        None
    };
    if streamed_mtime.is_some() {
        mke2fs.args(["-d", "-"]).stdin(Stdio::piped());
    }
    let mut child = mke2fs
        .arg(output_path)
        .spawn()
        .map_err(|e| format!("failed to run mke2fs: {e}"))?;
    let tar_result = match (child.stdin.take(), streamed_mtime) {
        (Some(stdin), Some(mtime)) => Some(
            write_guest_tree(staging_dir, accounts, mtime, std::io::BufWriter::new(stdin))
                .map_err(|e| format!("failed to stream ext2 guest tree: {e}")),
        ),
        _ => None,
    };
    let status = child
        .wait()
        .map_err(|e| format!("failed to wait for mke2fs: {e}"))?;
    if !status.success() {
        return Err(if streamed_mtime.is_some() {
            "mke2fs failed; this image requires mke2fs with tar input support".into()
        } else {
            "mke2fs failed".into()
        });
    }
    tar_result.transpose()?;
    apply_ext2_metadata(output_path, metadata, reproducible.map(|r| r.epoch))?;

    eprintln!(
        "cargo-scarlet: wrote {} to {} ({}KB, source={}KB)",
        section_name,
        output_path.display(),
        size_kb,
        source_kb
    );
    Ok(())
}

/// Default generation epoch, 1980-01-01 UTC: the earliest FAT timestamp.
pub(crate) const DEFAULT_IMAGE_EPOCH: u64 = 315_532_800;
/// Latest second FAT can store, 2107-12-31 23:59:59 UTC.
const LATEST_IMAGE_EPOCH: u64 = 4_354_819_199;

/// Artifact composition honours the reproducible-builds `SOURCE_DATE_EPOCH`
/// convention, falling back to 1980-01-01 UTC. Every format stores the value,
/// so it must fit FAT's 1980-2107 range.
pub(crate) fn composition_epoch(value: Option<&std::ffi::OsStr>) -> Result<u64, String> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(DEFAULT_IMAGE_EPOCH);
    };
    let text = value.to_str().unwrap_or_default();
    let epoch = text
        .parse::<u64>()
        .ok()
        .filter(|_| text.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or_else(|| format!("SOURCE_DATE_EPOCH must be decimal seconds, got {value:?}"))?;
    if !(DEFAULT_IMAGE_EPOCH..=LATEST_IMAGE_EPOCH).contains(&epoch) {
        return Err(format!(
            "SOURCE_DATE_EPOCH {epoch} is outside 1980-01-01..2107-12-31 UTC, which FAT images require"
        ));
    }
    Ok(epoch)
}

/// Bind an image hash to the generation epoch of artifact composition.
pub(crate) fn hash_with_epoch(hash: String, epoch: Option<u64>) -> String {
    match epoch {
        Some(epoch) => format!(
            "sha256:{:x}",
            Sha256::digest(format!("{hash}\nepoch={epoch}\n"))
        ),
        None => hash,
    }
}

fn staging_size_kib(dir: &Path) -> Result<u64, String> {
    let mut size = 4u64;
    for entry in sorted_dir_entries(dir)? {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
        let entry_size = if metadata.is_dir() {
            staging_size_kib(&path)?
        } else {
            metadata.len().div_ceil(4096).max(1) * 4
        };
        size = size
            .checked_add(entry_size)
            .ok_or("staging size overflow")?;
    }
    Ok(size)
}

/// Stream a staging tree as the guest filesystem: sorted entries, a fixed
/// mtime, guest owners (root, or the image account that owns a home) and
/// preserved hardlinks, followed by the account database when provisioned.
/// The same bytes feed mke2fs and the image content hash.
pub(crate) fn write_guest_tree<W: Write>(
    staging_dir: &Path,
    accounts: Option<&users::Accounts>,
    mtime: u64,
    out: W,
) -> std::io::Result<()> {
    let mut archive = tar::Builder::new(out);
    let mut links = BTreeMap::new();
    append_guest_tree(
        &mut archive,
        staging_dir,
        Path::new(""),
        accounts,
        mtime,
        &mut links,
    )?;
    if let Some(accounts) = accounts {
        let records = accounts.records();
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o600);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(mtime);
        header.set_size(records.len() as u64);
        archive.append_data(&mut header, "etc/scarlet-users", records)?;
    }
    archive.into_inner()?.flush()
}

fn append_guest_tree<W: Write>(
    archive: &mut tar::Builder<W>,
    root: &Path,
    dir: &Path,
    accounts: Option<&users::Accounts>,
    mtime: u64,
    links: &mut BTreeMap<(u64, u64, u32, u32), PathBuf>,
) -> std::io::Result<()> {
    let entries = sorted_dir_entries(&root.join(dir)).map_err(std::io::Error::other)?;
    for entry in entries {
        let name = dir.join(entry.file_name());
        let metadata = fs::symlink_metadata(entry.path())?;
        let (uid, gid) = accounts.map_or((0, 0), |accounts| accounts.owner(&name));
        let mut header = tar::Header::new_gnu();
        header.set_mode(unix_mode(&metadata));
        header.set_uid(uid.into());
        header.set_gid(gid.into());
        header.set_mtime(mtime);
        header.set_size(0);
        if metadata.is_dir() {
            if let Some(mode) = accounts.and_then(|accounts| accounts.directory_mode(&name)) {
                header.set_mode(mode);
            }
            header.set_entry_type(tar::EntryType::Directory);
            archive.append_data(&mut header, &name, std::io::empty())?;
            append_guest_tree(archive, root, &name, accounts, mtime, links)?;
        } else if metadata.file_type().is_symlink() {
            header.set_entry_type(tar::EntryType::Symlink);
            archive.append_link(&mut header, &name, fs::read_link(entry.path())?)?;
        } else if metadata.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.nlink() > 1 {
                    let key = (metadata.dev(), metadata.ino(), uid, gid);
                    if let Some(first) = links.get(&key) {
                        header.set_entry_type(tar::EntryType::Link);
                        archive.append_link(&mut header, &name, first)?;
                        continue;
                    }
                    links.insert(key, name.clone());
                }
            }
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(metadata.len());
            archive.append_data(&mut header, &name, fs::File::open(entry.path())?)?;
        } else {
            return Err(std::io::Error::other(format!(
                "unsupported filesystem input: {}",
                name.display()
            )));
        }
    }
    Ok(())
}

pub(crate) fn file_size(path: &Path) -> Result<u64, String> {
    fs::metadata(path)
        .map(|metadata| metadata.len())
        .map_err(|e| format!("failed to stat {}: {e}", path.display()))
}

pub(crate) fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    copy_dir_recursive_inner(src, dst, &mut BTreeMap::new())
}

pub(crate) fn copy_composed_tree(
    source: &Path,
    destination: &Path,
    staging_root: &Path,
    source_metadata: Option<&CompositionMetadata>,
    metadata: &mut CompositionMetadata,
) -> Result<(), String> {
    let relative = destination
        .strip_prefix(staging_root)
        .map_err(|_| "image layer destination is outside staging root".to_string())?;
    copy_dir_recursive(source, destination)?;
    // Generated application files may have no explicit source record. Clear
    // metadata of every replaced node before restoring the source's records.
    metadata.ensure_parent_directories(relative);
    metadata.capture_tree(source, relative)?;
    if let Some(source_metadata) = source_metadata {
        metadata.overlay_tree(source_metadata, relative)?;
    }
    Ok(())
}

fn copy_dir_recursive_inner(
    src: &Path,
    dst: &Path,
    hardlinks: &mut BTreeMap<(u64, u64), PathBuf>,
) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("failed to create {}: {e}", dst.display()))?;
    for entry in
        fs::read_dir(src).map_err(|e| format!("failed to read_dir {}: {e}", src.display()))?
    {
        let entry = entry.map_err(|e| format!("failed to read dir entry: {e}"))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_symlink() {
            let link_target = fs::read_link(&src_path)
                .map_err(|e| format!("failed to read symlink {}: {e}", src_path.display()))?;
            remove_existing_path(&dst_path)?;
            std::os::unix::fs::symlink(&link_target, &dst_path).map_err(|e| {
                format!(
                    "failed to create symlink {} -> {}: {e}",
                    dst_path.display(),
                    link_target.display()
                )
            })?;
        } else if src_path.is_dir() {
            copy_dir_recursive_inner(&src_path, &dst_path, hardlinks)?;
        } else {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let metadata = fs::metadata(&src_path)
                    .map_err(|e| format!("failed to stat {}: {e}", src_path.display()))?;
                if metadata.nlink() > 1 {
                    let key = (metadata.dev(), metadata.ino());
                    if let Some(first) = hardlinks.get(&key) {
                        remove_existing_path(&dst_path)?;
                        fs::hard_link(first, &dst_path).map_err(|e| {
                            format!(
                                "failed to preserve hardlink {} -> {}: {e}",
                                src_path.display(),
                                first.display()
                            )
                        })?;
                        continue;
                    }
                    hardlinks.insert(key, dst_path.clone());
                }
            }
            remove_existing_path(&dst_path)?;
            fs::copy(&src_path, &dst_path).map_err(|e| {
                format!(
                    "failed to copy {} -> {}: {e}",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
        }
    }
    Ok(())
}

pub(crate) fn remove_existing_path(path: &Path) -> Result<(), String> {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        fs::remove_dir_all(path).map_err(|e| format!("failed to remove {}: {e}", path.display()))
    } else {
        fs::remove_file(path).map_err(|e| format!("failed to remove {}: {e}", path.display()))
    }
}

pub(crate) fn archive_entry_relative_path(
    path: &Path,
    strip_components: usize,
) -> Result<Option<PathBuf>, String> {
    if path.is_absolute() {
        return Err(format!("refusing absolute archive path {}", path.display()));
    }

    let mut clean = PathBuf::new();
    for (index, component) in path.components().skip(strip_components).enumerate() {
        match component {
            Component::Normal(component) => clean.push(component),
            Component::CurDir if index == 0 => {}
            Component::CurDir => {
                return Err(format!(
                    "refusing archive path {} with embedded current-directory component",
                    path.display()
                ));
            }
            Component::ParentDir => {
                return Err(format!("refusing archive path {} with ..", path.display()));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("refusing absolute archive path {}", path.display()));
            }
        }
    }

    if clean.as_os_str().is_empty() {
        Ok(None)
    } else {
        Ok(Some(clean))
    }
}

pub(crate) fn lexical_absolute_components(path: &Path) -> Option<Vec<std::ffi::OsString>> {
    if !path.is_absolute() {
        return None;
    }

    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) => return None,
            Component::RootDir | Component::CurDir => {}
            Component::Normal(component) => components.push(component.to_os_string()),
            Component::ParentDir => {
                components.pop()?;
            }
        }
    }
    Some(components)
}

pub(crate) fn lexical_contains(root: &Path, target: &Path) -> bool {
    let Some(root_components) = lexical_absolute_components(root) else {
        return false;
    };
    let Some(target_components) = lexical_absolute_components(target) else {
        return false;
    };
    target_components.starts_with(&root_components)
}

pub(crate) fn ensure_no_symlink_ancestors(dest_root: &Path, dest: &Path) -> Result<(), String> {
    if !lexical_contains(dest_root, dest) {
        return Err(format!(
            "refusing archive path {} (escapes extraction root)",
            dest.display()
        ));
    }

    let relative = dest.strip_prefix(dest_root).map_err(|error| {
        format!(
            "failed to inspect archive destination {} below {}: {error}",
            dest.display(),
            dest_root.display()
        )
    })?;
    let mut current = dest_root.to_path_buf();
    check_not_symlink(&current)?;
    for component in relative.components() {
        current.push(component.as_os_str());
        check_not_symlink(&current)?;
    }
    Ok(())
}

pub(crate) fn check_not_symlink(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "refusing archive entry below symlink {}",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("failed to inspect {}: {error}", path.display())),
    }
}

pub(crate) fn archive_symlink_target_path(
    dest_root: &Path,
    dest: &Path,
    target: &Path,
) -> Result<PathBuf, String> {
    if target
        .components()
        .any(|component| matches!(component, Component::Prefix(_)))
    {
        return Err(format!(
            "refusing symlink {} (escapes extraction root)",
            target.display()
        ));
    }

    if target.is_absolute() {
        let mut resolved = dest_root.to_path_buf();
        for component in target.components() {
            match component {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(component) => resolved.push(component),
                Component::ParentDir => resolved.push(".."),
                Component::Prefix(_) => unreachable!(),
            }
        }
        Ok(resolved)
    } else {
        let parent = dest.parent().ok_or_else(|| {
            format!(
                "failed to determine parent directory for archive path {}",
                dest.display()
            )
        })?;
        Ok(parent.join(target))
    }
}

pub(crate) fn archive_node_metadata<R: Read>(
    entry: &mut tar::Entry<'_, R>,
) -> Result<NodeMetadata, String> {
    let entry_type = entry.header().entry_type();
    let file_type = if entry_type.is_dir() {
        0o040000
    } else if entry_type.is_symlink() {
        0o120000
    } else {
        0o100000
    };
    let uid = u32::try_from(
        entry
            .header()
            .uid()
            .map_err(|error| format!("failed to read archive uid: {error}"))?,
    )
    .map_err(|_| "archive uid exceeds ext2's 32-bit range".to_string())?;
    let gid = u32::try_from(
        entry
            .header()
            .gid()
            .map_err(|error| format!("failed to read archive gid: {error}"))?,
    )
    .map_err(|_| "archive gid exceeds ext2's 32-bit range".to_string())?;
    let mode = file_type
        | (entry
            .header()
            .mode()
            .map_err(|error| format!("failed to read archive mode: {error}"))?
            & 0o7777);
    let mut mtime_sec = i64::try_from(
        entry
            .header()
            .mtime()
            .map_err(|error| format!("failed to read archive mtime: {error}"))?,
    )
    .map_err(|_| "archive mtime exceeds the supported range".to_string())?;
    let mut mtime_nsec = 0;
    let mut xattrs = BTreeMap::new();
    if let Some(extensions) = entry
        .pax_extensions()
        .map_err(|error| format!("failed to read archive PAX headers: {error}"))?
    {
        for extension in extensions {
            let extension = extension
                .map_err(|error| format!("failed to parse archive PAX header: {error}"))?;
            let key = extension
                .key()
                .map_err(|_| "archive PAX key is not UTF-8".to_string())?;
            if key == "mtime" {
                (mtime_sec, mtime_nsec) = parse_pax_mtime(extension.value_bytes())?;
            } else if let Some(name) = key.strip_prefix("SCHILY.xattr.") {
                if name.is_empty() || name.contains(['\0', '\n', '\r']) {
                    return Err("archive PAX xattr has an invalid name".to_string());
                }
                xattrs.insert(name.to_string(), extension.value_bytes().to_vec());
            }
        }
    }
    Ok(NodeMetadata {
        uid,
        gid,
        mode,
        mtime_sec,
        mtime_nsec,
        xattrs,
        inferred: false,
    })
}

pub(crate) fn parse_pax_mtime(value: &[u8]) -> Result<(i64, u32), String> {
    let text = core::str::from_utf8(value)
        .map_err(|_| "archive PAX mtime is not valid decimal text".to_string())?;
    let (negative, magnitude) = if let Some(value) = text.strip_prefix('-') {
        (true, value)
    } else {
        (false, text.strip_prefix('+').unwrap_or(text))
    };
    let (whole, fraction) = magnitude.split_once('.').unwrap_or((magnitude, ""));
    if whole.is_empty() || !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("invalid archive PAX mtime {text:?}"));
    }
    if fraction.len() > 9 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("archive PAX mtime {text:?} has invalid precision"));
    }
    let whole: i64 = whole
        .parse()
        .map_err(|_| format!("archive PAX mtime {text:?} is out of range"))?;
    let nanos = if fraction.is_empty() {
        0u32
    } else {
        format!("{fraction:0<9}")
            .parse::<u32>()
            .map_err(|_| format!("invalid archive PAX mtime {text:?}"))?
    };
    if negative && nanos != 0 {
        let seconds = whole
            .checked_neg()
            .and_then(|value| value.checked_sub(1))
            .ok_or_else(|| format!("archive PAX mtime {text:?} is out of range"))?;
        Ok((seconds, 1_000_000_000 - nanos))
    } else if negative && whole == i64::MIN {
        Err(format!("archive PAX mtime {text:?} is out of range"))
    } else {
        Ok((if negative { -whole } else { whole }, nanos))
    }
}

pub(crate) fn extract_archive_entries<R: Read>(
    archive: &mut tar::Archive<R>,
    strip_components: usize,
    dest_root: &Path,
    staging_root: &Path,
    metadata: &mut CompositionMetadata,
) -> Result<(), String> {
    let destination_prefix = dest_root.strip_prefix(staging_root).map_err(|_| {
        format!(
            "archive destination {} is outside staging root {}",
            dest_root.display(),
            staging_root.display()
        )
    })?;
    let mut directory_modes = BTreeMap::new();
    for entry in archive
        .entries()
        .map_err(|error| format!("failed to read archive entries: {error}"))?
    {
        let mut entry = entry.map_err(|error| format!("failed to read archive entry: {error}"))?;
        let path = entry
            .path()
            .map_err(|error| format!("failed to read archive entry path: {error}"))?
            .into_owned();
        if entry.path_bytes().starts_with(b"/") {
            return Err(format!("refusing absolute archive path {}", path.display()));
        }
        let relative = archive_entry_relative_path(&path, strip_components)?;
        let metadata_path = relative.as_deref().map_or_else(
            || destination_prefix.to_path_buf(),
            |relative| destination_prefix.join(relative),
        );
        let Some(relative) = relative else {
            if entry.header().entry_type().is_dir()
                && path
                    .components()
                    .filter(|component| matches!(component, Component::Normal(_)))
                    .count()
                    == strip_components
            {
                metadata.ensure_parent_directories(&metadata_path);
                metadata.set_entry(metadata_path, archive_node_metadata(&mut entry)?)?;
            }
            continue;
        };
        metadata.ensure_parent_directories(&metadata_path);
        let node_metadata = archive_node_metadata(&mut entry)?;
        let dest = dest_root.join(relative);
        if !dest.starts_with(dest_root) || !lexical_contains(dest_root, &dest) {
            return Err(format!(
                "refusing archive path {} (escapes extraction root)",
                path.display()
            ));
        }

        let entry_type = entry.header().entry_type();
        if entry_type.is_hard_link() {
            let target = entry
                .link_name()
                .map_err(|error| {
                    format!(
                        "failed to read hardlink target for {}: {error}",
                        path.display()
                    )
                })?
                .ok_or_else(|| format!("archive hardlink {} has no target", path.display()))?;
            let Some(target_relative) =
                archive_entry_relative_path(target.as_ref(), strip_components)?
            else {
                return Err(format!(
                    "archive hardlink {} has an empty target",
                    path.display()
                ));
            };
            let target_dest = dest_root.join(target_relative);
            if !target_dest.starts_with(dest_root) || !lexical_contains(dest_root, &target_dest) {
                return Err(format!(
                    "refusing hardlink {} (target escapes extraction root)",
                    target.display()
                ));
            }
            ensure_no_symlink_ancestors(dest_root, &target_dest)?;
            let target_metadata = fs::symlink_metadata(&target_dest).map_err(|error| {
                format!(
                    "failed to inspect hardlink target {} for {}: {error}",
                    target_dest.display(),
                    path.display()
                )
            })?;
            if !target_metadata.file_type().is_file() {
                return Err(format!(
                    "refusing hardlink {} to non-file {}",
                    path.display(),
                    target.display()
                ));
            }

            let parent = dest.parent().ok_or_else(|| {
                format!(
                    "failed to determine directory for hardlink {}",
                    path.display()
                )
            })?;
            fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
            ensure_no_symlink_ancestors(dest_root, &dest)?;
            remove_existing_path(&dest)?;
            fs::hard_link(&target_dest, &dest).map_err(|error| {
                format!(
                    "failed to create hardlink {} -> {}: {error}",
                    path.display(),
                    target.display()
                )
            })?;
            let mode =
                entry.header().mode().map_err(|error| {
                    format!("failed to read mode for {}: {error}", path.display())
                })? & (0o7777 & !0o7000);
            fs::set_permissions(&dest, std::os::unix::fs::PermissionsExt::from_mode(mode))
                .map_err(|error| {
                    format!(
                        "failed to set permissions on hardlink {}: {error}",
                        dest.display()
                    )
                })?;
            metadata.set_entry(metadata_path, node_metadata)?;
            continue;
        }
        if !entry_type.is_file() && !entry_type.is_dir() && !entry_type.is_symlink() {
            return Err(format!("refusing special archive entry {}", path.display()));
        }

        if entry_type.is_file() {
            let parent = dest.parent().ok_or_else(|| {
                format!(
                    "failed to determine parent directory for archive path {}",
                    path.display()
                )
            })?;
            fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
            ensure_no_symlink_ancestors(dest_root, &dest)?;
            // Replace a previous read-only regular file without changing its mode.
            if fs::symlink_metadata(&dest).is_ok_and(|metadata| metadata.is_file()) {
                fs::remove_file(&dest)
                    .map_err(|error| format!("failed to replace {}: {error}", dest.display()))?;
            }
            let mut file = fs::File::create(&dest)
                .map_err(|error| format!("failed to create {}: {error}", dest.display()))?;
            std::io::copy(&mut entry, &mut file)
                .map_err(|error| format!("failed to extract {}: {error}", path.display()))?;
            let mode =
                entry.header().mode().map_err(|error| {
                    format!("failed to read mode for {}: {error}", path.display())
                })? & (0o7777 & !0o7000);
            fs::set_permissions(&dest, std::os::unix::fs::PermissionsExt::from_mode(mode))
                .map_err(|error| {
                    format!("failed to set permissions on {}: {error}", dest.display())
                })?;
            metadata.set_entry(metadata_path, node_metadata)?;
        } else if entry_type.is_dir() {
            ensure_no_symlink_ancestors(dest_root, &dest)?;
            fs::create_dir_all(&dest)
                .map_err(|error| format!("failed to create {}: {error}", dest.display()))?;
            ensure_no_symlink_ancestors(dest_root, &dest)?;
            let mode =
                entry.header().mode().map_err(|error| {
                    format!("failed to read mode for {}: {error}", path.display())
                })? & (0o7777 & !0o7000);
            // Keep directories writable while their children are extracted,
            // including when retrying a partially extracted read-only tree.
            fs::set_permissions(
                &dest,
                std::os::unix::fs::PermissionsExt::from_mode(mode | 0o700),
            )
            .map_err(|error| format!("failed to set permissions on {}: {error}", dest.display()))?;
            directory_modes.insert(dest, mode);
            metadata.set_entry(metadata_path, node_metadata)?;
        } else {
            let target = entry
                .link_name()
                .map_err(|error| {
                    format!(
                        "failed to read symlink target for {}: {error}",
                        path.display()
                    )
                })?
                .ok_or_else(|| format!("archive symlink {} has no target", path.display()))?;
            let resolved_target = archive_symlink_target_path(dest_root, &dest, target.as_ref())?;
            if !lexical_contains(dest_root, &resolved_target) {
                return Err(format!(
                    "refusing symlink {} (escapes extraction root)",
                    target.display()
                ));
            }
            let parent = dest.parent().ok_or_else(|| {
                format!(
                    "failed to determine parent directory for archive path {}",
                    path.display()
                )
            })?;
            fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
            ensure_no_symlink_ancestors(dest_root, &dest)?;
            std::os::unix::fs::symlink(target.as_ref(), &dest).map_err(|error| {
                format!(
                    "failed to create symlink {} -> {}: {error}",
                    dest.display(),
                    target.display()
                )
            })?;
            metadata.set_entry(metadata_path, node_metadata)?;
        }
    }
    // Restrict children before their parents, so a parent without search
    // permission cannot prevent restoring a descendant's archived mode.
    let mut directories: Vec<_> = directory_modes.into_iter().collect();
    directories.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    for (path, mode) in directories {
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(mode))
            .map_err(|error| format!("failed to set permissions on {}: {error}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn extract_archive_safe(
    archive_path: &Path,
    format: ArchiveFormat,
    strip_components: usize,
    dest_root: &Path,
) -> Result<(), String> {
    extract_archive_safe_with_metadata(
        archive_path,
        format,
        strip_components,
        dest_root,
        dest_root,
        &mut CompositionMetadata::default(),
    )
}

pub(crate) fn extract_archive_safe_with_metadata(
    archive_path: &Path,
    format: ArchiveFormat,
    strip_components: usize,
    dest_root: &Path,
    staging_root: &Path,
    metadata: &mut CompositionMetadata,
) -> Result<(), String> {
    let dest_root = if dest_root.is_absolute() {
        dest_root.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| format!("failed to get current directory: {error}"))?
            .join(dest_root)
    };
    fs::create_dir_all(&dest_root)
        .map_err(|error| format!("failed to create {}: {error}", dest_root.display()))?;
    ensure_no_symlink_ancestors(&dest_root, &dest_root)?;

    let file = fs::File::open(archive_path)
        .map_err(|error| format!("failed to open archive {}: {error}", archive_path.display()))?;
    match format {
        ArchiveFormat::Tar => {
            let mut archive = tar::Archive::new(file);
            extract_archive_entries(
                &mut archive,
                strip_components,
                &dest_root,
                staging_root,
                metadata,
            )
        }
        ArchiveFormat::TarGz => {
            let decoder = flate2::read::GzDecoder::new(file);
            let mut archive = tar::Archive::new(decoder);
            extract_archive_entries(
                &mut archive,
                strip_components,
                &dest_root,
                staging_root,
                metadata,
            )
        }
        ArchiveFormat::TarZst => {
            let decoder = zstd::stream::Decoder::new(file)
                .map_err(|error| format!("failed to open zstd archive: {error}"))?;
            let mut archive = tar::Archive::new(decoder);
            extract_archive_entries(
                &mut archive,
                strip_components,
                &dest_root,
                staging_root,
                metadata,
            )
        }
        ArchiveFormat::TarXz => {
            let decoder = xz2::read::XzDecoder::new(file);
            let mut archive = tar::Archive::new(decoder);
            extract_archive_entries(
                &mut archive,
                strip_components,
                &dest_root,
                staging_root,
                metadata,
            )
        }
    }
}

pub(crate) fn archive_destination(staging_dir: &Path, to: &str) -> Result<PathBuf, String> {
    let relative = Path::new(to.trim_start_matches('/'));
    let Some(relative) = archive_entry_relative_path(relative, 0)? else {
        return Ok(staging_dir.to_path_buf());
    };
    Ok(staging_dir.join(relative))
}

pub(crate) fn apply_archive_layer(
    archive: &ResolvedArchive,
    staging_dir: &Path,
    cache_dir: &Path,
    layer_locks: &mut Vec<LayerLock>,
    metadata: &mut CompositionMetadata,
) -> Result<(), String> {
    let archive_path = fetch_archive_by_sha256(&archive.url, &archive.sha256, cache_dir)?;
    apply_local_archive_layer(archive, &archive_path, staging_dir, layer_locks, metadata)
}

pub(crate) fn apply_local_archive_layer(
    archive: &ResolvedArchive,
    archive_path: &Path,
    staging_dir: &Path,
    layer_locks: &mut Vec<LayerLock>,
    metadata: &mut CompositionMetadata,
) -> Result<(), String> {
    let dest_root = archive_destination(staging_dir, &archive.to)?;
    extract_archive_safe_with_metadata(
        archive_path,
        archive.format.clone(),
        archive.strip_components,
        &dest_root,
        staging_dir,
        metadata,
    )?;
    layer_locks.push(LayerLock::Archive {
        source: LockPackageSource::archive(archive.url.clone(), archive.sha256.clone()),
        to: archive.to.clone(),
        format: archive.format.clone(),
        strip_components: archive.strip_components,
        hash: archive.sha256.clone(),
    });
    Ok(())
}

pub(crate) fn apply_copy_layer(
    file: &ResolvedFile,
    staging_dir: &Path,
    cache_dir: &Path,
    prev_section_lock: Option<&SectionLock>,
    tpl_ctx: &TemplateContext,
    layer_locks: &mut Vec<LayerLock>,
    metadata: &mut CompositionMetadata,
) -> Result<(), String> {
    let local_path = match &file.source {
        FileSource::Local(p) => p.clone(),
        FileSource::Url(u) => {
            let expected = prev_section_lock.and_then(|s| {
                s.copy_locks()
                    .find(|lock| copy_lock_matches_input(lock, file))
                    .map(|lock| lock.hash)
            });
            let (path, hash) = fetch_url_cached(u, cache_dir, expected.as_deref())?;
            layer_locks.push(LayerLock::Copy {
                source: u.clone(),
                to: file.to.clone(),
                template: file.template,
                hash,
            });
            path
        }
    };

    let dest = staging_dir.join(file.to.trim_start_matches('/'));
    let destination_relative = Path::new(file.to.trim_start_matches('/'));
    metadata.ensure_parent_directories(destination_relative);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    if local_path.is_dir() {
        copy_dir_recursive(&local_path, &dest)?;
        metadata.capture_tree(&local_path, destination_relative)?;
    } else if file.template {
        metadata.invalidate(destination_relative);
        let content = fs::read_to_string(&local_path)
            .map_err(|e| format!("failed to read template {}: {e}", local_path.display()))?;
        let expanded = tpl_ctx.expand(&content);
        remove_existing_path(&dest)?;
        fs::write(&dest, expanded).map_err(|e| {
            format!(
                "failed to write template {} -> {}: {e}",
                local_path.display(),
                dest.display()
            )
        })?;
        metadata.capture_node(&local_path, destination_relative)?;
    } else {
        metadata.invalidate(destination_relative);
        copy_path_or_dir(&local_path, &dest)?;
        metadata.capture_node(&local_path, destination_relative)?;
    }

    Ok(())
}

pub(crate) fn image_output_path(
    project: &Path,
    images: &BTreeMap<String, ManifestImageSection>,
    image_name: &str,
) -> Result<PathBuf, String> {
    let image = images
        .get(image_name)
        .ok_or_else(|| format!("unknown image '{}'", image_name))?;
    let output = image.output.as_deref().unwrap_or(".scarlet/images/output");
    Ok(project.join(output))
}

pub(crate) fn initramfs_path_from_layers(
    project: &Path,
    images: &BTreeMap<String, ManifestImageSection>,
    section: &ResolvedSection,
) -> Option<PathBuf> {
    section.layers.iter().find_map(|layer| match layer {
        ResolvedLayer::Copy(file) if file.to == "/boot/initramfs" => match &file.source {
            FileSource::Local(path) => Some(path.clone()),
            FileSource::Url(_) => None,
        },
        ResolvedLayer::Image { source, to } if to == "/boot/initramfs" => {
            image_output_path(project, images, source).ok()
        }
        _ => None,
    })
}

pub(crate) fn plugin_packages_from_layers(
    project: &Path,
    images: &BTreeMap<String, ManifestImageSection>,
    section: &ResolvedSection,
) -> Result<Vec<PluginRequestPackage>, String> {
    let mut packages = Vec::new();
    for layer in &section.layers {
        match layer {
            ResolvedLayer::Copy(file) => {
                if file.to != "/boot/initramfs"
                    && let FileSource::Local(source) = &file.source
                {
                    packages.push(PluginRequestPackage {
                        source: source.display().to_string(),
                        to: file.to.clone(),
                    });
                }
            }
            ResolvedLayer::Image { source, to } => {
                packages.push(PluginRequestPackage {
                    source: image_output_path(project, images, source)?
                        .display()
                        .to_string(),
                    to: to.clone(),
                });
            }
            ResolvedLayer::Archive(_) | ResolvedLayer::Package(_) | ResolvedLayer::App { .. } => {}
        }
    }
    Ok(packages)
}

pub(crate) fn copy_path_or_dir(source: &Path, dest: &Path) -> Result<(), String> {
    if source.is_dir() {
        copy_dir_recursive(source, dest)
    } else {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
        remove_existing_path(dest)?;
        fs::copy(source, dest).map_err(|e| {
            format!(
                "failed to copy {} -> {}: {e}",
                source.display(),
                dest.display()
            )
        })?;
        Ok(())
    }
}

pub(crate) fn build_initramfs_newc_from_staging(
    staging_dir: &Path,
    output_path: &Path,
    mtime: u32,
) -> Result<(), String> {
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }

    let mut output_file = fs::File::create(output_path)
        .map_err(|e| format!("failed to create {}: {e}", output_path.display()))?;

    write_newc_tree(&mut output_file, staging_dir, staging_dir, mtime)?;
    write_newc_trailer(&mut output_file)?;

    Ok(())
}

pub(crate) fn write_newc_trailer(output: &mut fs::File) -> Result<(), String> {
    use std::io::Write;
    let trailer_name = "TRAILER!!!";
    let name_size = trailer_name.len() + 1;
    let header = format!(
        "070701{ino:08x}{mode:08x}{uid:08x}{gid:08x}{nlink:08x}{mtime:08x}{file_size:08x}{dev_major:08x}{dev_minor:08x}{rdev_major:08x}{rdev_minor:08x}{name_size:08x}{check:08x}",
        ino = 0,
        mode = 0,
        uid = 0,
        gid = 0,
        nlink = 1,
        mtime = 0,
        file_size = 0,
        dev_major = 0,
        dev_minor = 0,
        rdev_major = 0,
        rdev_minor = 0,
        name_size = name_size,
        check = 0,
    );
    output
        .write_all(header.as_bytes())
        .map_err(|e| format!("write failed: {e}"))?;
    output
        .write_all(trailer_name.as_bytes())
        .map_err(|e| format!("write failed: {e}"))?;
    output
        .write_all(&[0])
        .map_err(|e| format!("write failed: {e}"))?;
    pad4(output, 110 + name_size)?;
    Ok(())
}
