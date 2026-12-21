//! Finds local models (GGUF files and MLX model directories) and describes them.
//!
//! Sources, in order: `<base>/models` (managed), configured search paths, and custom paths the user
//! registered (stored in `model_registry`, reached through [`CustomModelRegistry`]). Known target
//! models that are missing are listed as `available = false` catalog entries with instructions
//! instead of being silently absent.

use lai_contracts::components::embeddings::EMBEDDINGS_DIR;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use lai_contracts::components::model_runtime::{
    ModelArchitecture, ModelCatalog, ModelDescriptor, ModelEngine, ModelFamily, ModelFormat,
    ModelSource,
};
use lai_contracts::errors::{LaiError, LaiResult};
use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::gguf_reader::{read_gguf_header, GgufError, GgufHeader};

const MAX_DEPTH: usize = 4;

static SHARD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)-([0-9]{5})-of-([0-9]{5})\.gguf$").expect("valid regex"));
/// The alternatives of Python's `_QUANT_RE`, each anchored; the `(?<![A-Za-z0-9])` /
/// `(?![A-Za-z0-9])` look-arounds are checked by hand in [`find_quant`].
static QUANT_ALTERNATIVES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"IQ\d_[A-Z]+",
        r"Q\d_K(?:_[SMLX]+)?",
        r"Q\d_\d",
        r"Q\d_K",
        r"BF16",
        r"F16",
        r"F32",
    ]
    .iter()
    .map(|p| Regex::new(&format!("(?i)^(?:{p})$")).expect("valid regex"))
    .collect()
});
static QWEN35_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"qwen-?3\.?5|qwen35").expect("valid regex"));
static GEMMA4_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"gemma-?4").expect("valid regex"));
static DIGIT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d$").expect("valid regex"));

/// llama.cpp `llama_ftype` → name.
fn gguf_file_type_name(file_type: i64) -> Option<&'static str> {
    Some(match file_type {
        0 => "F32",
        1 => "F16",
        2 => "Q4_0",
        3 => "Q4_1",
        7 => "Q8_0",
        8 => "Q5_0",
        9 => "Q5_1",
        10 => "Q2_K",
        11 => "Q3_K_S",
        12 => "Q3_K_M",
        13 => "Q3_K_L",
        14 => "Q4_K_S",
        15 => "Q4_K_M",
        16 => "Q5_K_S",
        17 => "Q5_K_M",
        18 => "Q6_K",
        19 => "IQ2_XXS",
        20 => "IQ2_XS",
        21 => "Q2_K_S",
        22 => "IQ3_XS",
        23 => "IQ3_XXS",
        24 => "IQ1_S",
        25 => "IQ4_NL",
        26 => "IQ3_S",
        27 => "IQ3_M",
        28 => "IQ2_S",
        29 => "IQ2_M",
        30 => "IQ4_XS",
        31 => "IQ1_M",
        32 => "BF16",
        _ => return None,
    })
}

const SKIP_GGUF_TYPES: [&str; 3] = ["mmproj", "adapter", "imatrix"];

/// Why a path could not be described (Python's `OSError` / `ValueError` / `GGUFFormatError`).
#[derive(Debug)]
pub struct DescribeError(pub String);

impl std::fmt::Display for DescribeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DescribeError {}

impl From<GgufError> for DescribeError {
    fn from(err: GgufError) -> Self {
        DescribeError(err.to_string())
    }
}

impl From<std::io::Error> for DescribeError {
    fn from(err: std::io::Error) -> Self {
        DescribeError(err.to_string())
    }
}

fn value_error(message: impl Into<String>) -> DescribeError {
    DescribeError(message.into())
}

pub struct CatalogTarget {
    pub id: &'static str,
    pub name: &'static str,
    pub family: ModelFamily,
    pub format: ModelFormat,
    pub quant: &'static str,
    pub note: &'static str,
}

