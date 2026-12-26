#![cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "scarlet-resolved-loader-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("tools")).unwrap();
        for name in ["kernel", "initramfs", "loader.efi"] {
            fs::write(path.join(name), name).unwrap();
        }
        symlink("/bin/sh", path.join("tools/sh")).unwrap();
        for name in ["mformat", "mmd", "mcopy", "curl", "git", "tar"] {
            let script = if ["curl", "git", "tar"].contains(&name) {
                "#!/bin/sh\nprintf '%s\\n' \"$0\" >> \"$TEST_LOG\"\nexit 97\n"
            } else {
                "#!/bin/sh\nprintf '%s\\n' \"$0\" \"$@\" >> \"$TEST_LOG\"\n"
            };
            fs::write(path.join("tools").join(name), script).unwrap();
            fs::set_permissions(
                path.join("tools").join(name),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        Self(path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn request_uses_supplied_efi_without_acquisition_tools() {
    for (arch, loader) in [
        ("aarch64", "BOOTAA64.EFI"),
        ("riscv64", "BOOTRISCV64.EFI"),
        ("x86_64", "BOOTX64.EFI"),
    ] {
        assert_request_uses_supplied_efi(arch, loader);
    }
}

fn assert_request_uses_supplied_efi(arch: &str, loader: &str) {
    let f = Fixture::new();
    let request = serde_json::json!({ "arch":arch, "kernel_elf":f.0.join("kernel"), "initramfs":f.0.join("initramfs"),
        "output": f.0.join("boot.img"), "section":{"limine_efi": f.0.join("loader.efi"), "no_fetch":true} });
    let mut child = Command::new(env!("CARGO_BIN_EXE_cargo-scarlet-plugin-limine"))
        .env("PATH", f.0.join("tools"))
        .env("TEST_LOG", f.0.join("log"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let log = fs::read_to_string(f.0.join("log")).unwrap();
    assert!(log.contains("loader.efi"));
    assert!(log.contains(&format!("::/EFI/BOOT/{loader}")));
    for name in ["curl", "git", "tar"] {
        assert!(!log.contains(&format!("tools/{name}")));
    }
    // Fake mtools validate command routing, not the generated FAT filesystem.
}

#[test]
fn no_fetch_without_loader_fails_before_image_creation() {
    let f = Fixture::new();
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-scarlet-plugin-limine"))
        .args(["--arch", "aarch64", "--kernel"])
        .arg(f.0.join("kernel"))
        .arg("--initramfs")
        .arg(f.0.join("initramfs"))
        .arg("--output")
        .arg(f.0.join("boot.img"))
        .arg("--no-fetch")
        .env("PATH", f.0.join("tools"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--no-fetch requires"));
    assert!(!f.0.join("boot.img").exists());
    assert!(!f.0.join("log").exists());
}

#[test]
fn capabilities_do_not_require_image_arguments_or_external_tools() {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-scarlet-plugin-limine"))
        .arg("--capabilities")
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["artifact_protocol"], 1);
    assert_eq!(value["no_fetch"], true);
    assert_eq!(value["resolved_efi"], true);
}
