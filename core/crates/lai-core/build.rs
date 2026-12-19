//! Embeds the checked-in IPC JSON Schemas and examples (`<repo>/schemas/ipc/v1`), the source of
//! truth for `lai-core export-schemas`: writes `$OUT_DIR/embedded_schemas.rs` with one
//! `(relative path, include_str!(..))` entry per file.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn collect(dir: &Path, base: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|e| e.expect("directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect(&path, base, out);
        } else if path.extension().is_some_and(|ext| ext == "json") {
            out.push(path.strip_prefix(base).expect("under base").to_path_buf());
        }
    }
}

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let schema_dir = manifest
        .join("../../../schemas/ipc/v1")
        .canonicalize()
        .expect("schemas/ipc/v1 exists");
    println!("cargo:rerun-if-changed={}", schema_dir.display());
    println!(
        "cargo:rerun-if-changed={}",
        schema_dir.join("examples").display()
    );
    let mut files = Vec::new();
    collect(&schema_dir, &schema_dir, &mut files);
    let mut code = String::from("pub const EMBEDDED_FILES: &[(&str, &str)] = &[\n");
    for relative in &files {
        let absolute = schema_dir.join(relative);
        println!("cargo:rerun-if-changed={}", absolute.display());
        let name = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        writeln!(
            code,
            "    ({name:?}, include_str!({:?})),",
            absolute.display().to_string()
        )
        .expect("write");
    }
    code.push_str("];\n");
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("out dir")).join("embedded_schemas.rs");
    std::fs::write(out, code).expect("write embedded_schemas.rs");
}
