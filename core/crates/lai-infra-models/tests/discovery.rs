//! GGUF metadata reader and model discovery, against real files written by the test helpers
//! (port of `tests/unit/test_model_discovery.py`).

mod common;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::{build_gguf_llama, build_gguf_with, build_mlx_llama, TinyDims, GGUF_VOCAB};
use lai_contracts::components::model_runtime::{
    ModelCatalog, ModelFamily, ModelFormat, ModelSource,
};
use lai_contracts::errors::{ErrorKind, LaiError, LaiResult};
use lai_infra_models::discovery::{
    catalog_entries, describe_gguf, describe_mlx_dir, detect_family, model_id_for, scan,
    CustomModelRegistry, FilesystemModelCatalog,
};
use lai_infra_models::gguf_reader::read_gguf_header;
use tempfile::TempDir;

fn models() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("models");
    build_gguf_llama(&root.join("tiny.gguf"));
    build_mlx_llama(&root.join("tiny-mlx"), TinyDims::default());
    (tmp, root)
}

fn size(path: &Path) -> i64 {
    fs::metadata(path).unwrap().len() as i64
}

#[test]
fn reads_gguf_header() {
    let (_tmp, models) = models();
    let header = read_gguf_header(&models.join("tiny.gguf")).unwrap();
    assert_eq!(header.version, 3);
    assert_eq!(header.get_str("general.architecture"), Some("llama"));
    assert_eq!(
        header.get_int("llama.block_count"),
        Some(TinyDims::default().layers as i64)
    );
    assert_eq!(
        header.array_length("tokenizer.ggml.tokens"),
        Some(3 + 256 + 53)
    );
    assert_eq!(GGUF_VOCAB, 3 + 256 + 53);
}

#[test]
fn rejects_non_gguf_and_truncated_headers() {
    let (tmp, models) = models();
    let bad = tmp.path().join("bad.gguf");
    let mut bytes = b"NOPE".to_vec();
    bytes.extend([0u8; 32]);
    fs::write(&bad, bytes).unwrap();
    assert!(read_gguf_header(&bad).unwrap_err().is_format());

    let cut = tmp.path().join("cut.gguf");
    fs::write(&cut, &fs::read(models.join("tiny.gguf")).unwrap()[..40]).unwrap();
    assert!(read_gguf_header(&cut).unwrap_err().is_format());

    let huge = tmp.path().join("huge.gguf"); // absurd metadata count must not allocate
    let mut bytes = b"GGUF".to_vec();
    bytes.extend(3u32.to_le_bytes());
    bytes.extend(1u64.to_le_bytes());
    bytes.extend((1u64 << 62).to_le_bytes());
    fs::write(&huge, bytes).unwrap();
    assert!(read_gguf_header(&huge).unwrap_err().is_format());
}

#[test]
fn describes_gguf_and_mlx() {
    let (_tmp, models) = models();
    let gguf = describe_gguf(&models.join("tiny.gguf"), ModelSource::Managed)
        .unwrap()
        .unwrap();
    assert_eq!(gguf.format, ModelFormat::Gguf);
    assert!(gguf.available);
    assert_eq!(gguf.size_bytes, size(&models.join("tiny.gguf")));
    let arch = gguf.architecture.as_ref().unwrap();
    assert_eq!(arch.kv_heads, TinyDims::default().kv_heads as i64);
    assert_eq!(arch.vocab_size, GGUF_VOCAB as i64);
    assert_eq!(arch.key_dim, 16);
    assert_eq!(gguf.quantization.as_deref(), Some("F32"));
    assert_eq!(gguf.display_name, "tiny-llama-test (F32)");
    let mlx = describe_mlx_dir(&models.join("tiny-mlx"), ModelSource::Managed).unwrap();
    assert_eq!(mlx.format, ModelFormat::Mlx);
    assert!(mlx.available);
    assert_eq!(
        mlx.architecture.as_ref().unwrap().layers,
        TinyDims::default().layers as i64
    );
    assert_eq!(
        gguf.id,
        model_id_for(&models.join("tiny.gguf"), ModelFormat::Gguf)
    );
    assert_ne!(gguf.id, mlx.id);
    assert!(gguf.id.starts_with("gguf-") && gguf.id.len() == 5 + 16);
}