pub const CATALOG_TARGETS: [CatalogTarget; 2] = [
    CatalogTarget {
        id: "catalog-qwen3.5-9b-mlx-4bit",
        name: "Qwen3.5-9B (MLX 4-bit)",
        family: ModelFamily::Qwen35_9b,
        format: ModelFormat::Mlx,
        quant: "4-bit",
        note:
            "Not on this Mac. Place the Hugging Face repo lmstudio-community/Qwen3.5-9B-MLX-4bit \
               (about 5.95 GB) in the models folder, or register its folder as a custom path.",
    },
    CatalogTarget {
        id: "catalog-gemma-4-12b-it-q5_k_m",
        name: "Gemma 4 12B IT (GGUF Q5_K_M)",
        family: ModelFamily::Gemma4_12b,
        format: ModelFormat::Gguf,
        quant: "Q5_K_M",
        note: "Not on this Mac. Place gemma-4-12b-it-Q5_K_M.gguf from unsloth/gemma-4-12b-it-GGUF \
               (about 8.41 GB) in the models folder, or register the file as a custom path.",
    },
];

/// Python's non-strict `Path.resolve()`: symlinks of the existing part are resolved, the rest is
/// kept lexically normalized.
pub fn resolve_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    if let Ok(real) = fs::canonicalize(&absolute) {
        return real;
    }
    // Resolve the longest existing ancestor, then append the remaining components.
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut current = absolute.as_path();
    loop {
        if let Ok(real) = fs::canonicalize(current) {
            let mut out = real;
            for part in rest.iter().rev() {
                if part == ".." {
                    out.pop();
                } else if part != "." {
                    out.push(part);
                }
            }
            return out;
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                current = parent;
            }
            _ => return absolute,
        }
    }
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn model_id_for(path: &Path, format: ModelFormat) -> String {
    let digest = Sha256::digest(path_str(&resolve_path(path)).as_bytes());
    format!("{}-{}", format.as_str(), &hex::encode(digest)[..16])
}

/// True when `needle` occurs in `blob` not preceded by a digit (`(?<!\d)needle`).
fn contains_not_after_digit(blob: &str, needle: &str) -> bool {
    blob.match_indices(needle).any(|(i, _)| {
        blob[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !DIGIT_RE.is_match(c.encode_utf8(&mut [0; 4])))
    })
}

