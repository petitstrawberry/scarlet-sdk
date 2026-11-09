#![cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{fs, path::PathBuf, process::Command};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "scarlet-host-cargo-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("tools")).unwrap();
        fs::create_dir_all(root.join("package")).unwrap();
        fs::create_dir_all(root.join("caller-target/unusual-layout")).unwrap();
        fs::write(
            root.join("package/Cargo.toml"),
            "[package]\nname = 'hello'\nversion = '0.1.0'\n",
        )
        .unwrap();
        fs::write(root.join("kernel"), "kernel fixture").unwrap();
        fs::write(
            root.join("scarlet.toml"),
            r#"
schema_version = 2
[project]
name = "host-cargo"
[kernel]
package = "scarlet"
source = { path = "package" }
target_json = "aarch64-unknown-none-elf.json"
[userspace]
cargo-config = "userspace.toml"
[images.rootfs]
format = "newc"
output = "rootfs.cpio"
[[images.rootfs.layers]]
kind = "cargo"
source = "package"
package = "hello"
bin = "hello"
features = ["demo"]
default-features = false
to = "/bin/hello"
"#,
        )
        .unwrap();
        fs::write(root.join("userspace.toml"), "").unwrap();
        fs::write(
            root.join("caller-target/unusual-layout/hello"),
            "chosen artifact",
        )
        .unwrap();
        fs::write(
            root.join("tools/cargo"),
            r#"#!/bin/sh
printf '%s\n' "$CARGO_HOME" "$CARGO_TARGET_DIR" "$RUSTC" "$RUSTFLAGS" "$@" > "$TEST_RECORD"
/bin/cat "$TEST_MESSAGES"
exit "${TEST_EXIT:-0}"
"#,
        )
        .unwrap();
        fs::set_permissions(root.join("tools/cargo"), fs::Permissions::from_mode(0o755)).unwrap();
        let artifact = root.join("caller-target/unusual-layout/hello");
        let mut messages = String::new();
        for (id, path) in [
            ("path+file:///dependency#other@1.0.0", root.join("wrong")),
            ("path+file:///package#hello@0.1.0", artifact),
        ] {
            messages.push_str(&serde_json::json!({"reason":"compiler-artifact", "package_id":id, "target":{"name":"hello"}, "profile":{"test":false}, "executable":path}).to_string());
            messages.push('\n');
        }
        fs::write(root.join("messages"), messages).unwrap();
        Self(root)
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cargo-scarlet"));
        cmd.args(["image", "--project"])
            .arg(&self.0)
            .args(["--no-build", "--kernel-elf"])
            .arg(self.0.join("kernel"))
            .env("PATH", self.0.join("tools"))
            .env("CARGO_HOME", self.0.join("caller-home"))
            .env("CARGO_TARGET_DIR", self.0.join("caller-target"))
            .env("RUSTC", "caller-rustc")
            .env("RUSTFLAGS", "caller-flags")
            .env("TEST_RECORD", self.0.join("record"))
            .env("TEST_MESSAGES", self.0.join("messages"));
        cmd
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn legacy_cargo_inherits_environment_and_installs_reported_artifact() {
    let f = Fixture::new();
    let output = f.command().output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("deprecated"));
    let record = fs::read_to_string(f.0.join("record")).unwrap();
    for value in [
        "caller-home",
        "caller-target",
        "caller-rustc",
        "caller-flags",
        "--message-format=json-render-diagnostics",
        "aarch64-unknown-scarlet",
        "--no-default-features",
        "demo",
        "userspace.toml",
    ] {
        assert!(record.contains(value), "missing {value}: {record}");
    }
    assert_eq!(
        fs::read(f.0.join(".scarlet/staging/rootfs/bin/hello")).unwrap(),
        b"chosen artifact"
    );
    assert!(!f.0.join(".scarlet/cache/target").exists());
    assert!(!f.0.join(".scarlet/cache/cargo-home").exists());
}

#[test]
fn failed_cargo_does_not_install_a_reported_or_stale_artifact() {
    let f = Fixture::new();
    let output = f.command().env("TEST_EXIT", "1").output().unwrap();
    assert!(!output.status.success());
    assert!(!f.0.join(".scarlet/staging/rootfs/bin/hello").exists());
    assert!(!f.0.join("rootfs.cpio").exists());
}

#[test]
fn successful_cargo_without_matching_messages_cannot_reuse_stale_output() {
    let f = Fixture::new();
    fs::write(f.0.join("messages"), "").unwrap();
    let output = f.command().output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("0 matching artifacts"));
    assert!(!f.0.join("rootfs.cpio").exists());
}

#[test]
fn library_layer_selects_reported_shared_library_instead_of_rlib() {
    let f = Fixture::new();
    let manifest = fs::read_to_string(f.0.join("scarlet.toml"))
        .unwrap()
        .replace("bin = \"hello\"", "lib = \"hello\"");
    fs::write(f.0.join("scarlet.toml"), manifest).unwrap();
    let library = f.0.join("caller-target/unusual-layout/libhello.so");
    fs::write(&library, b"shared library artifact").unwrap();
    fs::write(
        f.0.join("messages"),
        serde_json::json!({
            "reason": "compiler-artifact", "package_id": "path+file:///package#hello@0.1.0",
            "target": {"name": "hello"}, "profile": {"test": false},
            "filenames": [f.0.join("libhello.rlib"), library], "executable": null
        })
        .to_string(),
    )
    .unwrap();
    let output = f.command().output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read(f.0.join(".scarlet/staging/rootfs/bin/hello")).unwrap(),
        b"shared library artifact"
    );
    let record = fs::read_to_string(f.0.join("record")).unwrap();
    assert!(record.lines().any(|line| line == "--lib"));
    assert!(!record.lines().any(|line| line == "--bin"));
}