#[test]
fn skips_projectors_and_later_shards() {
    let (tmp, models) = models();
    let dir = tmp.path().join("shards");
    fs::create_dir_all(&dir).unwrap();
    fs::copy(models.join("tiny.gguf"), dir.join("m-00001-of-00002.gguf")).unwrap();
    fs::copy(models.join("tiny.gguf"), dir.join("m-00002-of-00002.gguf")).unwrap();
    let first = describe_gguf(&dir.join("m-00001-of-00002.gguf"), ModelSource::Managed)
        .unwrap()
        .unwrap();
    assert!(first.available);
    assert_eq!(first.size_bytes, 2 * size(&models.join("tiny.gguf")));
    assert!(
        describe_gguf(&dir.join("m-00002-of-00002.gguf"), ModelSource::Managed)
            .unwrap()
            .is_none()
    );
    fs::remove_file(dir.join("m-00002-of-00002.gguf")).unwrap();
    let partial = describe_gguf(&dir.join("m-00001-of-00002.gguf"), ModelSource::Managed)
        .unwrap()
        .unwrap();
    assert!(!partial.available);
    assert!(partial.note.unwrap_or_default().contains("missing shards"));

    let projector = build_gguf_with(
        &dir.join("mmproj.gguf"),
        TinyDims::default(),
        &[("general.type", "mmproj")],
    );
    assert!(describe_gguf(&projector, ModelSource::Managed)
        .unwrap()
        .is_none());
}

#[test]
fn scan_finds_models_and_ignores_junk() {
    let (tmp, models) = models();
    let m = tmp.path().join("m");
    fs::create_dir_all(m.join("tiny-mlx")).unwrap();
    fs::copy(models.join("tiny.gguf"), m.join("tiny.gguf")).unwrap();
    for entry in fs::read_dir(models.join("tiny-mlx")).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), m.join("tiny-mlx").join(entry.file_name())).unwrap();
    }
    fs::write(m.join("notes.txt"), "x").unwrap();
    fs::create_dir_all(m.join("broken-dir")).unwrap();
    fs::write(m.join("broken-dir/config.json"), r#"{"model_type": "x"}"#).unwrap();
    fs::write(m.join("broken-dir/w.safetensors"), [0u8]).unwrap();
    fs::create_dir_all(m.join(".hidden")).unwrap();
    build_gguf_llama(&m.join(".hidden/secret.gguf"));
    let found = scan(&[(m.clone(), ModelSource::Managed)]);
    let mut names: Vec<String> = found
        .iter()
        .map(|d| {
            Path::new(d.path.as_deref().unwrap_or(""))
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    assert_eq!(names, ["tiny-mlx", "tiny.gguf"]);
    // the same root twice yields each model once
    assert_eq!(
        scan(&[
            (m.clone(), ModelSource::Managed),
            (m, ModelSource::SearchPath)
        ])
        .len(),
        2
    );
}

#[test]
fn family_detection() {
    assert_eq!(
        detect_family(&[Some("qwen3_5"), Some("Qwen3.5-9B-MLX-4bit")]),
        ModelFamily::Qwen35_9b
    );
    assert_eq!(
        detect_family(&[Some("gemma4"), Some("gemma-4-12b-it-Q5_K_M.gguf")]),
        ModelFamily::Gemma4_12b
    );
    assert_eq!(
        detect_family(&[Some("qwen3"), Some("Qwen3-19B")]),
        ModelFamily::Other
    );
    assert_eq!(
        detect_family(&[Some("llama"), Some("tiny")]),
        ModelFamily::Other
    );
    assert_eq!(
        detect_family(&[Some("qwen3.5"), Some("19b")]),
        ModelFamily::Other
    );
}

#[test]
fn catalog_marks_targets_missing_until_present() {
    let entries = catalog_entries(&[]);
    let families: Vec<ModelFamily> = entries.iter().map(|e| e.family).collect();
    assert_eq!(families, [ModelFamily::Qwen35_9b, ModelFamily::Gemma4_12b]);
    assert!(entries.iter().all(|e| !e.available && e.path.is_none()));

    let (_tmp, models) = models();
    let mut present = describe_gguf(&models.join("tiny.gguf"), ModelSource::Managed)
        .unwrap()
        .unwrap();
    present.family = ModelFamily::Gemma4_12b;
    let entries = catalog_entries(&[present]);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].family, ModelFamily::Qwen35_9b);
}