pub fn detect_family(texts: &[Option<&str>]) -> ModelFamily {
    let blob = texts
        .iter()
        .flatten()
        .filter(|t| !t.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .replace('_', "-");
    if QWEN35_RE.is_match(&blob) && contains_not_after_digit(&blob, "9b") {
        return ModelFamily::Qwen35_9b;
    }
    if GEMMA4_RE.is_match(&blob) && contains_not_after_digit(&blob, "12b") {
        return ModelFamily::Gemma4_12b;
    }
    ModelFamily::Other
}

/// `_QUANT_RE.search(name).group(0).upper()`, with Python's backtracking order: the leftmost
/// start, `UD-` tried first, alternatives in order, longest candidate first.
pub fn find_quant(name: &str) -> Option<String> {
    let chars: Vec<char> = name.chars().collect();
    let alnum = |c: char| c.is_ascii_alphanumeric();
    for start in 0..chars.len() {
        if start > 0 && alnum(chars[start - 1]) {
            continue;
        }
        let has_ud = chars.len() >= start + 3
            && chars[start..start + 3]
                .iter()
                .collect::<String>()
                .eq_ignore_ascii_case("UD-");
        let bodies: &[usize] = if has_ud { &[3, 0] } else { &[0] };
        for &skip in bodies {
            let body_start = start + skip;
            for alternative in QUANT_ALTERNATIVES.iter() {
                for end in (body_start + 1..=chars.len()).rev() {
                    if end < chars.len() && alnum(chars[end]) {
                        continue;
                    }
                    let candidate: String = chars[body_start..end].iter().collect();
                    if alternative.is_match(&candidate) {
                        let matched: String = chars[start..end].iter().collect();
                        return Some(matched.to_uppercase());
                    }
                }
            }
        }
    }
    None
}

// --------------------------------------------------------------------------- GGUF

/// `ceil(layers / interval)` without the `layers + interval - 1` overflow on huge metadata.
fn full_attention_layers(layers: i64, interval: i64) -> i64 {
    if interval > 1 {
        layers / interval + i64::from(layers % interval != 0)
    } else {
        layers
    }
}

fn gguf_architecture(header: &GgufHeader) -> Result<ModelArchitecture, DescribeError> {
    let arch = match header.get_str("general.architecture") {
        Some(a) if !a.is_empty() => a.to_string(),
        _ => return Err(value_error("general.architecture missing")),
    };
    let get = |key: &str| header.get_int(&format!("{arch}.{key}"));
    // Python's `x or default`: zero counts as missing.
    let nonzero = |v: Option<i64>| v.filter(|n| *n != 0);
    let need = |key: &str| -> Result<i64, DescribeError> {
        match get(key) {
            Some(v) if v > 0 => Ok(v),
            _ => Err(value_error(format!("{arch}.{key} missing"))),
        }
    };
    let layers = need("block_count")?;
    let hidden = need("embedding_length")?;
    let heads = nonzero(get("attention.head_count")).unwrap_or(1);
    let kv_heads = nonzero(get("attention.head_count_kv")).unwrap_or(heads);
    let key_dim = nonzero(get("attention.key_length"))
        .unwrap_or_else(|| 1.max(hidden.div_euclid(1.max(heads))));
    let value_dim = nonzero(get("attention.value_length")).unwrap_or(key_dim);
    let interval = nonzero(get("full_attention_interval"));
    let kv_layers = match interval {
        Some(i) if i > 1 => full_attention_layers(layers, i),
        _ => layers,
    };
    let vocab = header
        .array_length("tokenizer.ggml.tokens")
        .filter(|n| *n != 0)
        .map(|n| i64::try_from(n).unwrap_or(i64::MAX))
        .or_else(|| nonzero(get("vocab_size")))
        .unwrap_or(1);
    let context = nonzero(get("context_length")).unwrap_or(4096);
    Ok(ModelArchitecture {
        architecture: arch.clone(),
        layers,
        kv_layers,
        kv_heads,
        key_dim,
        value_dim,
        hidden_size: hidden,
        vocab_size: vocab,
        native_context_length: context,
    })
}

fn shard_files(path: &Path) -> Vec<PathBuf> {
    let name = file_name(path);
    let Some(caps) = SHARD_RE.captures(&name) else {
        return vec![path.to_path_buf()];
    };
    let total: u32 = caps[2].parse().unwrap_or(0);
    let prefix = &name[..caps.get(0).map_or(0, |m| m.start())];
    (1..=total)
        .map(|i| path.with_file_name(format!("{prefix}-{i:05}-of-{total:05}.gguf")))
        .collect()
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Describe a GGUF model file; `None` for projector/adapter files and non-first shards.
pub fn describe_gguf(
    path: &Path,
    source: ModelSource,
) -> Result<Option<ModelDescriptor>, DescribeError> {
    let name_of_file = file_name(path);
    if let Some(caps) = SHARD_RE.captures(&name_of_file) {
        if caps[1].parse::<u32>().unwrap_or(0) != 1 {
            return Ok(None);
        }
    }
    let header = read_gguf_header(path)?;
    let general_type = match header.get_str("general.type") {
        Some(t) if !t.is_empty() => t,
        _ => "model",
    };
    if SKIP_GGUF_TYPES.contains(&general_type) {
        return Ok(None);
    }
    if header.get_str("general.architecture") == Some("clip") {
        return Ok(None);
    }
    // Phase 8.5: embedding models are never offered as chat models.
    if crate::embeddings::is_embedding_model(&header) {
        return Ok(None);
    }
    let architecture = gguf_architecture(&header)?;
    let shards = shard_files(path);
    let missing: Vec<String> = shards
        .iter()
        .filter(|s| !s.is_file())
        .map(|s| file_name(s))
        .collect();
    let mut size: i64 = 0;
    for shard in shards.iter().filter(|s| s.is_file()) {
        size += i64::try_from(fs::metadata(shard)?.len()).unwrap_or(i64::MAX);
    }
    let file_type = header.get_int("general.file_type");
    let quant = file_type
        .and_then(gguf_file_type_name)
        .map(str::to_string)
        .or_else(|| find_quant(&name_of_file));
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = match header.get_str("general.name") {
        Some(n) if !n.is_empty() => n.to_string(),
        _ => stem,
    };
    let display = match &quant {
        Some(q) if !name.to_lowercase().contains(&q.to_lowercase()) => format!("{name} ({q})"),
        _ => name.clone(),
    };
    Ok(Some(ModelDescriptor {
        id: model_id_for(path, ModelFormat::Gguf),
        display_name: truncate_chars(&display, 200),
        family: detect_family(&[
            Some(&architecture.architecture),
            Some(&name),
            Some(&name_of_file),
        ]),
        engine: ModelEngine::LlamaCpp,
        format: ModelFormat::Gguf,
        source,
        available: missing.is_empty(),
        path: Some(path_str(&resolve_path(path))),
        size_bytes: size,
        quantization: quant,
        architecture: Some(architecture),
        note: if missing.is_empty() {
            None
        } else {
            Some(format!("missing shards: {}", missing.join(", ")))
        },
    }))
}

// --------------------------------------------------------------------------- MLX

/// Python truthiness of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `str(value)` for the JSON values that matter (strings unquoted).
fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

/// Python `int(value)` for JSON values.
fn py_int(value: &Value, key: &str) -> Result<i64, DescribeError> {
    let invalid = || value_error(format!("invalid literal for int() in config.json {key}"));
    match value {
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                Ok(f.trunc() as i64)
            } else {
                Err(invalid())
            }
        }
        Value::String(s) => s.trim().replace('_', "").parse().map_err(|_| invalid()),
        _ => Err(invalid()),
    }
}

