#![cfg(unix)]
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new(layers: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "scarlet-artifact-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("project")).unwrap();
        fs::create_dir_all(root.join("traps")).unwrap();
        fs::write(root.join("project/data"), "artifact data").unwrap();
        fs::write(
            root.join("project/scarlet.toml"),
            format!(
                r#"
schema_version = 2
[project]
name = "artifacts"
[hooks.post-image]
command = "must-not-run"
[images.rootfs]
format = "newc"
output = "rootfs.cpio"
{layers}
"#
            ),
        )
        .unwrap();
        for name in ["cargo", "git", "curl", "sh", "must-not-run"] {
            let path = root.join("traps").join(name);
            fs::write(&path, "#!/bin/sh\nexit 97\n").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self(root)
    }
    fn command(&self, operation: &str, work: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-scarlet"));
        command
            .arg(operation)
            .arg("--project")
            .arg(self.0.join("project"))
            .arg("--work-dir")
            .arg(self.0.join(work))
            .args(["--target", "aarch64-unknown-none-elf", "--no-fetch"])
            .env("PATH", self.0.join("traps"));
        command
    }
    fn inputs(&self) -> PathBuf {
        self.0.join("inputs.json")
    }
    fn resolve(&self) {
        ok(self
            .command("resolve", "resolution")
            .arg("--output")
            .arg(self.inputs())
            .output()
            .unwrap());
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.0.join("project"), fs::Permissions::from_mode(0o755));
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn ok(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
const COPY: &str = "[[images.rootfs.layers]]\nkind = 'copy'\nsource = 'data'\nto = '/hello'\n";

#[test]
fn readonly_project_composes_without_kernel_cargo_network_or_hooks() {
    let f = Fixture::new(COPY);
    fs::set_permissions(f.0.join("project"), fs::Permissions::from_mode(0o555)).unwrap();
    f.resolve();
    let original = fs::read(f.inputs()).unwrap();
    ok(f.command("compose", "first")
        .arg("--inputs")
        .arg(f.inputs())
        .arg("--frozen")
        .output()
        .unwrap());
    ok(f.command("compose", "second")
        .arg("--inputs")
        .arg(f.inputs())
        .arg("--frozen")
        .output()
        .unwrap());
    assert_eq!(
        fs::read(f.0.join("first/rootfs.cpio")).unwrap(),
        fs::read(f.0.join("second/rootfs.cpio")).unwrap()
    );
    assert_eq!(fs::read(f.inputs()).unwrap(), original);
    assert!(!f.0.join("first/scarlet.lock").exists());
    assert!(!f.0.join("project/.scarlet").exists());
    assert!(!f.0.join("project/.scarlet-operation.lock").exists());
}

#[test]
fn frozen_inputs_reject_content_permission_and_manifest_changes_before_staging() {
    for change in ["content", "mode", "manifest", "missing"] {
        let f = Fixture::new(COPY);
        f.resolve();
        match change {
            "content" => fs::write(f.0.join("project/data"), "changed").unwrap(),
            "mode" => {
                fs::set_permissions(f.0.join("project/data"), fs::Permissions::from_mode(0o755))
                    .unwrap()
            }
            "manifest" => {
                let path = f.0.join("project/scarlet.toml");
                let text = fs::read_to_string(&path).unwrap();
                fs::write(path, text + "\n# changed\n").unwrap();
            }
            _ => {
                let mut inputs: serde_json::Value =
                    serde_json::from_slice(&fs::read(f.inputs()).unwrap()).unwrap();
                let key = inputs["inputs"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .find(|k| k.ends_with("/data"))
                    .unwrap()
                    .clone();
                inputs["inputs"].as_object_mut().unwrap().remove(&key);
                fs::write(f.inputs(), serde_json::to_vec(&inputs).unwrap()).unwrap();
            }
        }
        let out = f
            .command("compose", "build")
            .arg("--inputs")
            .arg(f.inputs())
            .arg("--frozen")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{change}");
        assert!(!f.0.join("build/.scarlet/staging").exists(), "{change}");
    }
}

#[test]
fn external_binding_preserves_uri_and_hash_and_materializes_an_archive() {
    let mut archive = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(7);
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_cksum();
    archive
        .append_data(&mut header, "lib/example.so", &b"library"[..])
        .unwrap();
    let archive = archive.into_inner().unwrap();
    let hash = format!("{:x}", Sha256::digest(&archive));
    let f = Fixture::new(&format!(
        "[[images.rootfs.layers]]\nkind='archive'\nurl='https://example.invalid/libs.tar'\nsha256='{hash}'\nformat='tar'\nto='/'\n"
    ));
    fs::write(f.0.join("libs.tar"), archive).unwrap();
    ok(f.command("resolve", "resolution")
        .arg("--bind")
        .arg(format!(
            "https://example.invalid/libs.tar={}",
            f.0.join("libs.tar").display()
        ))
        .arg("--output")
        .arg(f.inputs())
        .output()
        .unwrap());
    let bindings = fs::read_to_string(f.inputs()).unwrap();
    assert!(bindings.contains("https://example.invalid/libs.tar"));
    ok(f.command("compose", "image")
        .arg("--inputs")
        .arg(f.inputs())
        .arg("--frozen")
        .output()
        .unwrap());
    assert_eq!(
        fs::read(f.0.join("image/.scarlet/staging/rootfs/lib/example.so")).unwrap(),
        b"library"
    );
}

#[test]
fn build_layers_unresolved_urls_and_traversal_fail_before_staging() {
    for layer in [
        "kind='cargo'\nsource='.'\npackage='hello'\nbin='hello'\nto='/hello'",
        "kind='script'\nsource='build.sh'\nto='/hello'",
        "kind='copy'\nsource='https://example.invalid/unresolved'\nto='/hello'",
        "kind='copy'\nsource='data'\nto='/../../escape'",
    ] {
        let f = Fixture::new(&format!("[[images.rootfs.layers]]\n{layer}\n"));
        let output = f.command("compose", "build").output().unwrap();
        assert!(!output.status.success(), "{layer}");
        assert!(!f.0.join("build/.scarlet/staging").exists());
        assert!(!f.0.join("escape").exists());
    }
}

#[test]
fn nested_bundles_and_named_external_artifacts_work_without_fetching() {
    let f = Fixture::new("[[images.rootfs.layers]]\nkind='bundle'\npath='bundle.toml'\n");
    fs::write(
        f.0.join("project/bundle.toml"),
        "[[layers]]\nkind='copy'\nsource='input:hello'\nto='/bin/hello'\n",
    )
    .unwrap();
    ok(f.command("resolve", "resolution")
        .arg("--bind")
        .arg(format!(
            "input:hello={}",
            f.0.join("project/data").display()
        ))
        .arg("--output")
        .arg(f.inputs())
        .output()
        .unwrap());
    ok(f.command("compose", "build")
        .arg("--inputs")
        .arg(f.inputs())
        .arg("--frozen")
        .output()
        .unwrap());
    assert_eq!(
        fs::read(f.0.join("build/.scarlet/staging/rootfs/bin/hello")).unwrap(),
        b"artifact data"
    );
}

#[test]
fn selection_avoids_unrelated_build_layers_and_missing_bundles() {
    let f = Fixture::new(&format!(
        "{COPY}\n[images.unrelated]\nformat='newc'\n[[images.unrelated.layers]]\nkind='bundle'\npath='missing.toml'\n"
    ));
    ok(f.command("compose", "build")
        .args(["--image", "rootfs"])
        .output()
        .unwrap());
    assert!(f.0.join("build/rootfs.cpio").exists());
}

#[test]
fn source_work_overlap_is_rejected_without_creating_directories() {
    let f = Fixture::new(COPY);
    let output = f
        .command("compose", "project/new-directory")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!f.0.join("project/new-directory").exists());
    let output = f.command("compose", "").output().unwrap();
    assert!(!output.status.success());
    assert!(!f.0.join(".scarlet-operation.lock").exists());
}

#[test]
fn git_bundle_is_acquired_once_then_composed_with_no_git_or_network() {
    let f = Fixture::new("");
    let repo = f.0.join("bundle-repo");
    fs::create_dir(&repo).unwrap();
    fs::write(
        repo.join("bundle.toml"),
        "[[layers]]\nkind='copy'\nsource='payload'\nto='/from-git'\n",
    )
    .unwrap();
    fs::write(repo.join("payload"), "git artifact").unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
    }
    let revision = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&repo)
        .output()
        .unwrap();
    let revision = String::from_utf8(revision.stdout)
        .unwrap()
        .trim()
        .to_string();
    let manifest = format!(
        "schema_version=2\n[project]\nname='git-artifact'\n[images.rootfs]\nformat='newc'\noutput='rootfs.cpio'\n[[images.rootfs.layers]]\nkind='bundle'\nsource={{ git={:?}, rev={:?} }}\n",
        repo.to_str().unwrap(),
        revision
    );
    fs::write(f.0.join("project/scarlet.toml"), manifest).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-scarlet"))
        .args(["resolve", "--project"])
        .arg(f.0.join("project"))
        .arg("--work-dir")
        .arg(f.0.join("resolution"))
        .args(["--target", "aarch64-unknown-none-elf", "--output"])
        .arg(f.inputs())
        .output()
        .unwrap();
    ok(output);
    let bindings = fs::read_to_string(f.inputs()).unwrap();
    assert!(bindings.contains(&format!("#rev:{revision}")));
    ok(f.command("compose", "build")
        .arg("--inputs")
        .arg(f.inputs())
        .arg("--frozen")
        .output()
        .unwrap());
    assert_eq!(
        fs::read(f.0.join("build/.scarlet/staging/rootfs/from-git")).unwrap(),
        b"git artifact"
    );
}