// ------------------------------------------------------------------ FilesystemModelCatalog

#[derive(Default)]
struct MemoryRegistry {
    rows: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl CustomModelRegistry for MemoryRegistry {
    async fn add(
        &self,
        model_id: &str,
        path: &str,
        _format: ModelFormat,
        _actor: &str,
    ) -> LaiResult<()> {
        let mut rows = self.rows.lock().unwrap();
        if rows.iter().any(|(id, _)| id == model_id) {
            return Ok(());
        }
        if rows.iter().any(|(_, p)| p == path) {
            return Err(LaiError::conflict("path is already registered").detail("path", path));
        }
        rows.push((model_id.into(), path.into()));
        Ok(())
    }

    async fn remove(&self, model_id: &str) -> LaiResult<bool> {
        let mut rows = self.rows.lock().unwrap();
        let before = rows.len();
        rows.retain(|(id, _)| id != model_id);
        Ok(rows.len() != before)
    }

    async fn paths(&self) -> LaiResult<Vec<String>> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .map(|(_, p)| p.clone())
            .collect())
    }
}

#[tokio::test]
async fn catalog_discovers_registers_and_describes() {
    let (tmp, models) = models();
    let external = build_gguf_llama(&tmp.path().join("external/ext.gguf"));
    let registry = Arc::new(MemoryRegistry::default());
    let catalog = FilesystemModelCatalog::new(
        models.clone(),
        vec![tmp.path().join("nowhere")],
        registry.clone(),
    );

    let listing = catalog.discover().await.unwrap();
    let sources: HashMap<ModelSource, usize> = listing.iter().fold(HashMap::new(), |mut acc, m| {
        *acc.entry(m.source).or_default() += 1;
        acc
    });
    assert_eq!(sources[&ModelSource::Managed], 2);
    assert_eq!(sources[&ModelSource::Catalog], 2);

    let described = catalog
        .describe_path(external.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(described.source, ModelSource::Custom);
    catalog
        .register_custom(described.clone(), "test")
        .await
        .unwrap();
    let listing = catalog.discover().await.unwrap();
    assert!(listing
        .iter()
        .any(|m| m.id == described.id && m.source == ModelSource::Custom));
    assert!(catalog.unregister_custom(&described.id).await.unwrap());
    assert!(!catalog.unregister_custom(&described.id).await.unwrap());

    let relative = catalog.describe_path("models/tiny.gguf").await.unwrap_err();
    assert!(relative.is(ErrorKind::Protocol));
    assert_eq!(relative.message, "model path must be absolute");
    let missing = catalog
        .describe_path(tmp.path().join("missing.gguf").to_str().unwrap())
        .await
        .unwrap_err();
    assert!(missing.is(ErrorKind::NotFound));
    let txt = tmp.path().join("notes.txt");
    fs::write(&txt, "x").unwrap();
    let not_model = catalog
        .describe_path(txt.to_str().unwrap())
        .await
        .unwrap_err();
    assert_eq!(
        not_model.message,
        "not a GGUF model file or MLX model directory"
    );
    let cut = tmp.path().join("cut.gguf");
    fs::write(&cut, &fs::read(models.join("tiny.gguf")).unwrap()[..40]).unwrap();
    let broken = catalog
        .describe_path(cut.to_str().unwrap())
        .await
        .unwrap_err();
    assert_eq!(broken.message, "not a loadable model");
    assert_eq!(
        broken.details["error"],
        "unexpected end of file in GGUF header"
    );

    let mut no_path = described;
    no_path.path = None;
    let err = catalog.register_custom(no_path, "test").await.unwrap_err();
    assert_eq!(err.message, "descriptor has no path");
}
