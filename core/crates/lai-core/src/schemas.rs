//! `lai-core export-schemas`: the IPC JSON Schemas and canonical examples.
//!
//! The Python core generated these files from its Pydantic models (`bootstrap/schema_export.py`)
//! and its tests checked the committed copies for drift. Generating the exact same JSON Schema
//! documents from Rust types is impractical, so here the checked-in files under
//! `<repo>/schemas/ipc/v1` are the source of truth: they are embedded into the binary at build time
//! (see `build.rs`), `export` writes them out, and `check` proves that the files on disk equal the
//! embedded ones and that the Rust contract types agree with them (every message type has a
//! schema entry and an example, every example validates against the schema, decodes into the Rust
//! envelope of its direction and re-serializes to the identical JSON).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use lai_contracts::errors::ErrorCode;
use lai_contracts::ipc::{
    response_type_for_request, ClientMessage, ServerMessage, RESPONSE_TYPE_FOR_REQUEST,
};
use lai_infra_ipc::codec::{IpcCodec, CLIENT_SCHEMA_FILE, SERVER_SCHEMA_FILE};
use serde_json::Value;

include!(concat!(env!("OUT_DIR"), "/embedded_schemas.rs"));

pub const ERROR_CODES_FILE: &str = "error_codes.schema.json";

/// Where `--check` looks when no `--out` is given: the checkout this binary was built from.
pub fn default_schema_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../schemas/ipc/v1")
}

fn embedded(name: &str) -> &'static str {
    EMBEDDED_FILES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, content)| *content)
        .unwrap_or_else(|| panic!("{name} is not embedded"))
}

/// `(example name, file content)` of every embedded example, sorted by name.
pub fn examples() -> Vec<(&'static str, &'static str)> {
    EMBEDDED_FILES
        .iter()
        .filter_map(|(name, content)| {
            let stem = name.strip_prefix("examples/")?.strip_suffix(".json")?;
            Some((stem, *content))
        })
        .collect()
}

/// Write every embedded file under `out_dir`; returns the written paths (Python `export`).
pub fn export(out_dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut written = Vec::with_capacity(EMBEDDED_FILES.len());
    for (relative, content) in EMBEDDED_FILES {
        let path = out_dir.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, content)?;
        written.push(path);
    }
    Ok(written)
}

fn json_files(dir: &Path, base: &Path, out: &mut BTreeSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            json_files(&path, base, out);
        } else if path.extension().is_some_and(|e| e == "json") {
            if let Ok(rel) = path.strip_prefix(base) {
                let parts: Vec<String> = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                out.insert(parts.join("/"));
            }
        }
    }
}

fn mapping_keys(schema: &str) -> Result<BTreeSet<String>, String> {
    let doc: Value = serde_json::from_str(schema).map_err(|e| e.to_string())?;
    let mapping = doc
        .pointer("/discriminator/mapping")
        .and_then(Value::as_object)
        .ok_or("discriminator mapping missing")?;
    Ok(mapping.keys().cloned().collect())
}

