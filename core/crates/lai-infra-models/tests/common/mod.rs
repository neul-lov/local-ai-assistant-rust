//! Test helpers: tiny but structurally real model files (port of `tests/fixtures/tiny_models.py`).
//!
//! * [`build_gguf_llama`]: a GGUF v3 file of a 2-layer Llama with the same metadata keys, value
//!   types and vocabulary layout `gguf.GGUFWriter` writes (F32 tensors, zero weights).
//! * [`build_mlx_llama`]: a Hugging Face–layout directory (config.json, safetensors, tokenizer).

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

pub const CHATML_TEMPLATE: &str = "{% for message in messages %}<|im_start|>{{ message['role'] }}\n{{ message['content'] }}<|im_end|>\n{% endfor %}{% if add_generation_prompt %}<|im_start|>assistant\n{% endif %}";

#[derive(Clone, Copy, Debug)]
pub struct TinyDims {
    pub vocab_size: u64,
    pub hidden: u64,
    pub layers: u64,
    pub heads: u64,
    pub kv_heads: u64,
    pub ffn: u64,
    pub context: u64,
}

impl Default for TinyDims {
    fn default() -> Self {
        Self {
            vocab_size: 320,
            hidden: 64,
            layers: 2,
            heads: 4,
            kv_heads: 2,
            ffn: 128,
            context: 32768,
        }
    }
}

impl TinyDims {
    pub fn head_dim(&self) -> u64 {
        self.hidden / self.heads
    }
}

/// Number of tokens in the GGUF vocabulary: 3 specials, 256 byte tokens, 53 pieces.
pub const GGUF_VOCAB: u64 = 3 + 256 + 53;

enum Kv {
    U32(u32),
    I32(i32),
    F32(f32),
    Bool(bool),
    Str(String),
    StrArray(Vec<Vec<u8>>),
    F32Array(Vec<f32>),
    I32Array(Vec<i32>),
}

fn put_str(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u64).to_le_bytes());
    out.extend(bytes);
}

fn put_kv(out: &mut Vec<u8>, key: &str, value: &Kv) {
    put_str(out, key.as_bytes());
    match value {
        Kv::U32(v) => {
            out.extend(4u32.to_le_bytes());
            out.extend(v.to_le_bytes());
        }
        Kv::I32(v) => {
            out.extend(5u32.to_le_bytes());
            out.extend(v.to_le_bytes());
        }
        Kv::F32(v) => {
            out.extend(6u32.to_le_bytes());
            out.extend(v.to_le_bytes());
        }
        Kv::Bool(v) => {
            out.extend(7u32.to_le_bytes());
            out.push(u8::from(*v));
        }
        Kv::Str(s) => {
            out.extend(8u32.to_le_bytes());
            put_str(out, s.as_bytes());
        }
        Kv::StrArray(items) => {
            out.extend(9u32.to_le_bytes());
            out.extend(8u32.to_le_bytes());
            out.extend((items.len() as u64).to_le_bytes());
            for item in items {
                put_str(out, item);
            }
        }
        Kv::F32Array(items) => {
            out.extend(9u32.to_le_bytes());
            out.extend(6u32.to_le_bytes());
            out.extend((items.len() as u64).to_le_bytes());
            for item in items {
                out.extend(item.to_le_bytes());
            }
        }
        Kv::I32Array(items) => {
            out.extend(9u32.to_le_bytes());
            out.extend(5u32.to_le_bytes());
            out.extend((items.len() as u64).to_le_bytes());
            for item in items {
                out.extend(item.to_le_bytes());
            }
        }
    }
}

fn pad(out: &mut Vec<u8>, alignment: usize) {
    while out.len() & (alignment - 1) != 0 {
        out.push(0);
    }
}

/// GGUF v3 tiny Llama; `extra` metadata (e.g. `general.type`) is appended.
pub fn build_gguf_with(target: &Path, dims: TinyDims, extra: &[(&str, &str)]) -> PathBuf {
    build_gguf_inner(target, dims, extra, false)
}

/// Like [`build_gguf_llama`] but with seeded pseudo-random weights (norms at 1), so the model
/// computes distinct, non-zero hidden states (embedding-mode tests).
pub fn build_gguf_llama_random(target: &Path) -> PathBuf {
    build_gguf_inner(target, TinyDims::default(), &[], true)
}