/// `isinstance(v, int) and not isinstance(v, bool)`.
fn json_int(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_i64)
}

fn mlx_architecture(config: &Map<String, Value>) -> Result<ModelArchitecture, DescribeError> {
    let mut merged = config.clone();
    match config.get("text_config") {
        Some(text) if truthy(text) => match text {
            Value::Object(text) => {
                for (k, v) in text {
                    merged.insert(k.clone(), v.clone());
                }
            }
            _ => return Err(value_error("config.json text_config is not an object")),
        },
        _ => {}
    }
    let get = |key: &str| merged.get(key).filter(|v| truthy(v));
    let need = |keys: &[&str]| -> Result<i64, DescribeError> {
        for key in keys {
            if let Some(v) = json_int(merged.get(*key)).filter(|v| *v > 0) {
                return Ok(v);
            }
        }
        Err(value_error(format!("config.json is missing {}", keys[0])))
    };
    let layers = need(&["num_hidden_layers", "n_layers", "num_layers"])?;
    let hidden = need(&["hidden_size", "d_model", "n_embd"])?;
    let heads = need(&["num_attention_heads", "n_heads"])?;
    let kv_heads = match get("num_key_value_heads") {
        Some(v) => py_int(v, "num_key_value_heads")?,
        None => heads,
    };
    let head_dim = match get("head_dim") {
        Some(v) => py_int(v, "head_dim")?,
        None => hidden / heads,
    };
    let kv_layers = match (
        merged.get("layer_types"),
        merged.get("full_attention_interval"),
    ) {
        (Some(Value::Array(types)), _) if !types.is_empty() => {
            let full = types
                .iter()
                .filter(|t| {
                    let s = py_str(t);
                    s.contains("full") || s == "attention"
                })
                .count() as i64;
            if full == 0 {
                layers
            } else {
                full
            }
        }
        (_, interval) => match json_int(interval) {
            Some(i) if i > 1 => full_attention_layers(layers, i),
            _ => layers,
        },
    };
    let architecture = get("model_type").map_or_else(|| "unknown".to_string(), py_str);
    let value_dim = match get("v_head_dim") {
        Some(v) => py_int(v, "v_head_dim")?,
        None => head_dim,
    };
    let vocab_size = need(&["vocab_size"])?;
    let native_context_length = match get("max_position_embeddings") {
        Some(v) => py_int(v, "max_position_embeddings")?,
        None => 4096,
    };
    Ok(ModelArchitecture {
        architecture,
        layers,
        kv_layers,
        kv_heads,
        key_dim: head_dim,
        value_dim,
        hidden_size: hidden,
        vocab_size,
        native_context_length,
    })
}