/// Problems with the embedded files themselves (independent of any directory).
pub fn check_embedded() -> Vec<String> {
    let mut problems = Vec::new();
    // Every message type of the Rust contracts has a schema entry, and nothing else does.
    for (file, types) in [
        (CLIENT_SCHEMA_FILE, ClientMessage::TYPES),
        (SERVER_SCHEMA_FILE, ServerMessage::TYPES),
    ] {
        match mapping_keys(embedded(file)) {
            Err(e) => problems.push(format!("{file}: {e}")),
            Ok(keys) => {
                let rust: BTreeSet<String> = types.iter().map(|t| t.to_string()).collect();
                for missing in rust.difference(&keys) {
                    problems.push(format!("{file}: no schema for message type {missing}"));
                }
                for extra in keys.difference(&rust) {
                    problems.push(format!("{file}: schema for unknown message type {extra}"));
                }
            }
        }
    }
    // The error code enum lists every code, in declaration order.
    match serde_json::from_str::<Value>(embedded(ERROR_CODES_FILE)) {
        Err(e) => problems.push(format!("{ERROR_CODES_FILE}: {e}")),
        Ok(doc) => {
            let listed: Vec<&str> = doc
                .get("enum")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let rust: Vec<&str> = ErrorCode::ALL.iter().map(|c| c.as_str()).collect();
            if listed != rust {
                problems.push(format!(
                    "{ERROR_CODES_FILE}: enum differs from ErrorCode ({listed:?} != {rust:?})"
                ));
            }
        }
    }
    // Every message type has an example (Python test_every_message_type_has_an_example).
    let names: BTreeSet<&str> = examples().iter().map(|(n, _)| *n).collect();
    let mut wanted: BTreeSet<&str> = BTreeSet::new();
    for (request, response) in RESPONSE_TYPE_FOR_REQUEST {
        wanted.insert(request);
        wanted.insert(response);
    }
    wanted.insert("error");
    for missing in wanted.difference(&names) {
        problems.push(format!("examples/{missing}.json: missing"));
    }
    // Every example validates against the schema, decodes into the Rust envelope of its direction
    // and re-serializes to the identical JSON (Python test_examples_validate).
    let codec =
        match IpcCodec::from_schemas(embedded(CLIENT_SCHEMA_FILE), embedded(SERVER_SCHEMA_FILE))
            .and_then(|codec| codec.warm_up().map(|()| codec))
        {
            Ok(codec) => codec,
            Err(e) => {
                problems.push(format!("schemas do not compile: {e} {:?}", e.details));
                return problems;
            }
        };
    for (name, content) in examples() {
        let original: Value = match serde_json::from_str(content) {
            Ok(v) => v,
            Err(e) => {
                problems.push(format!("examples/{name}.json: invalid JSON: {e}"));
                continue;
            }
        };
        let decoded = if response_type_for_request(name).is_some() {
            codec
                .decode_client_message(content.as_bytes())
                .map(|env| (env.message_type(), serde_json::to_value(&env)))
        } else {
            codec
                .decode_server_message(content.as_bytes())
                .map(|env| (env.message_type(), serde_json::to_value(&env)))
        };
        match decoded {
            Err(e) => problems.push(format!(
                "examples/{name}.json: does not validate: {e} {:?}",
                e.details
            )),
            Ok((message_type, _)) if message_type != name => {
                problems.push(format!("examples/{name}.json: decodes as {message_type}"))
            }
            Ok((_, Err(e))) => {
                problems.push(format!("examples/{name}.json: does not serialize: {e}"))
            }
            Ok((_, Ok(again))) if again != original => {
                problems.push(format!("examples/{name}.json: round trip differs: {again}"))
            }
            Ok(_) => {}
        }
    }
    problems
}

/// Problems found by `export-schemas --check` against `dir`: files that differ from the embedded
/// copies, are missing or are extra, plus [`check_embedded`].
pub fn check(dir: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    for (relative, content) in EMBEDDED_FILES {
        let path = dir.join(relative);
        match std::fs::read_to_string(&path) {
            Ok(on_disk) if on_disk == *content => {}
            Ok(_) => problems.push(format!(
                "{relative}: differs from the copy built into this binary (rebuild lai-core)"
            )),
            Err(_) => problems.push(format!("{relative}: missing")),
        }
    }
    let mut on_disk = BTreeSet::new();
    json_files(dir, dir, &mut on_disk);
    let known: BTreeSet<String> = EMBEDDED_FILES.iter().map(|(n, _)| n.to_string()).collect();
    for extra in on_disk.difference(&known) {
        problems.push(format!(
            "{extra}: not built into this binary (rebuild lai-core)"
        ));
    }
    problems.extend(check_embedded());
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_schemas_are_up_to_date() {
        let problems = check(&default_schema_dir());
        assert!(problems.is_empty(), "{problems:#?}");
    }

    #[test]
    fn every_message_type_has_an_example() {
        let names: BTreeSet<&str> = examples().iter().map(|(n, _)| *n).collect();
        for ty in ClientMessage::TYPES.iter().chain(ServerMessage::TYPES) {
            assert!(names.contains(ty), "no example for {ty}");
        }
    }

    #[test]
    fn export_writes_identical_files() {
        let dir = tempfile::tempdir().unwrap();
        let written = export(dir.path()).unwrap();
        assert_eq!(written.len(), EMBEDDED_FILES.len());
        assert!(check(dir.path()).is_empty());
        std::fs::write(dir.path().join("examples/system.ping.json"), "{}").unwrap();
        std::fs::write(dir.path().join("examples/stale.json"), "{}").unwrap();
        let problems = check(dir.path());
        assert_eq!(problems.len(), 2, "{problems:#?}");
    }
}