/// A tiny embedding model: random weights and `llama.pooling_type` = mean, so the embedding scan
/// lists it (and the chat model scan skips it).
pub fn build_gguf_embedding(target: &Path) -> PathBuf {
    build_gguf_inner(
        target,
        TinyDims::default(),
        &[("llama.pooling_type", "u32:1")],
        true,
    )
}

fn build_gguf_inner(
    target: &Path,
    dims: TinyDims,
    extra: &[(&str, &str)],
    random: bool,
) -> PathBuf {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut tokens: Vec<Vec<u8>> = vec![b"<unk>".to_vec(), b"<s>".to_vec(), b"</s>".to_vec()];
    let mut types: Vec<i32> = vec![2, 3, 3]; // UNKNOWN, CONTROL, CONTROL
    for b in 0..256u32 {
        tokens.push(format!("<0x{b:02X}>").into_bytes());
        types.push(6); // BYTE
    }
    let mut pieces: Vec<String> = vec!["\u{2581}".into()];
    pieces.extend(('a'..='z').map(String::from));
    pieces.extend(('a'..='z').map(|c| format!("\u{2581}{c}")));
    for p in &pieces {
        tokens.push(p.clone().into_bytes());
        types.push(1); // NORMAL
    }
    let mut scores = vec![0.0f32; 3];
    scores.extend(std::iter::repeat_n(-1000.0f32, 256));
    scores.extend((0..pieces.len()).map(|i| -(i as f32)));

    let d = TinyDims {
        vocab_size: tokens.len() as u64,
        ..dims
    };
    let mut kvs: Vec<(String, Kv)> = vec![
        ("general.architecture".into(), Kv::Str("llama".into())),
        ("general.name".into(), Kv::Str("tiny-llama-test".into())),
        ("llama.context_length".into(), Kv::U32(d.context as u32)),
        ("llama.embedding_length".into(), Kv::U32(d.hidden as u32)),
        ("llama.block_count".into(), Kv::U32(d.layers as u32)),
        ("llama.feed_forward_length".into(), Kv::U32(d.ffn as u32)),
        (
            "llama.rope.dimension_count".into(),
            Kv::U32(d.head_dim() as u32),
        ),
        ("llama.attention.head_count".into(), Kv::U32(d.heads as u32)),
        (
            "llama.attention.head_count_kv".into(),
            Kv::U32(d.kv_heads as u32),
        ),
        (
            "llama.attention.layer_norm_rms_epsilon".into(),
            Kv::F32(1e-5),
        ),
        ("llama.rope.freq_base".into(), Kv::F32(10000.0)),
        ("general.file_type".into(), Kv::U32(0)), // ALL_F32
        ("tokenizer.ggml.model".into(), Kv::Str("llama".into())),
        ("tokenizer.ggml.pre".into(), Kv::Str("default".into())),
        ("tokenizer.ggml.tokens".into(), Kv::StrArray(tokens)),
        ("tokenizer.ggml.scores".into(), Kv::F32Array(scores)),
        ("tokenizer.ggml.token_type".into(), Kv::I32Array(types)),
        ("tokenizer.ggml.bos_token_id".into(), Kv::U32(1)),
        ("tokenizer.ggml.eos_token_id".into(), Kv::U32(2)),
        ("tokenizer.ggml.unknown_token_id".into(), Kv::U32(0)),
        ("tokenizer.ggml.add_bos_token".into(), Kv::Bool(true)),
        ("tokenizer.ggml.add_eos_token".into(), Kv::Bool(false)),
        (
            "tokenizer.chat_template".into(),
            Kv::Str(CHATML_TEMPLATE.into()),
        ),
    ];
    for (key, value) in extra {
        // `u32:<n>` writes an integer (e.g. `llama.pooling_type`), anything else a string.
        let kv = match value.strip_prefix("u32:").and_then(|n| n.parse().ok()) {
            Some(n) => Kv::U32(n),
            None => Kv::Str((*value).to_string()),
        };
        kvs.push(((*key).to_string(), kv));
    }

    // Tensors (ggml dimension order: innermost first).
    let kv = d.kv_heads * d.head_dim();
    let mut tensors: Vec<(String, Vec<u64>)> = vec![
        ("token_embd.weight".into(), vec![d.hidden, d.vocab_size]),
        ("output_norm.weight".into(), vec![d.hidden]),
        ("output.weight".into(), vec![d.hidden, d.vocab_size]),
    ];
    for i in 0..d.layers {
        let p = format!("blk.{i}.");
        tensors.push((format!("{p}attn_norm.weight"), vec![d.hidden]));
        tensors.push((format!("{p}ffn_norm.weight"), vec![d.hidden]));
        tensors.push((format!("{p}attn_q.weight"), vec![d.hidden, d.hidden]));
        tensors.push((format!("{p}attn_k.weight"), vec![d.hidden, kv]));
        tensors.push((format!("{p}attn_v.weight"), vec![d.hidden, kv]));
        tensors.push((format!("{p}attn_output.weight"), vec![d.hidden, d.hidden]));
        tensors.push((format!("{p}ffn_gate.weight"), vec![d.hidden, d.ffn]));
        tensors.push((format!("{p}ffn_up.weight"), vec![d.hidden, d.ffn]));
        tensors.push((format!("{p}ffn_down.weight"), vec![d.ffn, d.hidden]));
    }

    let mut out = b"GGUF".to_vec();
    out.extend(3u32.to_le_bytes());
    out.extend((tensors.len() as u64).to_le_bytes());
    out.extend((kvs.len() as u64).to_le_bytes());
    for (key, value) in &kvs {
        put_kv(&mut out, key, value);
    }
    let mut offset = 0u64;
    let mut sizes = Vec::new();
    for (name, shape) in &tensors {
        put_str(&mut out, name.as_bytes());
        out.extend((shape.len() as u32).to_le_bytes());
        for dim in shape {
            out.extend(dim.to_le_bytes());
        }
        out.extend(0u32.to_le_bytes()); // F32
        out.extend(offset.to_le_bytes());
        let size = shape.iter().product::<u64>() * 4;
        sizes.push(size);
        offset += size.div_ceil(32) * 32;
    }
    pad(&mut out, 32);
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    for ((name, _), size) in tensors.iter().zip(sizes) {
        if !random {
            out.extend(std::iter::repeat_n(0u8, size as usize));
        } else {
            for _ in 0..size / 4 {
                let value: f32 = if name.ends_with("norm.weight") {
                    1.0
                } else {
                    seed = seed
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    ((seed >> 40) as f32 / (1u64 << 24) as f32 - 0.5) * 0.2
                };
                out.extend(value.to_le_bytes());
            }
        }
        pad(&mut out, 32);
    }
    fs::write(target, out).unwrap();
    target.to_path_buf()
}

