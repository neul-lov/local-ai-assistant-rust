"""In-process engine adapters used *inside the engine worker process* (never in the core process).

Each adapter loads one model and generates text token by token with cooperative cancellation.
Prompts that do not fit the configured context are trimmed oldest-first (system prompt and the
latest message are kept); if the latest message alone does not fit, ``ContextOverflow`` is raised.
"""

import codecs
import ctypes
import os
import threading
import time
from collections.abc import Callable, Iterator
from dataclasses import dataclass
from typing import Any, Final, Protocol

from lai_engines.states import MIN_NEW_TOKENS, Saved, StateFiles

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


class Throttle:
    """Keeps an engine busy for at most ``duty`` percent of the time (``inference.effort``).

    ``rest`` is called right after a piece of engine work finished (a prompt batch or one token).
    It sleeps in proportion to how long that work took, so the share of GPU / CPU time stays the
    same for every model and machine, and prompt processing is throttled like the reply is.
    """

    #: One rest is never longer than this (a very long batch must not look like a hang).
    MAX_REST_SECONDS: Final[float] = 10.0

    def __init__(self, duty: Callable[[], int], wait: Callable[[float], object]) -> None:
        self._duty = duty
        self._wait = wait
        self._mark = time.monotonic()
        #: Seconds rested so far.
        self.rested = 0.0

    @property
    def active(self) -> bool:
        return self._duty() < 100

    def resume(self) -> None:
        """Engine work starts now (time since the last ``rest`` was not engine work)."""
        self._mark = time.monotonic()

    def rest(self) -> None:
        duty = max(1, self._duty())
        now = time.monotonic()
        if duty < 100:
            self._wait(min((now - self._mark) * (100 / duty - 1), self.MAX_REST_SECONDS))
            after = time.monotonic()
            self.rested += after - now
            now = after
        self._mark = now


@dataclass(frozen=True, slots=True)
class LlamaCppOptions:
    """``inference.llama_cpp.*`` as the core sends them with ``load`` (validated again here)."""

    gpu_layers: int = -1
    batch_size: int = 512
    threads: int = 0
    flash_attention: bool = False
    use_mmap: bool = True
    min_p: float = 0.0
    repeat_penalty: float = 1.0
    seed: int = -1


@dataclass(frozen=True, slots=True)
class MlxOptions:
    """``inference.mlx.*`` as the core sends them with ``load`` (validated again here)."""

    cache_limit_mb: int = 512
    min_p: float = 0.0
    repetition_penalty: float = 1.0
    seed: int = -1


#: Largest sampling seed (both engines take a 32-bit seed); -1 = random.
MAX_SEED: Final[int] = 2_147_483_647

_INT_RANGES: Final[dict[str, tuple[int, int]]] = {
    "gpu_layers": (-1, 999),
    "batch_size": (32, 4096),
    "threads": (0, 128),
    "cache_limit_mb": (0, 8192),
    "seed": (-1, MAX_SEED),
}
_FLOAT_RANGES: Final[dict[str, tuple[float, float]]] = {
    "min_p": (0.0, 1.0),
    "repeat_penalty": (1.0, 2.0),
    "repetition_penalty": (1.0, 2.0),
}


def _checked_fields(raw: object, allowed: tuple[str, ...]) -> dict[str, Any]:
    """Strictly check engine options: known keys only, exact types, ranges as in the core."""
    if raw is None:
        return {}
    if not isinstance(raw, dict):
        raise ValueError("engine options must be an object")
    unknown = sorted(set(raw) - set(allowed))
    if unknown:
        raise ValueError(f"unknown engine options: {', '.join(unknown)}")
    out: dict[str, Any] = {}
    for key, value in raw.items():
        if key in _INT_RANGES:
            low, high = _INT_RANGES[key]
            if isinstance(value, bool) or not isinstance(value, int) or not low <= value <= high:
                raise ValueError(f"engine option {key} must be an integer in {low}..{high}")
        elif key in _FLOAT_RANGES:
            flow, fhigh = _FLOAT_RANGES[key]
            if isinstance(value, bool) or not isinstance(value, (int, float)) or not flow <= value <= fhigh:
                raise ValueError(f"engine option {key} must be a number in {flow}..{fhigh}")
            value = float(value)
        elif not isinstance(value, bool):
            raise ValueError(f"engine option {key} must be true or false")
        out[key] = value
    return out