#[test]
fn layered_symlinks_cannot_redirect_artifact_placement() {
    let f = Fixture::new(
        "[[images.rootfs.layers]]\nkind='copy'\nsource='tree'\nto='/'\n[[images.rootfs.layers]]\nkind='copy'\nsource='data'\nto='/escape/overwritten'\n",
    );
    fs::create_dir(f.0.join("project/tree")).unwrap();
    fs::create_dir(f.0.join("outside")).unwrap();
    std::os::unix::fs::symlink(f.0.join("outside"), f.0.join("project/tree/escape")).unwrap();
    let output = f.command("compose", "build").output().unwrap();
    assert!(!output.status.success());
    assert!(!f.0.join("outside/overwritten").exists());
}

#[test]
fn externally_fetched_git_tree_binds_by_revision_without_git_metadata() {
    let f = Fixture::new("");
    let tree = f.0.join("store-tree");
    fs::create_dir(&tree).unwrap();
    fs::write(
        tree.join("bundle.toml"),
        "[[layers]]\nkind='copy'\nsource='payload'\nto='/from-store'\n",
    )
    .unwrap();
    fs::write(tree.join("payload"), "store artifact").unwrap();
    let rev = "0123456789abcdef0123456789abcdef01234567";
    fs::write(f.0.join("project/scarlet.toml"), format!("schema_version=2\n[project]\nname='store-git'\n[images.rootfs]\nformat='newc'\noutput='rootfs.cpio'\n[[images.rootfs.layers]]\nkind='bundle'\nsource={{git='https://example.invalid/bundle.git', rev='{rev}'}}\n")).unwrap();
    ok(f.command("resolve", "resolution")
        .arg("--bind")
        .arg(format!(
            "git:https://example.invalid/bundle.git#rev:{rev}={}",
            tree.display()
        ))
        .arg("--output")
        .arg(f.inputs())
        .output()
        .unwrap());
    ok(f.command("compose", "build")
        .arg("--inputs")
        .arg(f.inputs())
        .arg("--frozen")
        .output()
        .unwrap());
    assert_eq!(
        fs::read(f.0.join("build/.scarlet/staging/rootfs/from-store")).unwrap(),
        b"store artifact"
    );
}

