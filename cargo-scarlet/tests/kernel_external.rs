#![cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    root: PathBuf,
    target: String,
}
fn copy(source: &Path, dest: &Path) {
    fs::create_dir_all(dest).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        if entry.path().is_dir() {
            copy(&entry.path(), &dest.join(entry.file_name()));
        } else {
            fs::copy(entry.path(), dest.join(entry.file_name())).unwrap();
        }
    }
}
fn readonly(path: &Path, yes: bool) {
    if !yes {
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if path.is_dir() { 0o755 } else { 0o644 }),
        )
        .unwrap();
    }
    if path.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            readonly(&entry.unwrap().path(), yes);
        }
    }
    if yes {
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if path.is_dir() { 0o555 } else { 0o444 }),
        )
        .unwrap();
    }
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "scarlet-kernel-external-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../nix/tests/kernel-project");
        copy(&source, &root.join("project"));
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let output = Command::new(rustc).arg("-vV").output().unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let target = text
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .unwrap()
            .to_string();
        Self { root, target }
    }
    fn command(&self, operation: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-scarlet"));
        command
            .args(["kernel", operation, "--project"])
            .arg(self.root.join("project"))
            .arg("--work-dir")
            .arg(self.root.join("work"))
            .arg("--target")
            .arg(&self.target)
            .arg("--no-fetch")
            .env("CARGO_HOME", self.root.join("caller-cargo-home"));
        command
    }
    fn resolve(&self) {
        success(
            self.command("resolve")
                .arg("--output")
                .arg(self.root.join("inputs.json"))
                .output()
                .unwrap(),
        );
    }
    fn build(&self) -> Command {
        let mut command = self.command("build");
        command.arg("--cargo").arg(env!("CARGO"));
        command
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        readonly(&self.root, false);
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn success(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn readonly_bsp_kernel_and_modules_build_with_real_cargo_outside_sources() {
    let f = Fixture::new();
    fs::create_dir_all(f.root.join("project/bsp/target")).unwrap();
    fs::write(
        f.root.join("project/bsp/target/do-not-copy"),
        "cached output",
    )
    .unwrap();
    readonly(&f.root.join("project"), true);
    f.resolve();
    let inputs = fs::read(f.root.join("inputs.json")).unwrap();
    success(
        f.build()
            .arg("--inputs")
            .arg(f.root.join("inputs.json"))
            .arg("--frozen")
            .output()
            .unwrap(),
    );
    let output = Command::new(f.root.join("work/kernel.elf"))
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        "kernel/module fixture linked"
    );
    assert_eq!(inputs, fs::read(f.root.join("inputs.json")).unwrap());
    assert!(!f.root.join("project/.scarlet").exists());
    assert!(!f.root.join("project/.scarlet-operation.lock").exists());
    assert!(!f.root.join("project/bsp/Cargo.lock").exists());
    assert!(
        !f.root
            .join("work/kernel-build/bsp/target/do-not-copy")
            .exists()
    );
    let info: serde_json::Value =
        serde_json::from_slice(&fs::read(f.root.join("work/kernel.json")).unwrap()).unwrap();
    assert_eq!(info["kernel_elf"], "kernel.elf");
}

#[test]
fn frozen_changes_fail_before_replacing_previous_build() {
    for name in [
        "bsp/src/main.rs",
        "kernel/src/lib.rs",
        "module/src/lib.rs",
        "bsp/new-source",
    ] {
        let f = Fixture::new();
        f.resolve();
        fs::create_dir_all(f.root.join("work/kernel-build")).unwrap();
        fs::write(f.root.join("work/kernel-build/keep"), "previous build").unwrap();
        fs::write(f.root.join("project").join(name), "changed").unwrap();
        let output = f
            .build()
            .arg("--inputs")
            .arg(f.root.join("inputs.json"))
            .arg("--frozen")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{name}");
        assert!(f.root.join("work/kernel-build/keep").exists());
    }
}

#[test]
fn explicitly_disabled_features_are_checked_before_build() {
    let f = Fixture::new();
    let manifest = f.root.join("project/scarlet.toml");
    let text = fs::read_to_string(&manifest).unwrap().replace(
        "example = { enabled = true, path = \"module\" }",
        "example = { enabled = true, path = \"module\", features = [\"conflict\"] }",
    );
    fs::write(manifest, text).unwrap();
    let output = f.build().output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("explicitly disabled"));
    assert!(!f.root.join("work/kernel.elf").exists());
}