def llama_cpp_options(raw: object) -> LlamaCppOptions:
    return LlamaCppOptions(**_checked_fields(raw, LlamaCppOptions.__slots__))


def mlx_options(raw: object) -> MlxOptions:
    return MlxOptions(**_checked_fields(raw, MlxOptions.__slots__))


@dataclass(frozen=True, slots=True)
class Keep:
    """Keep what the model has read of a chat in ``directory`` (see :mod:`lai_engines.states`).
    ``messages`` is the conversation up to the newest message, as later prompts will begin."""

    directory: str
    messages: list[dict[str, str]]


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
        throttle: Throttle | None = None,
        keep: Keep | None = None,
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


#: Prompt tokens per batch while an engine is throttled.
THROTTLED_PROMPT_BATCH: Final[int] = 256


# --------------------------------------------------------------------------- MLX


class PromptCache:
    """The MLX state of the last prompt, so that the next one is read only from where it differs.

    An agent's next step is its last prompt plus one decision and one result, and a chat's next turn
    is the last one plus two messages: without this the whole prompt is computed again every time.
    (llama.cpp does the same by itself.) It holds no more than one prompt, which the model's memory
    estimate already counts, and is given up after ``KEEP_SECONDS`` without use.
    """

    KEEP_SECONDS: Final[float] = 60.0
    #: Not worth keeping track of less.
    MIN_SHARED: Final[int] = 32

    def __init__(self, model: Any, on_release: Callable[[], None] = lambda: None) -> None:
        from mlx_lm.models import cache

        self._api: Any = cache
        self._model = model
        self._on_release = on_release
        self._lock = threading.Lock()
        self._tokens: list[int] = []
        self._layers: Any = None
        self._timer: threading.Timer | None = None

    def take(self, prompt: list[int]) -> tuple[Any, list[int]]:
        """The layers to go on from and the part of ``prompt`` they do not hold yet (never empty).
        They belong to the caller until ``keep``: a reply that fails leaves nothing behind."""
        with self._lock:
            if self._timer is not None:
                self._timer.cancel()
                self._timer = None
            layers, tokens = self._layers, self._tokens
            self._layers, self._tokens = None, []
        shared = 0
        for old, new in zip(tokens, prompt[:-1]):
            if old != new:
                break
            shared += 1
        if layers is not None and shared >= self.MIN_SHARED and self._cut(layers, shared):
            return layers, prompt[shared:]
        return self._api.make_prompt_cache(self._model), prompt

    def keep(self, prompt: list[int], layers: Any) -> None:
        """The reply to ``prompt`` is done: keep the state of the prompt, without the reply."""
        if not self._cut(layers, len(prompt)):
            return
        timer = threading.Timer(self.KEEP_SECONDS, self.release)
        timer.daemon = True
        with self._lock:
            self._layers, self._tokens, self._timer = layers, prompt, timer
        timer.start()

    def release(self) -> None:
        with self._lock:
            held = self._layers is not None
            self._layers, self._tokens = None, []
            if self._timer is not None:
                self._timer.cancel()
                self._timer = None
        if held:
            self._on_release()

    def _cut(self, layers: Any, length: int) -> bool:
        """Make ``layers`` hold exactly the first ``length`` tokens. False when this kind of model
        cannot go back (its state is then simply not reused)."""
        held = getattr(layers[0], "offset", None)
        if not isinstance(held, int) or held < length:
            return False
        if held == length:
            return True
        if not self._api.can_trim_prompt_cache(layers):
            return False
        self._api.trim_prompt_cache(layers, held - length)
        return bool(layers[0].offset == length)


