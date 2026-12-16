//! Kernel features chosen by what an image links.
//!
//! A kernel lists them in its `Cargo.toml`: each feature with the symbols that
//! need it.
//!
//! ```toml
//! [package.metadata.scarlet.link-features]
//! threads = ["start_thread"]
//! ```

use super::*;

/// Feature name to the symbols that need it.
pub(crate) type Rules = BTreeMap<String, Vec<String>>;

/// The rules of the kernel package in `metadata`.
pub(crate) fn rules(metadata: &CargoMetadata, kernel_package: &str) -> Result<Rules, String> {
    metadata
        .packages
        .iter()
        .find(|package| package.name == kernel_package)
        .and_then(|package| package.metadata.get("scarlet")?.get("link-features"))
        .map_or(Ok(Rules::new()), |rules| {
            serde_json::from_value(rules.clone()).map_err(|error| {
                format!(
                    "invalid [package.metadata.scarlet.link-features] in `{kernel_package}`: {error}"
                )
            })
        })
}

/// Each feature that `symbols` need and the kernel was built without, with the
/// first such symbol. A feature the project explicitly disabled stays off.
pub(crate) fn needed(
    metadata: &CargoMetadata,
    kernel_package: &str,
    rules: &Rules,
    disabled: &[String],
    symbols: &BTreeSet<String>,
) -> Vec<(String, String)> {
    let kernels = metadata
        .packages
        .iter()
        .filter(|package| package.name == kernel_package)
        .map(|package| package.id.as_str())
        .collect::<Vec<_>>();
    let enabled = metadata
        .resolve
        .iter()
        .flat_map(|resolve| &resolve.nodes)
        .filter(|node| kernels.contains(&node.id.as_str()))
        .flat_map(|node| &node.features)
        .collect::<BTreeSet<_>>();
    rules
        .iter()
        .filter(|(feature, _)| !enabled.contains(feature) && !disabled.contains(feature))
        .filter_map(|(feature, needing)| {
            let symbol = needing.iter().find(|symbol| symbols.contains(*symbol))?;
            Some((feature.clone(), symbol.clone()))
        })
        .collect()
}

/// Symbols defined in the linked `binary`.
pub(crate) fn linked_symbols(nm: &str, binary: &Path) -> Result<BTreeSet<String>, String> {
    let output = Command::new(nm)
        .arg("--defined-only")
        .arg(binary)
        .output()
        .map_err(|error| format!("failed to run {nm}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "{nm} failed on {}: {}",
            binary.display(),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().nth(2))
        .map(str::to_string)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(features: &[&str], metadata: serde_json::Value) -> CargoMetadata {
        CargoMetadata {
            packages: vec![CargoMetadataPackage {
                id: "kernel".into(),
                name: "scarlet".into(),
                metadata,
            }],
            resolve: Some(CargoResolve {
                nodes: vec![CargoResolveNode {
                    id: "kernel".into(),
                    features: features.iter().map(|name| name.to_string()).collect(),
                }],
            }),
        }
    }

    fn threads() -> serde_json::Value {
        serde_json::json!({ "scarlet": { "link-features": { "threads": ["start", "fork"] } } })
    }

    fn needed_by(features: &[&str], disabled: &[&str], symbols: &[&str]) -> Vec<(String, String)> {
        let metadata = metadata(features, threads());
        let rules = rules(&metadata, "scarlet").unwrap();
        needed(
            &metadata,
            "scarlet",
            &rules,
            &disabled
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>(),
            &symbols.iter().map(|name| name.to_string()).collect(),
        )
    }

    #[test]
    fn a_linked_symbol_needs_its_feature() {
        assert_eq!(
            needed_by(&["other"], &[], &["main", "fork"]),
            [("threads".to_string(), "fork".to_string())]
        );
        assert!(needed_by(&["other"], &[], &["main"]).is_empty());
    }

    #[test]
    fn an_enabled_or_disabled_feature_is_left_alone() {
        assert!(needed_by(&["threads"], &[], &["start"]).is_empty());
        assert!(needed_by(&[], &["threads"], &["start"]).is_empty());
    }

    #[test]
    fn rules_are_optional_and_checked() {
        let none = metadata(&[], serde_json::Value::Null);
        assert!(rules(&none, "scarlet").unwrap().is_empty());
        let wrong = serde_json::json!({ "scarlet": { "link-features": ["threads"] } });
        assert!(rules(&metadata(&[], wrong), "scarlet").is_err());
    }
}