#[test]
fn kernel_resolution_never_invokes_cargo_or_userspace_builds() {
    let f = Fixture::new();
    let tools = f.root.join("tools");
    fs::create_dir_all(&tools).unwrap();
    for name in ["cargo", "git", "curl", "sh"] {
        let path = tools.join(name);
        fs::write(&path, "#!/bin/sh\nexit 97\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    success(
        f.command("resolve")
            .env("PATH", tools)
            .arg("--output")
            .arg(f.root.join("inputs.json"))
            .output()
            .unwrap(),
    );
    assert!(!f.root.join("work/kernel-build").exists());
}

fn fake_cargo(f: &Fixture) -> PathBuf {
    let path = f.root.join("provider-cargo");
    fs::write(&path, r#"#!/bin/sh
printf '%s\n' "$CARGO_HOME" "$CARGO_TARGET_DIR" "$RUSTC" "$RUSTFLAGS" "$PATH" "$@" >> "$TEST_RECORD"
case " $* " in
  *" metadata "*)
    printf '{"packages":[{"id":"bsp","name":"kernel-bsp-check","manifest_path":"%s/Cargo.toml"},{"id":"kernel","name":"scarlet"}],"resolve":{"nodes":[{"id":"kernel","features":["enabled"]}]}}\n' "$PWD"
    ;;
  *" build "*)
    mkdir -p "$CARGO_TARGET_DIR/custom-layout"
    printf 'provider artifact' > "$CARGO_TARGET_DIR/custom-layout/scarlet"
    printf '{"reason":"compiler-artifact","package_id":"other","target":{"name":"scarlet"},"profile":{"test":false},"executable":"/must-not-select"}\n'
    printf '{"reason":"compiler-artifact","package_id":"bsp","target":{"name":"scarlet"},"profile":{"test":false},"executable":"%s/custom-layout/scarlet"}\n' "$CARGO_TARGET_DIR"
    exit "${TEST_EXIT:-0}"
    ;;
  *) exit 97 ;;
esac
"#).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn provider_cargo_environment_flags_and_reported_artifact_are_used() {
    let f = Fixture::new();
    let toolchain = f.root.join("provider-tools");
    fs::create_dir(&toolchain).unwrap();
    let output = f
        .command("build")
        .arg("--toolchain-bin")
        .arg(&toolchain)
        .arg("--cargo")
        .arg(fake_cargo(&f))
        .arg("--locked")
        .env("TEST_RECORD", f.root.join("record"))
        .env("RUSTC", "provider-rustc")
        .env("RUSTFLAGS", "provider-flags")
        .env("CARGO_TARGET_DIR", f.root.join("unused-target"))
        .output()
        .unwrap();
    success(output);
    let record = fs::read_to_string(f.root.join("record")).unwrap();
    for expected in [
        "caller-cargo-home",
        "provider-rustc",
        "provider-flags",
        "--offline",
        "--locked",
        "--message-format=json-render-diagnostics",
        "kernel-build/target",
    ] {
        assert!(record.contains(expected), "{expected}: {record}");
    }
    assert!(record.lines().any(|line| {
        line.starts_with(&format!("{}:", toolchain.canonicalize().unwrap().display()))
    }));
    assert!(!record.contains("unused-target"));
    assert!(!record.lines().any(|line| line == "update"));
    assert_eq!(
        fs::read(f.root.join("work/kernel.elf")).unwrap(),
        b"provider artifact"
    );
}

