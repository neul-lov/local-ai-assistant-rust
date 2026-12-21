"""In-process engine adapters used *inside the engine worker process* (never in the core process).

Each adapter loads one model and generates text token by token with cooperative cancellation.
Prompts that do not fit the configured context are trimmed oldest-first (system prompt and the
latest message are kept); if the latest message alone does not fit, ``ContextOverflow`` is raised.
"""

import codecs
import os
import time
from collections.abc import Callable, Iterator
from dataclasses import dataclass
from typing import Any, Final, Protocol

CHATML_FALLBACK: Final[str] = (
    "{% for message in messages %}<|im_start|>{{ message['role'] }}\n{{ message['content'] }}"
    "<|im_end|>\n{% endfor %}{% if add_generation_prompt %}<|im_start|>assistant\n{% endif %}"
)


class ContextOverflow(Exception):
    pass


@dataclass(slots=True)
class GenParams:
    temperature: float
    top_p: float
    top_k: int
    max_tokens: int


@dataclass(slots=True)
class Piece:
    text: str


@dataclass(slots=True)
class Finished:
    reason: str
    prompt_tokens: int
    completion_tokens: int


Event = Piece | Finished


class Engine(Protocol):
    context_length: int
    #: True when ``generate(json_schema=...)`` constrains decoding to the schema (llama.cpp grammar).
    constrains_json: bool

    def generate(
        self,
        messages: list[dict[str, str]],
        params: GenParams,
        cancelled: Callable[[], bool],
        json_schema: str | None = None,
    ) -> Iterator[Event]: ...

    def count(self, messages: list[dict[str, str]]) -> int:
        """Exact prompt tokens of ``messages`` after the model's chat template (with generation prompt)."""
        ...

    def count_texts(self, texts: list[str]) -> list[int]:
        """Exact tokens of each plain text (no template, no BOS)."""
        ...

    def close(self) -> None: ...


class Embedder(Protocol):
    """An engine loaded in embedding mode (``load`` with ``"mode": "embedding"``)."""

    context_length: int
    dimensions: int

    def embed(self, texts: list[str], cancelled: Callable[[], bool]) -> list[list[float]]:
        """One vector per text (not normalized; the core normalizes)."""
        ...

    def close(self) -> None: ...


class Cancelled(Exception):
    pass


def fit_messages(
    messages: list[dict[str, str]], count: Callable[[list[dict[str, str]]], int], limit: int
) -> tuple[list[dict[str, str]], int]:
    """Drop the oldest non-system messages until the prompt has at most ``limit`` tokens."""
    system = [m for m in messages if m["role"] == "system"][:1]
    rest = [m for m in messages if m["role"] != "system"]
    while rest:
        candidate = system + rest
        n = count(candidate)
        if n <= limit:
            return candidate, n
        if len(rest) == 1:
            break
        rest = rest[1:]
        # Keep the conversation starting with a user turn, as most chat templates require.
        while len(rest) > 1 and rest[0]["role"] != "user":
            rest = rest[1:]
    raise ContextOverflow(f"the latest message does not fit in the {limit}-token context budget")


# --------------------------------------------------------------------------- MLX


