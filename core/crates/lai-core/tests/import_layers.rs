//! Enforces the crate layering of `core/CONVENTIONS.md` (port of Python
//! `tests/unit/test_import_layers.py`): every crate under `core/crates` is in the table, depends
//! only on the workspace crates its row allows (normal, build and target-specific dependencies;
//! dev-dependencies are test-only), and the workspace dependency graph has no cycles.
//!
//! The table itself is read from CONVENTIONS.md, so the document and the manifests cannot drift.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn core_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// crate -> the workspace crates it may depend on (`None`: everything, the composition root).
type Rules = BTreeMap<String, Option<BTreeSet<String>>>;

/// The "Crates and layer rules" table: `| python package | `crate` | may depend on |`.
fn parse_rules(conventions: &str) -> Rules {
    let mut rules = Rules::new();
    for line in conventions.lines() {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        if cells.len() < 5 {
            continue;
        }
        // "`lai-core` (binary)": the first code span names the crate
        let Some(name) = cells[2].strip_prefix('`').and_then(|c| c.split('`').next()) else {
            continue;
        };
        let allowed = cells[3];
        let entry = if allowed.starts_with("everything") {
            None
        } else if allowed.starts_with("nothing") {
            Some(BTreeSet::new())
        } else {
            Some(
                allowed
                    .trim_end_matches(" only")
                    .split(',')
                    .map(|dep| {
                        let dep = dep.trim().trim_end_matches(" only");
                        if dep.starts_with("lai-") {
                            dep.to_string()
                        } else {
                            format!("lai-{dep}") // "contracts" -> "lai-contracts"
                        }
                    })
                    .collect(),
            )
        };
        assert!(
            rules.insert(name.to_string(), entry).is_none(),
            "{name} is listed twice"
        );
    }
    rules
}

/// Workspace crates a manifest depends on outside its dev-dependencies (`package = ` renames
/// resolved).
fn workspace_deps(manifest: &str) -> BTreeSet<String> {
    let doc: toml::Table = manifest.parse().expect("valid Cargo.toml");
    let mut tables: Vec<&toml::Table> = Vec::new();
    for key in ["dependencies", "build-dependencies"] {
        if let Some(t) = doc.get(key).and_then(toml::Value::as_table) {
            tables.push(t);
        }
    }
    if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) {
        for target in targets.values().filter_map(toml::Value::as_table) {
            for key in ["dependencies", "build-dependencies"] {
                if let Some(t) = target.get(key).and_then(toml::Value::as_table) {
                    tables.push(t);
                }
            }
        }
    }
    tables
        .into_iter()
        .flat_map(|t| t.iter())
        .map(|(key, spec)| {
            spec.get("package")
                .and_then(toml::Value::as_str)
                .unwrap_or(key)
                .to_string()
        })
        .filter(|name| name.starts_with("lai-"))
        .collect()
}

fn crate_manifests() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(core_dir().join("crates")).unwrap() {
        let dir = entry.unwrap().path();
        let manifest = dir.join("Cargo.toml");
        if !manifest.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&manifest).unwrap();
        let doc: toml::Table = text.parse().unwrap();
        let name = doc["package"]["name"].as_str().unwrap().to_string();
        out.insert(name, text);
    }
    out
}

fn violations(rules: &Rules, manifests: &BTreeMap<String, String>) -> Vec<String> {
    let mut found = Vec::new();
    for (name, manifest) in manifests {
        let Some(allowed) = rules.get(name) else {
            found.push(format!("{name} is not in the CONVENTIONS.md table"));
            continue;
        };
        for dep in workspace_deps(manifest) {
            if !rules.contains_key(&dep) {
                found.push(format!("{name} -> {dep} (unknown crate)"));
            } else if allowed.as_ref().is_some_and(|a| !a.contains(&dep)) {
                found.push(format!("{name} -> {dep} (not allowed)"));
            }
        }
    }
    found
}

fn rules() -> Rules {
    parse_rules(&std::fs::read_to_string(core_dir().join("CONVENTIONS.md")).unwrap())
}

#[test]
fn every_crate_belongs_to_a_layer() {
    let rules = rules();
    let manifests = crate_manifests();
    let crates: BTreeSet<&String> = manifests.keys().collect();
    let listed: BTreeSet<&String> = rules.keys().collect();
    assert_eq!(
        crates, listed,
        "crates/ and the CONVENTIONS.md table differ"
    );
    // and every crate is a workspace member
    let workspace: toml::Table = std::fs::read_to_string(core_dir().join("Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let members: BTreeSet<String> = workspace["workspace"]["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            m.as_str()
                .unwrap()
                .trim_start_matches("crates/")
                .to_string()
        })
        .collect();
    for name in manifests.keys() {
        assert!(members.contains(name), "{name} is not a workspace member");
    }
}

#[test]
fn contracts_depend_on_nothing_in_the_workspace() {
    let manifests = crate_manifests();
    assert_eq!(workspace_deps(&manifests["lai-contracts"]), BTreeSet::new());
    assert_eq!(rules()["lai-contracts"], Some(BTreeSet::new()));
}

#[test]
fn layer_dependency_rules() {
    let found = violations(&rules(), &crate_manifests());
    assert!(found.is_empty(), "layer violations:\n{}", found.join("\n"));
}

#[test]
fn no_dependency_cycles() {
    let graph: BTreeMap<String, BTreeSet<String>> = crate_manifests()
        .iter()
        .map(|(name, manifest)| (name.clone(), workspace_deps(manifest)))
        .collect();
    // Kahn: repeatedly remove crates whose dependencies are all removed.
    let mut remaining = graph.clone();
    loop {
        let ready: Vec<String> = remaining
            .iter()
            .filter(|(_, deps)| deps.iter().all(|d| !remaining.contains_key(d)))
            .map(|(name, _)| name.clone())
            .collect();
        if ready.is_empty() {
            break;
        }
        for name in ready {
            remaining.remove(&name);
        }
    }
    assert!(
        remaining.is_empty(),
        "dependency cycle among {:?}",
        remaining.keys()
    );
}

#[test]
fn checker_detects_a_violation() {
    // Guard against a vacuous checker: synthetic manifests breaking the rules are flagged.
    let rules = rules();
    assert_eq!(
        rules["lai-application"],
        Some(BTreeSet::from(["lai-contracts".to_string()]))
    );
    assert_eq!(rules["lai-core"], None);
    let bad = BTreeMap::from([
        (
            "lai-contracts".to_string(),
            "[package]\nname = \"lai-contracts\"\n[dependencies]\nlai-platform.workspace = true\n"
                .to_string(),
        ),
        (
            "lai-application".to_string(),
            "[package]\nname = \"lai-application\"\n[target.'cfg(unix)'.dependencies]\n\
             infra = { package = \"lai-infra-db\", path = \"../lai-infra-db\" }\n"
                .to_string(),
        ),
        (
            "lai-agent".to_string(),
            "[package]\nname = \"lai-agent\"\n[dev-dependencies]\nlai-infra-db.workspace = true\n"
                .to_string(),
        ),
    ]);
    assert_eq!(
        violations(&rules, &bad),
        [
            "lai-application -> lai-infra-db (not allowed)",
            "lai-contracts -> lai-platform (not allowed)",
        ]
    );
}