class MlxEngine:
    def __init__(
        self, path: str, context_length: int, memory_limit_bytes: int, options: MlxOptions | None = None
    ) -> None:
        import mlx.core as mx
        from mlx_lm import load

        self._mx = mx
        self.options = options or MlxOptions()
        # The allocator limit makes MLX wait/free cache before growing; the hard stop is the
        # core's footprint monitor. Keep the reusable buffer cache small.
        mx.set_memory_limit(memory_limit_bytes)
        mx.set_cache_limit(min(self.options.cache_limit_mb * 1024 * 1024, memory_limit_bytes // 8))
        loaded = load(path)
        self._model: Any = loaded[0]
        self._tokenizer: Any = loaded[1]
        self.context_length = context_length
        self.constrains_json = False
        mx.eval(self._model.parameters())
        self._prompts = PromptCache(self._model, mx.clear_cache)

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
        throttle: Throttle | None = None,
        keep: Keep | None = None,
    ) -> Iterator[Event]:
        """MLX has no grammar sampler: ``json_schema`` is not enforced here; callers validate."""
        from mlx_lm import stream_generate
        from mlx_lm.generate import generation_stream
        from mlx_lm.sample_utils import make_logits_processors, make_sampler

        reserve = min(params.max_tokens, self.context_length // 2)
        fitted, _ = fit_messages(
            messages, lambda m: len(self._encode(m)), self.context_length - reserve
        )
        prompt = self._encode(fitted)
        max_tokens = min(params.max_tokens, self.context_length - len(prompt))
        options = self.options
        if options.seed >= 0:
            # Each reply starts from the same random state: same prompt + settings -> same reply.
            self._mx.random.seed(options.seed)
        sampler = make_sampler(
            temp=params.temperature, top_p=params.top_p, top_k=params.top_k, min_p=options.min_p
        )
        processors = (
            make_logits_processors(repetition_penalty=options.repetition_penalty)
            if options.repetition_penalty != 1.0
            else None
        )
        produced = 0
        reason = "length"

        def rest() -> None:
            # MLX queues the next step before it hands out the current one: wait for the GPU, so
            # the rest is measured from real work and the GPU idles during it.
            if throttle is not None and throttle.active:
                self._mx.synchronize(generation_stream)
                throttle.rest()

        # The repetition penalty looks at the prompt's tokens, so it needs all of them every time.
        reuse = processors is None
        layers, unread = self._prompts.take(prompt) if reuse else (None, prompt)
        if throttle is not None:
            throttle.resume()
        for response in stream_generate(
            self._model,
            self._tokenizer,
            unread,
            prompt_cache=layers,
            max_tokens=max_tokens,
            sampler=sampler,
            logits_processors=processors,
            prompt_progress_callback=lambda done, _total: rest() if done and not cancelled() else None,
            # Smaller prompt batches while throttled: shorter bursts between the rests.
            prefill_step_size=THROTTLED_PROMPT_BATCH if throttle is not None and throttle.active else 2048,
        ):
            rest()
            if cancelled():
                reason = "cancelled"
                break
            produced = response.generation_tokens
            if response.text:
                yield Piece(response.text)
            if response.finish_reason is not None:
                reason = "stop" if response.finish_reason == "stop" else "length"
        if reuse:
            self._prompts.keep(prompt, layers)
        self._mx.clear_cache()
        yield Finished(reason, len(prompt), produced)

    def close(self) -> None:
        self._prompts.release()
        del self._prompts
        del self._model
        self._mx.clear_cache()


# --------------------------------------------------------------------------- llama.cpp


#: llama-cpp-python's own "random seed" value (``LLAMA_DEFAULT_SEED``, 0xFFFFFFFF).
LLAMA_DEFAULT_SEED: Final[int] = 0xFFFFFFFF


class _GrammarSampler:
    """A llama.cpp sampler chain whose choice must fit a grammar. The grammar judges all tokens only
    when it refuses the one that was chosen (as llama.cpp's own programs do)."""

    def __init__(self, llm: Any, chain: Any, grammar: Any) -> None:
        from llama_cpp._internals import LlamaSampler

        self._vocab_size = int(llm.n_vocab())
        self._chain = chain
        self._grammar = LlamaSampler()
        self._grammar.add_grammar(llm._model, grammar)

    def _choose(self, logits: Any, constrained: bool) -> int:
        import llama_cpp
        import numpy as np

        size = self._vocab_size
        data = (llama_cpp.llama_token_data * size)()
        view = np.frombuffer(data, dtype=np.dtype([("id", np.int32), ("logit", np.float32), ("p", np.float32)]))
        view["id"] = np.arange(size, dtype=np.int32)
        view["logit"] = logits
        found = llama_cpp.llama_token_data_array(data=data, size=size, selected=-1, sorted=False)
        if constrained:
            llama_cpp.llama_sampler_apply(self._grammar.sampler, ctypes.byref(found))
        llama_cpp.llama_sampler_apply(self._chain.sampler, ctypes.byref(found))
        return int(found.data[found.selected].id)

    def _fits(self, token: int) -> bool:
        import llama_cpp

        data = (llama_cpp.llama_token_data * 1)(llama_cpp.llama_token_data(id=token, logit=1.0, p=0.0))
        found = llama_cpp.llama_token_data_array(data=data, size=1, selected=-1, sorted=False)
        llama_cpp.llama_sampler_apply(self._grammar.sampler, ctypes.byref(found))
        return bool(data[0].logit == 1.0)

    def sample(self, ctx: Any, idx: int = -1) -> int:
        import llama_cpp
        import numpy as np

        logits = np.ctypeslib.as_array(llama_cpp.llama_get_logits_ith(ctx.ctx, idx), (self._vocab_size,))
        token = self._choose(logits, constrained=False)
        if not self._fits(token):
            token = self._choose(logits, constrained=True)
        self._chain.accept(token)
        self._grammar.accept(token)
        return token

    def close(self) -> None:
        self._chain.close()
        self._grammar.close()


class LlamaCppEngine:
    #: Points kept to go back to; one takes some 50 MB with a 9B model.
    MAX_MARKS: Final[int] = 2

    def __init__(self, path: str, context_length: int, options: LlamaCppOptions | None = None) -> None:
        from llama_cpp import Llama
        from llama_cpp.llama_chat_format import Jinja2ChatFormatter

        self.options = options or LlamaCppOptions()
        opts = self.options
        self._llm = Llama(
            model_path=path,
            n_ctx=context_length,
            n_gpu_layers=opts.gpu_layers,
            n_batch=min(opts.batch_size, context_length),
            n_threads=opts.threads or None,
            flash_attn=opts.flash_attention,
            use_mmap=opts.use_mmap,
            seed=opts.seed if opts.seed >= 0 else LLAMA_DEFAULT_SEED,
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
        self._throttle: Throttle | None = None
        self._model_tag = self._describe_model(path)
        #: Points of the current prompt a model that cannot go back by itself can return to.
        self._marks: list[tuple[int, Any]] = []
        self._install_throttle()

    def _describe_model(self, path: str) -> str:
        """Everything a kept state depends on: another file, context or llama.cpp does not fit it."""
        import llama_cpp

        stat = os.stat(path)
        opts = self.options
        return repr(
            (path, stat.st_size, stat.st_mtime_ns, self.context_length, opts.gpu_layers, opts.flash_attention)
            + (llama_cpp.__version__,)
        )

    def _install_throttle(self) -> None:
        """Every decode (prompt batches and single tokens) is followed by the throttle's rest."""
        import llama_cpp

        context = self._llm._ctx
        decode = context.decode

        def throttled(batch: Any) -> None:
            decode(batch)
            throttle = self._throttle
            if throttle is not None and throttle.active:
                # Metal runs asynchronously: wait for it, then rest while the GPU is idle.
                llama_cpp.llama_synchronize(context.ctx)
                throttle.rest()

        context.decode = throttled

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
        throttle: Throttle | None = None,
        keep: Keep | None = None,
    ) -> Iterator[Event]:
        """Token-level loop: the token budget is enforced on tokens (not on decoded text) and
        text is decoded incrementally, so invalid or partial UTF-8 can never stall the budget."""
        import llama_cpp
        from llama_cpp.llama_grammar import LlamaGrammar

        grammar = LlamaGrammar.from_json_schema(json_schema, verbose=False) if json_schema else None
        if self.options.seed >= 0:
            # Each reply starts from the same sampler state: same prompt + settings -> same reply.
            self._llm.set_seed(self.options.seed)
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
        self._throttle = throttle
        if throttle is not None:
            throttle.resume()
        if not self._read_ahead(prompt, fitted, keep, cancelled):
            yield Finished("cancelled", len(prompt), 0)
            return
        if grammar is not None:
            self._check_grammar_last()
        for token in self._llm.generate(
            prompt,
            top_k=params.top_k,
            top_p=params.top_p,
            min_p=self.options.min_p,
            repeat_penalty=self.options.repeat_penalty,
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

    def _lasting_tokens(self, messages: list[dict[str, str]], prompt: list[int]) -> int:
        """How much of ``prompt`` the next prompt of this chat, which goes on from ``messages``, will
        start with. Measured on the template itself: templates write the newest turn differently
        from earlier ones, and the last token of a text can depend on what follows it."""
        later = [
            *messages,
            {"role": "assistant", "content": "0"},
            {"role": "user", "content": "0"},
        ]
        text = self._format(later).prompt
        other = self._llm.tokenize(text.encode("utf-8"), add_bos=True, special=True)
        same = 0
        for a, b in zip(prompt, other, strict=False):
            if a != b:
                break
            same += 1
        return min(same, len(prompt) - 1)

    def _read_ahead(
        self, prompt: list[int], messages: list[dict[str, str]], keep: Keep | None, cancelled: Callable[[], bool]
    ) -> bool:
        """Read ``prompt`` as far as later prompts will repeat it, going on from the furthest point
        that is still known: in memory, or in a file (``keep``). ``generate`` then reads the rest.
        False: cancelled."""
        import llama_cpp

        llm = self._llm
        marks = self._can_mark()
        if keep is None and not marks:
            return True  # `generate` itself goes back to where the prompts differ
        lasting = self._lasting_tokens(messages, prompt)
        to_file = self._lasting_tokens(keep.messages, prompt) if keep is not None else 0
        self._go_back(prompt)
        files = saved = None
        if keep is not None:
            fixed = all(m["role"] == "system" for m in keep.messages)
            files = StateFiles(keep.directory, self._model_tag, fixed=fixed)
            saved = files.find(prompt)
            if saved is not None and saved.tokens > llm.n_tokens and not self._load(saved, prompt):
                files.discard(saved)
                saved = None
            elif saved is not None:
                files.used(saved)
        for stop in sorted({to_file, lasting} if marks else {to_file}):
            while llm.n_tokens < stop:
                if cancelled():
                    return False
                llm.eval(prompt[llm.n_tokens : min(stop, llm.n_tokens + llm.n_batch)])
            if llm.n_tokens != stop or stop == 0:
                continue  # already past it
            if files is not None and stop == to_file and stop - (saved.tokens if saved else 0) >= MIN_NEW_TOKENS:
                read_tokens = prompt[:stop]

                def write(path: str) -> bool:
                    data = (llama_cpp.llama_token * len(read_tokens))(*read_tokens)
                    return bool(
                        llama_cpp.llama_state_seq_save_file(
                            llm._ctx.ctx, os.fsencode(path), 0, data, len(read_tokens)
                        )
                    )

                files.save(read_tokens, write, saved)
            if marks:
                self._mark()
        return True

    def _can_mark(self) -> bool:
        import llama_cpp

        model = self._llm._model.model
        return bool(llama_cpp.llama_model_is_recurrent(model) or llama_cpp.llama_model_is_hybrid(model))

    def _mark(self) -> None:
        """Remember this point: a copy of the part of the model's memory that has no history."""
        import llama_cpp

        at, ctx = self._llm.n_tokens, self._llm._ctx.ctx
        if any(tokens == at for tokens, _ in self._marks):
            return
        flags = llama_cpp.LLAMA_STATE_SEQ_FLAGS_PARTIAL_ONLY
        size = llama_cpp.llama_state_seq_get_size_ext(ctx, 0, flags)
        data = (ctypes.c_uint8 * size)()
        if size and llama_cpp.llama_state_seq_get_data_ext(ctx, data, size, 0, flags) == size:
            self._marks = [*self._marks[-(self.MAX_MARKS - 1) :], (at, data)]

    def _go_back(self, prompt: list[int]) -> None:
        """Leave in memory the longest beginning of ``prompt`` that can be gone on from."""
        import llama_cpp

        llm, ctx = self._llm, self._llm._ctx
        same = 0
        for a, b in zip(llm.input_ids[: llm.n_tokens].tolist(), prompt[:-1], strict=False):
            if a != b:
                break
            same += 1
        if 0 < llm.n_tokens == same:
            return
        self._marks = [mark for mark in self._marks if mark[0] <= same]
        if self._marks:
            at, data = self._marks[-1]
            flags = llama_cpp.LLAMA_STATE_SEQ_FLAGS_PARTIAL_ONLY
            if llama_cpp.llama_state_seq_set_data_ext(ctx.ctx, data, len(data), 0, flags) and ctx.kv_cache_seq_rm(
                0, at, -1
            ):
                llm.n_tokens = at
                llm._requires_eval = True
                return
        elif not self._can_mark() and same and ctx.kv_cache_seq_rm(-1, same, -1):
            llm.n_tokens = same
            llm._requires_eval = True
            return
        self._forget()

    def _load(self, saved: Saved, prompt: list[int]) -> bool:
        import llama_cpp

        llm = self._llm
        self._forget()
        tokens = (llama_cpp.llama_token * saved.tokens)()
        count = ctypes.c_size_t(0)
        read = llama_cpp.llama_state_seq_load_file(
            llm._ctx.ctx, os.fsencode(saved.path), 0, tokens, saved.tokens, ctypes.byref(count)
        )
        if not read or list(tokens[: count.value]) != prompt[: saved.tokens]:
            self._forget()
            return False
        llm.input_ids[: saved.tokens] = tokens
        llm.n_tokens = saved.tokens
        return True

    def _check_grammar_last(self) -> None:
        """Let the next ``generate`` pick each token first and ask the grammar about that one only:
        asking about the whole vocabulary costs tens of milliseconds of CPU for every token."""
        llm = self._llm
        build = type(llm)._init_sampler

        def once(*args: Any, grammar: Any = None, **kwargs: Any) -> Any:
            del llm._init_sampler
            return _GrammarSampler(llm, build(llm, *args, **kwargs), grammar)

        llm._init_sampler = once

    def _forget(self) -> None:
        self._marks = []
        self._llm._ctx.kv_cache_clear()  # type: ignore[no-untyped-call, unused-ignore]
        self._llm.reset()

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
        llm._ctx.kv_cache_clear()  # type: ignore[no-untyped-call, unused-ignore]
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
            llm._ctx.kv_cache_clear()  # type: ignore[no-untyped-call, unused-ignore]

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


def open_engine(
    engine: str, path: str, context_length: int, memory_limit_bytes: int, options: object = None
) -> tuple[Engine, float]:
    """Load ``path`` with ``engine``; ``options`` are that engine's options (validated first)."""
    started = time.monotonic()
    checked: LlamaCppOptions | MlxOptions
    if engine == "mlx":
        checked = mlx_options(options)
    elif engine == "llama_cpp":
        checked = llama_cpp_options(options)
    else:
        raise ValueError(f"unknown engine {engine!r}")
    if os.environ.get(FAKE_ENGINE_ENV) == "1":
        from lai_engines.fake import FakeEngine

        loaded_fake: Engine = FakeEngine(path, context_length, engine=engine, options=checked)
        return loaded_fake, time.monotonic() - started
    if isinstance(checked, MlxOptions):
        loaded: Engine = MlxEngine(path, context_length, memory_limit_bytes, checked)
    else:
        loaded = LlamaCppEngine(path, context_length, checked)
    return loaded, time.monotonic() - started
