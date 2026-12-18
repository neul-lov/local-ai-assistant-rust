//! Every checked-in IPC example must deserialize into the right direction's envelope and
//! re-serialize to the identical JSON value (mirrors the Python `test_schema_export`).

use std::fs;
use std::path::PathBuf;

use lai_contracts::ipc::{response_type_for_request, ClientEnvelope, ServerEnvelope};
use serde_json::Value;

fn examples_dir() -> PathBuf {
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../schemas/ipc/v1/examples"
    ))
}

#[test]
fn every_example_round_trips() {
    let mut entries: Vec<PathBuf> = fs::read_dir(examples_dir())
        .expect("examples directory")
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    entries.sort();
    assert!(!entries.is_empty(), "no examples found");

    let (mut clients, mut servers) = (0, 0);
    let mut failures = Vec::new();
    for path in &entries {
        let stem = path.file_stem().unwrap().to_str().unwrap().to_string();
        let original: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        let result = if response_type_for_request(&stem).is_some() {
            clients += 1;
            serde_json::from_value::<ClientEnvelope>(original.clone())
                .map(|env| (env.message_type(), serde_json::to_value(&env).unwrap()))
        } else {
            servers += 1;
            serde_json::from_value::<ServerEnvelope>(original.clone())
                .map(|env| (env.message_type(), serde_json::to_value(&env).unwrap()))
        };
        match result {
            Err(err) => failures.push(format!("{stem}: does not deserialize: {err}")),
            Ok((message_type, _)) if message_type != stem => {
                failures.push(format!("{stem}: decoded as {message_type}"))
            }
            Ok((_, again)) if again != original => failures.push(format!(
                "{stem}: round trip differs\n  original: {original}\n  again:    {again}"
            )),
            Ok(_) => {}
        }
    }
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert!(
        clients > 0 && servers > 0,
        "clients={clients} servers={servers}"
    );
}