fn safetensors_files(path: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(path) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".safetensors"))
        .map(|e| e.path())
        .collect();
    files.sort();
    files
}

pub fn is_mlx_dir(path: &Path) -> bool {
    path.join("config.json").is_file() && !safetensors_files(path).is_empty()
}

pub fn describe_mlx_dir(
    path: &Path,
    source: ModelSource,
) -> Result<ModelDescriptor, DescribeError> {
    let config: Value = fs::read(path.join("config.json"))
        .map_err(|e| value_error(format!("unreadable config.json: {e}")))
        .and_then(|raw| {
            let text = String::from_utf8(raw)
                .map_err(|e| value_error(format!("unreadable config.json: {e}")))?;
            serde_json::from_str(&text)
                .map_err(|e| value_error(format!("unreadable config.json: {e}")))
        })?;
    let Value::Object(config) = config else {
        return Err(value_error("config.json is not an object"));
    };
    let architecture = mlx_architecture(&config)?;
    let quant_cfg = config
        .get("quantization")
        .filter(|v| truthy(v))
        .or_else(|| config.get("quantization_config"));
    let bits = match quant_cfg {
        Some(Value::Object(q)) => match q.get("bits") {
            Some(Value::Bool(b)) => Some(py_str(&Value::Bool(*b))),
            Some(v) if v.is_i64() || v.is_u64() => Some(v.to_string()),
            _ => None,
        },
        _ => None,
    };
    let quant = match bits {
        Some(bits) => Some(format!("{bits}-bit")),
        None => config
            .get("torch_dtype")
            .filter(|v| truthy(v))
            .or_else(|| config.get("dtype"))
            .filter(|v| truthy(v))
            .map(py_str),
    };
    let mut size: i64 = 0;
    for file in safetensors_files(path) {
        size += i64::try_from(fs::metadata(&file)?.len()).unwrap_or(i64::MAX);
    }
    let name = file_name(path);
    Ok(ModelDescriptor {
        id: model_id_for(path, ModelFormat::Mlx),
        display_name: truncate_chars(&name, 200),
        family: detect_family(&[Some(&architecture.architecture), Some(&name)]),
        engine: ModelEngine::Mlx,
        format: ModelFormat::Mlx,
        source,
        available: path.join("tokenizer.json").is_file() || path.join("tokenizer.model").is_file(),
        path: Some(path_str(&resolve_path(path))),
        size_bytes: size,
        quantization: quant,
        architecture: Some(architecture),
        note: None,
    })
}

// --------------------------------------------------------------------------- scanning

pub fn describe_path(
    path: &Path,
    source: ModelSource,
) -> Result<Option<ModelDescriptor>, DescribeError> {
    if path.is_dir() {
        return if is_mlx_dir(path) {
            describe_mlx_dir(path, source).map(Some)
        } else {
            Ok(None)
        };
    }
    let is_gguf = path
        .extension()
        .is_some_and(|e| e.to_string_lossy().to_lowercase() == "gguf");
    if path.is_file() && is_gguf {
        return describe_gguf(path, source);
    }
    Ok(None)
}

