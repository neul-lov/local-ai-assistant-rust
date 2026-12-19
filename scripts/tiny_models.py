#!/usr/bin/env python3
"""Builds tiny but *real* model files for engine tests.

Copied from the original project's ``core/tests/fixtures/tiny_models.py`` (the Rust port keeps a
Rust version of the GGUF / MLX writers in ``core/crates/lai-infra-models/tests/common``). Needs
numpy, gguf, safetensors and tokenizers: ``scripts/bootstrap.sh --test-models`` installs them.

* ``build_mlx_llama``: a Hugging Face–layout directory (config.json, safetensors weights,
  tokenizer.json, tokenizer_config.json) of a 2-layer Llama that ``mlx_lm.load`` loads and runs.
* ``build_gguf_llama``: a GGUF v3 file of a 2-layer Llama (F32 tensors, SentencePiece-style vocab with
  byte fallback and a ChatML chat template) that llama.cpp loads and runs on Metal.

Weights are random (seeded), so the generated text is meaningless — but every byte goes through the
real engines' loaders, tokenizers, KV caches and samplers.
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from pathlib import Path

import numpy as np

CHATML_TEMPLATE = (
    "{% for message in messages %}<|im_start|>{{ message['role'] }}\n{{ message['content'] }}<|im_end|>\n"
    "{% endfor %}{% if add_generation_prompt %}<|im_start|>assistant\n{% endif %}"
)


@dataclass(frozen=True)
class TinyDims:
    vocab_size: int = 320
    hidden: int = 64
    layers: int = 2
    heads: int = 4
    kv_heads: int = 2
    ffn: int = 128
    context: int = 32768

    @property
    def head_dim(self) -> int:
        return self.hidden // self.heads


def _rng(seed: int) -> np.random.Generator:
    return np.random.default_rng(seed)


def _llama_tensors(d: TinyDims, seed: int) -> dict[str, np.ndarray]:
    """HF naming. Shapes follow nn.Linear (out_features, in_features)."""
    r = _rng(seed)

    def w(*shape: int) -> np.ndarray:
        return (r.standard_normal(shape) * 0.05).astype(np.float32)

    kv = d.kv_heads * d.head_dim
    t: dict[str, np.ndarray] = {
        "model.embed_tokens.weight": w(d.vocab_size, d.hidden),
        "model.norm.weight": np.ones(d.hidden, dtype=np.float32),
        "lm_head.weight": w(d.vocab_size, d.hidden),
    }
    for i in range(d.layers):
        p = f"model.layers.{i}."
        t[p + "input_layernorm.weight"] = np.ones(d.hidden, dtype=np.float32)
        t[p + "post_attention_layernorm.weight"] = np.ones(d.hidden, dtype=np.float32)
        t[p + "self_attn.q_proj.weight"] = w(d.hidden, d.hidden)
        t[p + "self_attn.k_proj.weight"] = w(kv, d.hidden)
        t[p + "self_attn.v_proj.weight"] = w(kv, d.hidden)
        t[p + "self_attn.o_proj.weight"] = w(d.hidden, d.hidden)
        t[p + "mlp.gate_proj.weight"] = w(d.ffn, d.hidden)
        t[p + "mlp.up_proj.weight"] = w(d.ffn, d.hidden)
        t[p + "mlp.down_proj.weight"] = w(d.hidden, d.ffn)
    return t


def _never_stop(tensors: dict[str, np.ndarray], special_ids: list[int]) -> None:
    """Zero the output rows of special tokens: their logit is 0 while the best ordinary token's
    logit is positive, so greedy decoding never emits an end-of-generation token."""
    for i in special_ids:
        tensors["lm_head.weight"][i, :] = 0.0


def build_mlx_llama(
    target: Path, *, dims: TinyDims = TinyDims(), seed: int = 7, never_stop: bool = False
) -> Path:
    from safetensors.numpy import save_file
    from tokenizers import Tokenizer, decoders, models, pre_tokenizers, trainers

    target.mkdir(parents=True, exist_ok=True)
    specials = ["<unk>", "<s>", "</s>", "<|im_start|>", "<|im_end|>"]
    tok = Tokenizer(models.BPE(unk_token="<unk>"))
    tok.pre_tokenizer = pre_tokenizers.ByteLevel(add_prefix_space=False)
    tok.decoder = decoders.ByteLevel()
    trainer = trainers.BpeTrainer(
        vocab_size=dims.vocab_size,
        special_tokens=specials,
        initial_alphabet=pre_tokenizers.ByteLevel.alphabet(),
        show_progress=False,
    )
    corpus = ["hello world, the local assistant answers questions about files and mail."] * 50
    tok.train_from_iterator(corpus, trainer)
    vocab = tok.get_vocab_size()
    d = TinyDims(**{**dims.__dict__, "vocab_size": vocab})
    tok.save(str(target / "tokenizer.json"))
    (target / "tokenizer_config.json").write_text(
        json.dumps(
            {
                "tokenizer_class": "PreTrainedTokenizerFast",
                "bos_token": "<s>",
                "eos_token": "<|im_end|>",
                "unk_token": "<unk>",
                "chat_template": CHATML_TEMPLATE,
                "model_max_length": d.context,
            }
        )
    )
    (target / "config.json").write_text(
        json.dumps(
            {
                "model_type": "llama",
                "architectures": ["LlamaForCausalLM"],
                "hidden_size": d.hidden,
                "num_hidden_layers": d.layers,
                "num_attention_heads": d.heads,
                "num_key_value_heads": d.kv_heads,
                "intermediate_size": d.ffn,
                "vocab_size": vocab,
                "rms_norm_eps": 1e-5,
                "rope_theta": 10000.0,
                "max_position_embeddings": d.context,
                "tie_word_embeddings": False,
                "eos_token_id": tok.token_to_id("<|im_end|>"),
                "bos_token_id": tok.token_to_id("<s>"),
            }
        )
    )
    tensors = _llama_tensors(d, seed)
    if never_stop:
        _never_stop(tensors, [i for t in specials if (i := tok.token_to_id(t)) is not None])
    save_file(tensors, str(target / "model.safetensors"), metadata={"format": "mlx"})
    return target


def build_gguf_llama(
    target: Path, *, dims: TinyDims = TinyDims(), seed: int = 11, never_stop: bool = False
) -> Path:
    import gguf

    target.parent.mkdir(parents=True, exist_ok=True)
    # Vocab: specials, 256 byte-fallback tokens, then printable single characters as normal pieces.
    tokens: list[bytes] = [b"<unk>", b"<s>", b"</s>"]
    types = [gguf.TokenType.UNKNOWN, gguf.TokenType.CONTROL, gguf.TokenType.CONTROL]
    tokens += [f"<0x{b:02X}>".encode() for b in range(256)]
    types += [gguf.TokenType.BYTE] * 256
    pieces = ["▁"] + [chr(c) for c in range(ord("a"), ord("z") + 1)]
    pieces += ["▁" + chr(c) for c in range(ord("a"), ord("z") + 1)]
    tokens += [p.encode() for p in pieces]
    types += [gguf.TokenType.NORMAL] * len(pieces)
    scores = [0.0] * 3 + [-1000.0] * 256 + [-float(i) for i in range(len(pieces))]
    vocab = len(tokens)
    d = TinyDims(**{**dims.__dict__, "vocab_size": vocab})

    w = gguf.GGUFWriter(str(target), "llama")
    w.add_name("tiny-llama-test")
    w.add_context_length(d.context)
    w.add_embedding_length(d.hidden)
    w.add_block_count(d.layers)
    w.add_feed_forward_length(d.ffn)
    w.add_rope_dimension_count(d.head_dim)
    w.add_head_count(d.heads)
    w.add_head_count_kv(d.kv_heads)
    w.add_layer_norm_rms_eps(1e-5)
    w.add_rope_freq_base(10000.0)
    w.add_file_type(gguf.LlamaFileType.ALL_F32)
    w.add_tokenizer_model("llama")
    w.add_tokenizer_pre("default")
    w.add_token_list(tokens)
    w.add_token_scores(scores)
    w.add_token_types(types)
    w.add_bos_token_id(1)
    w.add_eos_token_id(2)
    w.add_unk_token_id(0)
    w.add_add_bos_token(True)
    w.add_add_eos_token(False)
    w.add_chat_template(CHATML_TEMPLATE)

    hf = _llama_tensors(d, seed)
    if never_stop:
        _never_stop(hf, [0, 1, 2])
    names = {
        "model.embed_tokens.weight": "token_embd.weight",
        "model.norm.weight": "output_norm.weight",
        "lm_head.weight": "output.weight",
    }
    per_layer = {
        "input_layernorm.weight": "attn_norm.weight",
        "post_attention_layernorm.weight": "ffn_norm.weight",
        "self_attn.q_proj.weight": "attn_q.weight",
        "self_attn.k_proj.weight": "attn_k.weight",
        "self_attn.v_proj.weight": "attn_v.weight",
        "self_attn.o_proj.weight": "attn_output.weight",
        "mlp.gate_proj.weight": "ffn_gate.weight",
        "mlp.up_proj.weight": "ffn_up.weight",
        "mlp.down_proj.weight": "ffn_down.weight",
    }
    for i in range(d.layers):
        for src, dst in per_layer.items():
            names[f"model.layers.{i}.{src}"] = f"blk.{i}.{dst}"
    for src, array in hf.items():
        w.add_tensor(names[src], array)
    w.write_header_to_file()
    w.write_kv_data_to_file()
    w.write_tensors_to_file()
    w.close()
    return target


def main(argv: list[str]) -> int:
    """`python scripts/tiny_models.py DIR` builds the test models used by the Swift tests:
    DIR/tiny-mlx (MLX), DIR/tiny.gguf (llama.cpp) and DIR/endless.gguf (never emits EOS)."""
    if len(argv) != 1:
        print("usage: python scripts/tiny_models.py DIR")
        return 2
    out = Path(argv[0])
    build_mlx_llama(out / "tiny-mlx")
    build_gguf_llama(out / "tiny.gguf")
    build_gguf_llama(out / "endless.gguf", never_stop=True)
    return 0


if __name__ == "__main__":
    import sys

    raise SystemExit(main(sys.argv[1:]))