#[test]
fn failed_cargo_preserves_previous_published_kernel() {
    let f = Fixture::new();
    fs::create_dir_all(f.root.join("work")).unwrap();
    fs::write(f.root.join("work/kernel.elf"), "previous kernel").unwrap();
    let output = f
        .command("build")
        .arg("--cargo")
        .arg(fake_cargo(&f))
        .env("TEST_RECORD", f.root.join("record"))
        .env("TEST_EXIT", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(
        fs::read(f.root.join("work/kernel.elf")).unwrap(),
        b"previous kernel"
    );
}

#[test]
fn external_git_kernel_and_module_tree_bindings_need_no_git_checkout() {
    let f = Fixture::new();
    copy(
        &f.root.join("project/kernel"),
        &f.root.join("external/kernel"),
    );
    copy(
        &f.root.join("project/module"),
        &f.root.join("external/module"),
    );
    let rev = "0123456789abcdef0123456789abcdef01234567";
    let manifest = f.root.join("project/scarlet.toml");
    let text = fs::read_to_string(&manifest)
        .unwrap()
        .replace(
            "source = { path = \"kernel\" }",
            &format!(
                "source = {{ git = \"https://example.invalid/kernel.git\", rev = \"{rev}\" }}"
            ),
        )
        .replace("path = \"module\"", "path = \"input:module\"");
    fs::write(manifest, text).unwrap();
    success(
        f.command("resolve")
            .arg("--bind")
            .arg(format!(
                "git:https://example.invalid/kernel.git#rev:{rev}={}",
                f.root.join("external").display()
            ))
            .arg("--bind")
            .arg(format!(
                "input:module={}",
                f.root.join("external/module").display()
            ))
            .arg("--output")
            .arg(f.root.join("inputs.json"))
            .output()
            .unwrap(),
    );
    success(
        f.build()
            .arg("--inputs")
            .arg(f.root.join("inputs.json"))
            .arg("--frozen")
            .output()
            .unwrap(),
    );
    assert!(f.root.join("work/kernel.elf").exists());
}

#[test]
fn caller_lock_is_copied_and_checked_without_modifying_the_original() {
    let f = Fixture::new();
    success(f.build().output().unwrap());
    let lock = fs::read(f.root.join("work/kernel-build/bsp/Cargo.lock")).unwrap();
    fs::write(f.root.join("caller.lock"), &lock).unwrap();
    success(
        f.command("resolve")
            .arg("--cargo-lock")
            .arg(f.root.join("caller.lock"))
            .arg("--output")
            .arg(f.root.join("inputs.json"))
            .output()
            .unwrap(),
    );
    success(
        f.build()
            .arg("--cargo-lock")
            .arg(f.root.join("caller.lock"))
            .arg("--inputs")
            .arg(f.root.join("inputs.json"))
            .arg("--frozen")
            .arg("--locked")
            .output()
            .unwrap(),
    );
    assert_eq!(lock, fs::read(f.root.join("caller.lock")).unwrap());
}

#[test]
fn source_directories_named_target_are_not_mistaken_for_cargo_caches() {
    let f = Fixture::new();
    fs::create_dir_all(f.root.join("project/bsp/src/target")).unwrap();
    fs::write(f.root.join("project/bsp/src/target/data"), "source asset").unwrap();
    let main = f.root.join("project/bsp/src/main.rs");
    let text = fs::read_to_string(&main).unwrap();
    fs::write(
        main,
        text + "\nconst _: &str = include_str!(\"target/data\");\n",
    )
    .unwrap();
    success(f.build().output().unwrap());
    assert!(
        f.root
            .join("work/kernel-build/bsp/src/target/data")
            .exists()
    );
}

#[test]
fn custom_target_architecture_comes_from_json_not_its_filename() {
    let f = Fixture::new();
    fs::rename(
        f.root.join("project/kernel"),
        f.root.join("project/kernel-aarch64"),
    )
    .unwrap();
    let manifest = f.root.join("project/scarlet.toml");
    let text = fs::read_to_string(&manifest)
        .unwrap()
        .replace("path = \"kernel\"", "path = \"kernel-{arch}\"")
        .replace("example = { enabled = true", "example = { enabled = false");
    fs::write(manifest, text).unwrap();
    fs::write(f.root.join("custom-board.json"), "{\"arch\":\"aarch64\"}").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-scarlet"))
        .args(["kernel", "resolve", "--project"])
        .arg(f.root.join("project"))
        .arg("--work-dir")
        .arg(f.root.join("work"))
        .arg("--target")
        .arg(f.root.join("custom-board.json"))
        .arg("--no-fetch")
        .arg("--output")
        .arg(f.root.join("inputs.json"))
        .output()
        .unwrap();
    success(output);
    assert!(
        fs::read_to_string(f.root.join("inputs.json"))
            .unwrap()
            .contains("kernel-aarch64")
    );
}

#[test]
fn required_symbol_failure_preserves_publication_and_the_cargo_artifact() {
    let f = Fixture::new();
    fs::create_dir_all(f.root.join("work")).unwrap();
    fs::write(f.root.join("work/kernel.elf"), "previous kernel").unwrap();
    fs::write(f.root.join("work/kernel.json"), "previous metadata").unwrap();
    let output = f
        .command("build")
        .arg("--cargo")
        .arg(fake_cargo(&f))
        .args(["--symbols", "required"])
        .env("TEST_RECORD", f.root.join("record"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("symbol postprocessing failed"));
    assert_eq!(
        fs::read(f.root.join("work/kernel.elf")).unwrap(),
        b"previous kernel"
    );
    assert_eq!(
        fs::read(f.root.join("work/kernel.json")).unwrap(),
        b"previous metadata"
    );
    assert_eq!(
        fs::read(
            f.root
                .join("work/kernel-build/target/custom-layout/scarlet")
        )
        .unwrap(),
        b"provider artifact"
    );
}

#[test]
fn symbol_processing_can_be_explicitly_disabled() {
    let f = Fixture::new();
    success(
        f.command("build")
            .arg("--cargo")
            .arg(fake_cargo(&f))
            .args(["--symbols", "off"])
            .env("TEST_RECORD", f.root.join("record"))
            .output()
            .unwrap(),
    );
    let info: serde_json::Value =
        serde_json::from_slice(&fs::read(f.root.join("work/kernel.json")).unwrap()).unwrap();
    assert_eq!(info["symbols"]["status"], "disabled");
    assert_eq!(
        fs::read(f.root.join("work/kernel.elf")).unwrap(),
        b"provider artifact"
    );
}