pub fn build_gguf_llama(target: &Path) -> PathBuf {
    build_gguf_with(target, TinyDims::default(), &[])
}

/// A minimal valid safetensors file with one F32 tensor.
fn safetensors_bytes() -> Vec<u8> {
    let header = r#"{"__metadata__":{"format":"mlx"},"model.norm.weight":{"dtype":"F32","shape":[4],"data_offsets":[0,16]}}"#;
    let mut out = (header.len() as u64).to_le_bytes().to_vec();
    out.extend(header.as_bytes());
    out.extend([0u8; 16]);
    out
}

pub fn build_mlx_llama(target: &Path, dims: TinyDims) -> PathBuf {
    fs::create_dir_all(target).unwrap();
    fs::write(
        target.join("tokenizer.json"),
        r#"{"version":"1.0","model":{"type":"BPE","vocab":{},"merges":[]}}"#,
    )
    .unwrap();
    let tokenizer_config = serde_json::json!({
        "tokenizer_class": "PreTrainedTokenizerFast",
        "bos_token": "<s>",
        "eos_token": "<|im_end|>",
        "unk_token": "<unk>",
        "chat_template": CHATML_TEMPLATE,
        "model_max_length": dims.context,
    });
    fs::write(
        target.join("tokenizer_config.json"),
        tokenizer_config.to_string(),
    )
    .unwrap();
    let config = serde_json::json!({
        "model_type": "llama",
        "architectures": ["LlamaForCausalLM"],
        "hidden_size": dims.hidden,
        "num_hidden_layers": dims.layers,
        "num_attention_heads": dims.heads,
        "num_key_value_heads": dims.kv_heads,
        "intermediate_size": dims.ffn,
        "vocab_size": dims.vocab_size,
        "rms_norm_eps": 1e-5,
        "rope_theta": 10000.0,
        "max_position_embeddings": dims.context,
        "tie_word_embeddings": false,
        "eos_token_id": 4,
        "bos_token_id": 1,
    });
    fs::write(target.join("config.json"), config.to_string()).unwrap();
    fs::write(target.join("model.safetensors"), safetensors_bytes()).unwrap();
    target.to_path_buf()
}
