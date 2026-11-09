//! Deprecated userspace build adapter. Composition consumes its artifacts.

use super::*;
use std::io::{BufRead, BufReader};

pub(crate) fn build(
    pkg: &ResolvedPackage,
    project: &Path,
    target: &str,
    profile: &str,
) -> Result<PathBuf, String> {
    let source = package_build_root(pkg)?;
    let artifact_name = cargo_artifact_name(pkg)?;
    eprintln!(
        "cargo-scarlet: warning: Cargo build layer for {} -> {} is deprecated; build it externally and use a copy layer (using host Cargo)",
        source.display(),
        pkg.to
    );
    let mut command = Command::new("cargo");
    if let Some(config) = userspace_cargo_config(project)? {
        command.arg("--config").arg(config);
    }
    command
        .arg("build")
        .arg("--message-format=json-render-diagnostics")
        .arg("--manifest-path")
        .arg(source.join("Cargo.toml"))
        .arg("--target")
        .arg(userspace_target_triple(target));
    if profile == "release" {
        command.arg("--release");
    }
    if let Some(package) = &pkg.package_name {
        command.arg("--package").arg(package);
    }
    if let Some(bin) = &pkg.bin {
        command.arg("--bin").arg(bin);
    } else if pkg.lib.is_some() {
        command.arg("--lib");
    }
    if pkg.default_features == Some(false) {
        command.arg("--no-default-features");
    }
    if !pkg.features.is_empty() {
        command.arg("--features").arg(pkg.features.join(","));
    }
    // Inherit Cargo/Rust environment and config. Never infer an output directory.
    command
        .current_dir(&source)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = command
        .spawn()
        .map_err(|e| format!("failed to run host cargo: {e}"))?;
    let mut artifacts = BTreeSet::new();
    let mut read_error = None;
    for line in BufReader::new(child.stdout.take().expect("piped Cargo stdout")).lines() {
        match line {
            Ok(line) => {
                let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                    eprintln!("{line}");
                    continue;
                };
                if let Some(rendered) = message["message"]["rendered"].as_str() {
                    eprint!("{rendered}");
                }
                if let Some(path) = selected_artifact(&message, pkg, &source, &artifact_name) {
                    artifacts.insert(path);
                }
            }
            Err(error) => {
                read_error = Some(error);
                break;
            }
        }
    }
    if read_error.is_some() {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|e| format!("failed to wait for host cargo: {e}"))?;
    if let Some(error) = read_error {
        return Err(format!("failed to read host Cargo artifacts: {error}"));
    }
    if !status.success() {
        return Err(format!("host cargo build failed with status {status}"));
    }
    if artifacts.len() != 1 {
        return Err(format!(
            "host Cargo reported {} matching artifacts for {artifact_name}; specify package and bin/lib explicitly",
            artifacts.len()
        ));
    }
    let artifact = artifacts.into_iter().next().unwrap();
    if !artifact.is_file() {
        return Err(format!(
            "host Cargo artifact not found: {}",
            artifact.display()
        ));
    }
    Ok(artifact)
}

fn package_name(id: &str) -> Option<&str> {
    // Cargo supports both historical and URL-style package IDs.
    if let Some((_, fragment)) = id.rsplit_once('#') {
        fragment
            .split_once('@')
            .map(|(name, _)| name)
            .or_else(|| id.split_once('#')?.0.rsplit('/').next())
    } else {
        id.split_whitespace().next()
    }
}

fn selected_artifact(
    message: &serde_json::Value,
    pkg: &ResolvedPackage,
    source: &Path,
    artifact_name: &str,
) -> Option<PathBuf> {
    if message["reason"] != "compiler-artifact" || message["profile"]["test"] == true {
        return None;
    }
    if let Some(package) = pkg.package_name.as_deref() {
        if package_name(message["package_id"].as_str()?)? != package {
            return None;
        }
    } else {
        let manifest = Path::new(message["manifest_path"].as_str()?);
        if fs::canonicalize(manifest).ok()? != fs::canonicalize(source.join("Cargo.toml")).ok()? {
            return None;
        }
    }
    let target = message["target"]["name"].as_str()?;
    if let Some(lib) = pkg.lib.as_deref() {
        if target != lib {
            return None;
        }
        message["filenames"]
            .as_array()?
            .iter()
            .filter_map(|v| v.as_str())
            .map(PathBuf::from)
            .find(|path| path.file_name().is_some_and(|name| name == artifact_name))
    } else {
        if target
            != pkg
                .bin
                .as_deref()
                .or(pkg.package_name.as_deref())
                .unwrap_or("user-bin")
        {
            return None;
        }
        message["executable"].as_str().map(PathBuf::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_package_id_formats() {
        assert_eq!(package_name("path+file:///src#hello@0.1.0"), Some("hello"));
        assert_eq!(
            package_name("registry+https://example/hello#0.1.0"),
            Some("hello")
        );
        assert_eq!(
            package_name("hello 0.1.0 (path+file:///src)"),
            Some("hello")
        );
    }
}
