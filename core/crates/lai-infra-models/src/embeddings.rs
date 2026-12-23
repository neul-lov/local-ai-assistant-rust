//! Phase 8.5: embedding models under `<models>/embeddings/` (GGUF only: they run in the llama.cpp
//! engine worker's embedding mode).

use std::fs;
use std::path::Path;

use lai_contracts::components::embeddings::EmbeddingModelInfo;

use crate::gguf_reader::{read_gguf_header, GgufHeader};

/// Architectures that only make sense as encoders.
const ENCODER_ARCHITECTURES: [&str; 5] = [
    "bert",
    "nomic-bert",
    "jina-bert-v2",
    "xlm-roberta",
    "t5encoder",
];

fn pooling_name(value: i64) -> Option<String> {
    match value {
        1 => Some("mean".into()),
        2 => Some("cls".into()),
        3 => Some("last".into()),
        4 => Some("rank".into()),
        _ => None,
    }
}

/// An encoder architecture or a GGUF that declares a pooling type (sentence-embedding model).
pub fn is_embedding_model(header: &GgufHeader) -> bool {
    let Some(arch) = header.get_str("general.architecture") else {
        return false;
    };
    ENCODER_ARCHITECTURES.contains(&arch)
        || header
            .get_int(&format!("{arch}.pooling_type"))
            .is_some_and(|p| p > 0)
}

/// Describe one GGUF file as an embedding model (`None` when it is unreadable or incomplete).
pub fn describe_embedding_gguf(path: &Path) -> Option<EmbeddingModelInfo> {
    let header = read_gguf_header(path).ok()?;
    let arch = header.get_str("general.architecture")?.to_string();
    let dimensions = header.get_int(&format!("{arch}.embedding_length"))?;
    if dimensions <= 0 {
        return None;
    }
    let context_length = header
        .get_int(&format!("{arch}.context_length"))
        .filter(|n| *n > 0)
        .unwrap_or(512);
    let stem = path.file_stem()?.to_string_lossy().to_lowercase();
    Some(EmbeddingModelInfo {
        id: stem,
        path: path.to_string_lossy().into_owned(),
        size_bytes: fs::metadata(path).ok()?.len() as i64,
        architecture: arch.clone(),
        dimensions,
        context_length,
        pooling: header
            .get_int(&format!("{arch}.pooling_type"))
            .and_then(pooling_name),
    })
}

/// Every embedding GGUF directly in `dir`, sorted by id.
pub fn scan_embedding_models(dir: &Path) -> Vec<EmbeddingModelInfo> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<EmbeddingModelInfo> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("gguf"))
                && !p
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'))
        })
        .filter_map(|p| describe_embedding_gguf(&p))
        .collect();
    found.sort_by(|a, b| a.id.cmp(&b.id));
    found
}

/// The model `model_id` names: an exact id, else the first id that starts with it followed by a
/// separator (`qwen3-embedding-0.6b` → `qwen3-embedding-0.6b-q8_0`). Case-insensitive.
pub fn resolve_embedding_model<'a>(
    models: &'a [EmbeddingModelInfo],
    model_id: &str,
) -> Option<&'a EmbeddingModelInfo> {
    let wanted = model_id.trim().to_lowercase();
    if wanted.is_empty() {
        return None;
    }
    models.iter().find(|m| m.id == wanted).or_else(|| {
        models.iter().find(|m| {
            m.id.strip_prefix(&wanted)
                .is_some_and(|rest| rest.starts_with(['-', '_', '.']))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: &str) -> EmbeddingModelInfo {
        EmbeddingModelInfo {
            id: id.into(),
            path: format!("/m/{id}.gguf"),
            size_bytes: 1,
            architecture: "qwen3".into(),
            dimensions: 1024,
            context_length: 32768,
            pooling: Some("last".into()),
        }
    }

    #[test]
    fn model_ids_resolve_exactly_or_by_prefix() {
        let models = vec![
            info("bge-m3-q8_0"),
            info("qwen3-embedding-0.6b-q8_0"),
            info("qwen3-embedding-0.6bx"),
        ];
        assert_eq!(
            resolve_embedding_model(&models, "Qwen3-Embedding-0.6B")
                .unwrap()
                .id,
            "qwen3-embedding-0.6b-q8_0"
        );
        assert_eq!(
            resolve_embedding_model(&models, "bge-m3").unwrap().id,
            "bge-m3-q8_0"
        );
        assert_eq!(
            resolve_embedding_model(&models, "qwen3-embedding-0.6bx")
                .unwrap()
                .id,
            "qwen3-embedding-0.6bx"
        );
        // A prefix must end at a separator: `qwen` is not `qwen3-...`, `qwen3` is.
        assert!(resolve_embedding_model(&models, "qwen").is_none());
        assert!(resolve_embedding_model(&models, "qwen3-embedding-0.6").is_none());
        assert_eq!(
            resolve_embedding_model(&models, "qwen3").unwrap().id,
            "qwen3-embedding-0.6b-q8_0"
        );
        assert!(resolve_embedding_model(&models, "").is_none());
    }
}