fn walk(root: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut entries: Vec<fs::DirEntry> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let p = entry.path();
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if is_dir {
            if depth == 0 && name.eq_ignore_ascii_case(EMBEDDINGS_DIR) {
                continue; // `<models>/embeddings/`: the embedding worker's models (Phase 8.5)
            }
            if is_mlx_dir(&p) {
                out.push(p);
            } else if depth < MAX_DEPTH {
                walk(&p, depth + 1, out);
            }
        } else if name.to_lowercase().ends_with(".gguf") {
            out.push(p);
        }
    }
}

pub fn scan(roots: &[(PathBuf, ModelSource)]) -> Vec<ModelDescriptor> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut found: Vec<ModelDescriptor> = Vec::new();
    for (root, source) in roots {
        if !root.exists() {
            continue;
        }
        let candidates = if !root.is_dir() || is_mlx_dir(root) {
            vec![root.clone()]
        } else {
            let mut out = Vec::new();
            walk(root, 0, &mut out);
            out
        };
        for candidate in candidates {
            match describe_path(&candidate, *source) {
                Ok(Some(descriptor)) => {
                    if seen.insert(descriptor.id.clone()) {
                        found.push(descriptor);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    log::warn!(
                        "models.skip_unreadable path={} error={}",
                        candidate.display(),
                        err
                    );
                }
            }
        }
    }
    found
}

pub fn catalog_entries(present: &[ModelDescriptor]) -> Vec<ModelDescriptor> {
    CATALOG_TARGETS
        .iter()
        .filter(|target| {
            !present
                .iter()
                .any(|m| m.family == target.family && m.format == target.format && m.available)
        })
        .map(|target| ModelDescriptor {
            id: target.id.to_string(),
            display_name: target.name.to_string(),
            family: target.family,
            engine: target.format.engine(),
            format: target.format,
            source: ModelSource::Catalog,
            available: false,
            path: None,
            size_bytes: 0,
            quantization: Some(target.quant.to_string()),
            architecture: None,
            note: Some(target.note.to_string()),
        })
        .collect()
}

// --------------------------------------------------------------------------- catalog

/// The `model_registry` table (custom model paths). Implemented in `lai-infra-db`; the composition
/// root wires an adapter in.
#[async_trait]
pub trait CustomModelRegistry: Send + Sync {
    /// Register a path (`ON CONFLICT (id) DO NOTHING`); `ConflictError` when the path is taken.
    async fn add(
        &self,
        model_id: &str,
        path: &str,
        format: ModelFormat,
        actor: &str,
    ) -> LaiResult<()>;
    async fn remove(&self, model_id: &str) -> LaiResult<bool>;
    /// Registered paths, oldest first.
    async fn paths(&self) -> LaiResult<Vec<String>>;
}

/// `~` / `~user`-free `Path.expanduser()`: a leading `~` becomes `$HOME`.
fn expand_user(path: &str) -> PathBuf {
    if path == "~" || path.starts_with("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            let mut out = PathBuf::from(home);
            if path.len() > 2 {
                out.push(&path[2..]);
            }
            return out;
        }
    }
    PathBuf::from(path)
}

/// `ModelCatalog` over the managed models folder, search paths and the custom-path registry.
pub struct FilesystemModelCatalog {
    models_dir: PathBuf,
    search_paths: Vec<PathBuf>,
    registry: Arc<dyn CustomModelRegistry>,
}

impl FilesystemModelCatalog {
    pub fn new(
        models_dir: PathBuf,
        search_paths: Vec<PathBuf>,
        registry: Arc<dyn CustomModelRegistry>,
    ) -> Self {
        Self {
            models_dir,
            search_paths,
            registry,
        }
    }
}