#[test]
fn changing_permissions_invalidates_a_previously_generated_image() {
    let f = Fixture::new(COPY);
    fs::set_permissions(f.0.join("project/data"), fs::Permissions::from_mode(0o644)).unwrap();
    ok(f.command("compose", "build").output().unwrap());
    let first = fs::read(f.0.join("build/rootfs.cpio")).unwrap();
    fs::set_permissions(f.0.join("project/data"), fs::Permissions::from_mode(0o755)).unwrap();
    ok(f.command("compose", "build").output().unwrap());
    assert_ne!(first, fs::read(f.0.join("build/rootfs.cpio")).unwrap());
}

#[test]
fn older_plugin_is_rejected_before_any_images_are_generated() {
    let f = Fixture::new(COPY);
    let path = f.0.join("project/scarlet.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(path, text+"\n[images.boot]\nformat='limine-uefi'\noutput='boot.img'\ndeps=['rootfs']\n[[images.boot.layers]]\nkind='image'\nsource='rootfs'\nto='/boot/initramfs'\n").unwrap();
    let plugin = f.0.join("traps/cargo-scarlet-plugin-limine");
    fs::write(&plugin, "#!/bin/sh\nexit 2\n").unwrap();
    fs::set_permissions(plugin, fs::Permissions::from_mode(0o755)).unwrap();
    let output = f
        .command("compose", "build")
        .arg("--kernel-elf")
        .arg(f.0.join("project/data"))
        .arg("--limine-efi")
        .arg(f.0.join("project/data"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("matching plugin"));
    assert!(!f.0.join("build/rootfs.cpio").exists());
    assert!(!f.0.join("build/.scarlet/staging").exists());
}

#[test]
fn frozen_tree_digest_distinguishes_nested_entries_from_siblings() {
    let f = Fixture::new("[[images.rootfs.layers]]\nkind='copy'\nsource='tree'\nto='/'\n");
    fs::create_dir_all(f.0.join("project/tree/dir")).unwrap();
    fs::write(f.0.join("project/tree/dir/child"), "same contents").unwrap();
    f.resolve();
    fs::rename(
        f.0.join("project/tree/dir/child"),
        f.0.join("project/tree/child"),
    )
    .unwrap();
    let output = f
        .command("compose", "build")
        .arg("--inputs")
        .arg(f.inputs())
        .arg("--frozen")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("hash mismatch"));
    assert!(!f.0.join("build/.scarlet/staging").exists());
}