class MlxEngine:
    def __init__(self, path: str, context_length: int, memory_limit_bytes: int) -> None:
        import mlx.core as mx
        from mlx_lm import load

        self._mx = mx
        # The allocator limit makes MLX wait/free cache before growing; the hard stop is the
        # core's footprint monitor. Keep the reusable buffer cache small.
        mx.set_memory_limit(memory_limit_bytes)
        mx.set_cache_limit(min(512 * 1024 * 1024, memory_limit_bytes // 8))
        loaded = load(path)
        self._model: Any = loaded[0]
        self._tokenizer: Any = loaded[1]
        self.context_length = context_length
        self.constrains_json = False
        mx.eval(self._model.parameters())

    def count(self, messages: list[dict[str, str]]) -> int:
        return len(self._encode(messages))

    def count_texts(self, texts: list[str]) -> list[int]:
        return [len(self._tokenizer.encode(t, add_special_tokens=False)) for t in texts]

    def _encode(self, messages: list[dict[str, str]]) -> list[int]:
        tokens = self._tokenizer.apply_chat_template(
            messages, add_generation_prompt=True, tokenize=True
        )
        if isinstance(tokens, dict):  # BatchEncoding in newer transformers
            tokens = tokens["input_ids"]
        return list(tokens)

    def generate(
        self,
        messages: list[dict[str, str]],
        params: GenParams,
        cancelled: Callable[[], bool],
        json_schema: str | None = None,
    ) -> Iterator[Event]:
        """MLX has no grammar sampler: ``json_schema`` is not enforced here; callers validate."""
        from mlx_lm import stream_generate
        from mlx_lm.sample_utils import make_sampler

        reserve = min(params.max_tokens, self.context_length // 2)
        fitted, _ = fit_messages(
            messages, lambda m: len(self._encode(m)), self.context_length - reserve
        )
        prompt = self._encode(fitted)
        max_tokens = min(params.max_tokens, self.context_length - len(prompt))
        sampler = make_sampler(temp=params.temperature, top_p=params.top_p, top_k=params.top_k)
        produced = 0
        reason = "length"
        for response in stream_generate(
            self._model, self._tokenizer, prompt, max_tokens=max_tokens, sampler=sampler
        ):
            if cancelled():
                reason = "cancelled"
                break
            produced = response.generation_tokens
            if response.text:
                yield Piece(response.text)
            if response.finish_reason is not None:
                reason = "stop" if response.finish_reason == "stop" else "length"
        self._mx.clear_cache()
        yield Finished(reason, len(prompt), produced)

    def close(self) -> None:
        del self._model
        self._mx.clear_cache()


# --------------------------------------------------------------------------- llama.cpp


class LlamaCppEngine:
    def __init__(self, path: str, context_length: int) -> None:
        from llama_cpp import Llama
        from llama_cpp.llama_chat_format import Jinja2ChatFormatter

        self._llm = Llama(
            model_path=path,
            n_ctx=context_length,
            n_gpu_layers=-1,
            n_batch=min(512, context_length),
            verbose=False,
        )
        self.context_length = context_length
        meta: dict[str, str] = self._llm.metadata
        model = self._llm._model
        eos_id = self._llm.token_eos()
        bos_id = self._llm.token_bos()
        eos = model.token_get_text(eos_id) if eos_id != -1 else ""
        bos = model.token_get_text(bos_id) if bos_id != -1 else ""
        template = meta.get("tokenizer.chat_template") or CHATML_FALLBACK
        self._formatter = Jinja2ChatFormatter(
            template=template, eos_token=eos, bos_token=bos, stop_token_ids=[eos_id]
        )
        self._stop_ids = {eos_id} if eos_id != -1 else set()
        self.constrains_json = True

    def count(self, messages: list[dict[str, str]]) -> int:
        return self._count(messages)

    def count_texts(self, texts: list[str]) -> list[int]:
        return [len(self._llm.tokenize(t.encode("utf-8"), add_bos=False, special=False)) for t in texts]

    def _format(self, messages: list[dict[str, str]]) -> Any:
        # arg-type: llama_cpp's own annotation of `messages`; unused where llama_cpp is not installed.
        return self._formatter(messages=messages)  # type: ignore[arg-type, unused-ignore]

    def _count(self, messages: list[dict[str, str]]) -> int:
        prompt = self._format(messages).prompt
        return len(self._llm.tokenize(prompt.encode("utf-8"), add_bos=True, special=True))

    def generate(
        self,
        messages: list[dict[str, str]],
        params: GenParams,
        cancelled: Callable[[], bool],
        json_schema: str | None = None,
    ) -> Iterator[Event]:
        """Token-level loop: the token budget is enforced on tokens (not on decoded text) and
        text is decoded incrementally, so invalid or partial UTF-8 can never stall the budget."""
        import llama_cpp
        from llama_cpp.llama_grammar import LlamaGrammar

        grammar = LlamaGrammar.from_json_schema(json_schema, verbose=False) if json_schema else None
        reserve = min(params.max_tokens, self.context_length // 2)
        fitted, _ = fit_messages(messages, self._count, self.context_length - reserve)
        formatted = self._format(fitted)
        prompt = self._llm.tokenize(formatted.prompt.encode("utf-8"), add_bos=True, special=True)
        max_tokens = min(params.max_tokens, self.context_length - len(prompt))
        stop_ids = set(self._stop_ids)
        decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
        vocab = self._llm._model.vocab
        produced = 0
        reason = "length"
        previous: list[int] = list(prompt)
        for token in self._llm.generate(
            prompt,
            top_k=params.top_k,
            top_p=params.top_p,
            min_p=0.0,
            temp=params.temperature,
            reset=True,
            grammar=grammar,
        ):
            if cancelled():
                reason = "cancelled"
                break
            if token in stop_ids or llama_cpp.llama_vocab_is_eog(vocab, token):
                reason = "stop"
                break
            produced += 1
            piece = self._llm.detokenize([token], prev_tokens=previous)
            previous.append(token)
            text = decoder.decode(piece)
            if text:
                yield Piece(text)
            if produced >= max_tokens:
                break
        tail = decoder.decode(b"", final=True)
        if tail:
            yield Piece(tail)
        yield Finished(reason, len(prompt), produced)

    def close(self) -> None:
        self._llm.close()


class LlamaCppEmbedder:
    """llama.cpp in embedding mode: one pooled vector per text.

    The pooling comes from the GGUF (``<arch>.pooling_type``: mean for BERT-style models such as
    bge-m3, last-token for Qwen3-Embedding); a model without one (a plain decoder) is mean-pooled.
    Texts are embedded one at a time, each truncated to the context, so a long memory can never
    overflow the batch.
    """

    def __init__(self, path: str, context_length: int) -> None:
        import llama_cpp
        from llama_cpp import Llama

        probe_pooling = _gguf_pooling(path)
        pooling = (
            llama_cpp.LLAMA_POOLING_TYPE_MEAN
            if probe_pooling is None
            else llama_cpp.LLAMA_POOLING_TYPE_UNSPECIFIED
        )
        self._llm = Llama(
            model_path=path,
            n_ctx=context_length,
            n_batch=context_length,
            n_ubatch=context_length,
            n_gpu_layers=-1,
            embedding=True,
            pooling_type=pooling,
            verbose=False,
        )
        self.context_length = context_length
        self.dimensions = int(self._llm.n_embd())
        self.pooling = "mean" if probe_pooling is None else probe_pooling
        vocab = self._llm._model.vocab
        eos = self._llm.token_eos()
        # Last-token pooling reads the final token's state: it must be EOS, as the model was trained.
        self._append_eos = (
            self.pooling == "last" and eos != -1 and not bool(llama_cpp.llama_vocab_get_add_eos(vocab))
        )
        self._eos = eos

    def _tokens(self, text: str) -> list[int]:
        tokens: list[int] = list(self._llm.tokenize(text.encode("utf-8"), add_bos=True, special=False))
        limit = self.context_length - 1
        tokens = tokens[:limit]
        if self._append_eos and (not tokens or tokens[-1] != self._eos):
            tokens.append(self._eos)
        return tokens

    def embed(self, texts: list[str], cancelled: Callable[[], bool]) -> list[list[float]]:
        out: list[list[float]] = []
        for text in texts:
            if cancelled():
                raise Cancelled()
            vector = self._embed_tokens(self._tokens(text))
            out.append(vector)
        return out

    def _embed_tokens(self, tokens: list[int]) -> list[float]:
        import llama_cpp

        llm = self._llm
        llm._ctx.kv_cache_clear()
        batch = llama_cpp.llama_batch_init(len(tokens), 0, 1)
        try:
            batch.n_tokens = len(tokens)
            for i, token in enumerate(tokens):
                batch.token[i] = token
                batch.pos[i] = i
                batch.n_seq_id[i] = 1
                batch.seq_id[i][0] = 0
                batch.logits[i] = True
            rc = llama_cpp.llama_decode(llm._ctx.ctx, batch)
            if rc != 0:
                raise RuntimeError(f"llama_decode failed ({rc})")
            ptr = llama_cpp.llama_get_embeddings_seq(llm._ctx.ctx, 0)
            if not ptr:
                raise RuntimeError("the model returned no pooled embedding")
            return [float(ptr[i]) for i in range(self.dimensions)]
        finally:
            llama_cpp.llama_batch_free(batch)
            llm._ctx.kv_cache_clear()

    def close(self) -> None:
        self._llm.close()


_POOLING_NAMES = {0: None, 1: "mean", 2: "cls", 3: "last", 4: "rank"}


def _gguf_pooling(path: str) -> str | None:
    """``<arch>.pooling_type`` of a GGUF file (metadata and vocabulary only, no weights)."""
    from llama_cpp import Llama

    llm = Llama(model_path=path, vocab_only=True, verbose=False)
    try:
        meta: dict[str, str] = llm.metadata
        arch = meta.get("general.architecture", "")
        value = meta.get(f"{arch}.pooling_type")
        return _POOLING_NAMES.get(int(value)) if value is not None else None
    finally:
        llm.close()


#: Test hook: when set to ``1`` in the worker's environment, every load opens the scripted
#: :class:`lai_engines.fake.FakeEngine` instead of MLX / llama.cpp (used by the core's host tests on
#: machines without the real engines).
FAKE_ENGINE_ENV: Final[str] = "LAI_ENGINES_FAKE"


def open_embedder(engine: str, path: str, context_length: int) -> tuple[Embedder, float]:
    started = time.monotonic()
    if os.environ.get(FAKE_ENGINE_ENV) == "1":
        from lai_engines.fake import FakeEngine

        fake: Embedder = FakeEngine(path, context_length)
        return fake, time.monotonic() - started
    if engine != "llama_cpp":
        raise ValueError(f"engine {engine!r} has no embedding mode")
    return LlamaCppEmbedder(path, context_length), time.monotonic() - started


def open_engine(engine: str, path: str, context_length: int, memory_limit_bytes: int) -> tuple[Engine, float]:
    started = time.monotonic()
    if os.environ.get(FAKE_ENGINE_ENV) == "1":
        from lai_engines.fake import FakeEngine

        loaded_fake: Engine = FakeEngine(path, context_length)
        return loaded_fake, time.monotonic() - started
    if engine == "mlx":
        loaded: Engine = MlxEngine(path, context_length, memory_limit_bytes)
    elif engine == "llama_cpp":
        loaded = LlamaCppEngine(path, context_length)
    else:
        raise ValueError(f"unknown engine {engine!r}")
    return loaded, time.monotonic() - started