#[async_trait]
impl ModelCatalog for FilesystemModelCatalog {
    async fn discover(&self) -> LaiResult<Vec<ModelDescriptor>> {
        let custom = self.registry.paths().await?;
        let mut roots: Vec<(PathBuf, ModelSource)> =
            vec![(self.models_dir.clone(), ModelSource::Managed)];
        roots.extend(
            self.search_paths
                .iter()
                .map(|p| (p.clone(), ModelSource::SearchPath)),
        );
        roots.extend(
            custom
                .into_iter()
                .map(|p| (PathBuf::from(p), ModelSource::Custom)),
        );
        let present = tokio::task::spawn_blocking(move || scan(&roots))
            .await
            .map_err(|e| LaiError::internal(format!("model scan failed: {e}")))?;
        let mut all = present.clone();
        all.extend(catalog_entries(&present));
        Ok(all)
    }

    async fn describe_path(&self, path: &str) -> LaiResult<ModelDescriptor> {
        let candidate = expand_user(path);
        if !candidate.is_absolute() {
            return Err(LaiError::protocol("model path must be absolute").detail("path", path));
        }
        if !candidate.exists() {
            return Err(LaiError::not_found("model path does not exist").detail("path", path));
        }
        let described =
            tokio::task::spawn_blocking(move || describe_path(&candidate, ModelSource::Custom))
                .await
                .map_err(|e| LaiError::internal(format!("model scan failed: {e}")))?;
        match described {
            Ok(Some(descriptor)) => Ok(descriptor),
            Ok(None) => Err(
                LaiError::protocol("not a GGUF model file or MLX model directory")
                    .detail("path", path),
            ),
            Err(err) => Err(LaiError::protocol("not a loadable model")
                .detail("path", path)
                .detail("error", err.to_string())),
        }
    }

    async fn register_custom(&self, descriptor: ModelDescriptor, actor: &str) -> LaiResult<()> {
        let Some(path) = descriptor.path.as_deref() else {
            return Err(LaiError::protocol("descriptor has no path"));
        };
        self.registry
            .add(&descriptor.id, path, descriptor.format, actor)
            .await
    }

    async fn unregister_custom(&self, model_id: &str) -> LaiResult<bool> {
        self.registry.remove(model_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quant_from_file_name_follows_python_regex() {
        assert_eq!(
            find_quant("gemma-4-12b-it-Q5_K_M.gguf").as_deref(),
            Some("Q5_K_M")
        );
        assert_eq!(
            find_quant("model-UD-q4_k_xl.gguf").as_deref(),
            Some("UD-Q4_K_XL")
        );
        assert_eq!(find_quant("x-iq3_xxs.gguf").as_deref(), Some("IQ3_XXS"));
        assert_eq!(find_quant("x.bf16.gguf").as_deref(), Some("BF16"));
        assert_eq!(find_quant("xQ4_0.gguf"), None); // preceded by a letter
        assert_eq!(find_quant("Q4_01.gguf"), None); // followed by a digit
        assert_eq!(find_quant("plain.gguf"), None);
    }

    #[test]
    fn shard_names_are_expanded() {
        let files = shard_files(Path::new("/m/a-00001-of-00003.GGUF"));
        assert_eq!(
            files,
            vec![
                PathBuf::from("/m/a-00001-of-00003.gguf"),
                PathBuf::from("/m/a-00002-of-00003.gguf"),
                PathBuf::from("/m/a-00003-of-00003.gguf"),
            ]
        );
        assert_eq!(
            shard_files(Path::new("/m/a.gguf")),
            vec![PathBuf::from("/m/a.gguf")]
        );
    }
    #[test]
    fn full_attention_layers_does_not_overflow_on_huge_metadata() {
        assert_eq!(full_attention_layers(32, 4), 8);
        assert_eq!(full_attention_layers(31, 4), 8);
        assert_eq!(full_attention_layers(1, 2), 1);
        assert_eq!(full_attention_layers(i64::MAX, 2), i64::MAX / 2 + 1);
        assert_eq!(full_attention_layers(i64::MAX, 1), i64::MAX);
        assert_eq!(full_attention_layers(i64::MAX, i64::MAX), 1);
    }

}
