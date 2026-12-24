"""A scripted, deterministic stand-in engine for tests on machines without MLX / llama.cpp.

Selected by ``LAI_ENGINES_FAKE=1`` in the worker's environment (see ``engines.open_engine``). The
"model path" is a JSON file describing the behaviour; a missing or unreadable file fails the load
like a broken model would::

    {
      "reply": "text the model answers",   # streamed in 3-character tokens
      "replies": ["first", "second"],      # answered in order, one per generation, then "reply"
      "never_stop": false,                 # repeat the reply until max_tokens or cancel
      "token_delay": 0.0,                  # seconds per token (sleeping: no CPU)
      "token_work": 0.0,                   # seconds of busy CPU work per token (benchmarks)
      "load_delay": 0.0,                   # seconds spent "loading"
      "fail_load": null,                   # message: the load raises RuntimeError
      "fail_generate": null,               # message: generation raises RuntimeError
      "stdout_noise": false,               # print to stdout (must land in the engine log)
      "constrains_json": true,
      "memory_bytes": 0,                   # resident bytes allocated at load (memory-cap tests)
      "prompt_log": null,                  # file: one JSON line per generation with its messages
      "embedding_dim": 32,                 # embedding mode: vector size
      "concepts": [["바다", "해변"]],       # embedding mode: words that share one direction
      "embed_delay": 0.0,                  # embedding mode: seconds per text
      "fail_embed": null,                  # embedding mode: message: embed raises RuntimeError
      "load_log": null                     # file: one JSON line per load with engine and options
    }

The spec of a model directory (MLX layout) is its ``fake.json``; the spec of a model file is the
sidecar ``<file>.fake.json`` when it exists, else the file itself. That lets the core discover
structurally real model files and still load them with the fake engine.

Token counting mirrors the core's ``ScriptedLM`` (about one token per 3 characters, never zero for
non-empty text; 4 tokens of template per message plus 2 for the generation prompt), and prompts go
through the same ``fit_messages`` trimming as the real engines, so context overflow is real.
"""

import itertools
import json
import math
import time
import zlib
from collections.abc import Callable, Iterator
from dataclasses import asdict
from pathlib import Path
from typing import Any

from lai_engines.engines import (
    Cancelled,
    Event,
    Finished,
    GenParams,
    Keep,
    LlamaCppOptions,
    MlxOptions,
    Piece,
    Throttle,
    fit_messages,
)

TOKEN_CHARS = 3


def approx_tokens(text: str) -> int:
    return max(1, math.ceil(len(text) / TOKEN_CHARS)) if text else 0


def split_tokens(text: str) -> list[str]:
    return [text[i : i + TOKEN_CHARS] for i in range(0, len(text), TOKEN_CHARS)]


def busy(seconds: float) -> None:
    """Burn CPU for ``seconds`` of process CPU time (a stand-in for one decode step)."""
    end = time.process_time() + seconds
    x = 0
    while time.process_time() < end:
        x = (x * 31 + 7) % 1_000_003


def spec_path(path: str) -> Path:
    model = Path(path)
    if model.is_dir():
        return model / "fake.json"
    sidecar = Path(path + ".fake.json")
    return sidecar if sidecar.is_file() else model


class FakeEngine:
    def __init__(self, path: str, context_length: int, engine: str = "", options: object = None) -> None:
        raw = json.loads(spec_path(path).read_text(encoding="utf-8"))
        if not isinstance(raw, dict):
            raise ValueError("fake model spec is not a JSON object")
        self._spec: dict[str, Any] = raw
        if raw.get("load_log"):
            entry = {"engine": engine, "options": asdict(options) if isinstance(options, (LlamaCppOptions, MlxOptions)) else None}
            with open(str(raw["load_log"]), "a", encoding="utf-8") as log:
                log.write(json.dumps(entry) + "\n")
        if raw.get("stdout_noise"):
            print("fake engine: loading (stdout noise)", flush=True)
        time.sleep(float(raw.get("load_delay") or 0.0))
        if raw.get("fail_load"):
            raise RuntimeError(str(raw["fail_load"]))
        self.context_length = context_length
        self.constrains_json = bool(raw.get("constrains_json", True))
        self._replies: list[str] = [str(r) for r in raw.get("replies") or []]
        self._ballast = b"\x01" * int(raw.get("memory_bytes") or 0)  # touched, so resident
        self.closed = False
        self.dimensions = int(raw.get("embedding_dim") or 32)
        self.pooling = "fake"
        self._concepts: list[list[str]] = [[str(w).lower() for w in group] for group in raw.get("concepts") or []]

    def count(self, messages: list[dict[str, str]]) -> int:
        return sum(approx_tokens(m["content"]) + 4 for m in messages) + 2

    def count_texts(self, texts: list[str]) -> list[int]:
        return [approx_tokens(t) for t in texts]

    def generate(
        self,
        messages: list[dict[str, str]],
        params: GenParams,
        cancelled: Callable[[], bool],
        json_schema: str | None = None,
        throttle: Throttle | None = None,
        keep: Keep | None = None,
    ) -> Iterator[Event]:
        spec = self._spec
        if spec.get("fail_generate"):
            raise RuntimeError(str(spec["fail_generate"]))
        reserve = min(params.max_tokens, self.context_length // 2)
        _, prompt_tokens = fit_messages(messages, self.count, self.context_length - reserve)
        max_tokens = min(params.max_tokens, self.context_length - prompt_tokens)
        if spec.get("prompt_log"):
            with open(str(spec["prompt_log"]), "a", encoding="utf-8") as log:
                log.write(json.dumps({"messages": messages, "json_schema": json_schema is not None},
                                     ensure_ascii=False) + "\n")
        reply = self._replies.pop(0) if self._replies else str(spec.get("reply") or "ok")
        pieces = split_tokens(reply)
        source: Iterator[str] = itertools.cycle(pieces) if spec.get("never_stop") else iter(pieces)
        delay = float(spec.get("token_delay") or 0.0)
        work = float(spec.get("token_work") or 0.0)
        if spec.get("stdout_noise"):
            print("fake engine: generating (stdout noise)", flush=True)
        produced = 0
        reason = "stop"
        if throttle is not None:
            throttle.resume()
        for piece in source:
            if delay:
                time.sleep(delay)
            if work:
                busy(work)
            if throttle is not None:
                throttle.rest()
            if cancelled():
                reason = "cancelled"
                break
            if produced >= max_tokens:
                reason = "length"
                break
            produced += 1
            yield Piece(piece)
        yield Finished(reason, prompt_tokens, produced)

    def embed(self, texts: list[str], cancelled: Callable[[], bool]) -> list[list[float]]:
        """Deterministic vectors: one direction per concept group a text mentions (so paraphrases
        that share no words still meet), plus hashed character bigrams."""
        spec = self._spec
        if spec.get("fail_embed"):
            raise RuntimeError(str(spec["fail_embed"]))
        delay = float(spec.get("embed_delay") or 0.0)
        out: list[list[float]] = []
        dim = self.dimensions
        n_concepts = min(len(self._concepts), dim - 1)
        for text in texts:
            if delay:
                time.sleep(delay)
            if cancelled():
                raise Cancelled()
            lowered = text.lower()
            vector = [0.0] * dim
            for i, group in enumerate(self._concepts[:n_concepts]):
                if any(word in lowered for word in group):
                    vector[i] += 4.0
            compact = "".join(lowered.split())
            span = dim - n_concepts
            for a, b in zip(compact, compact[1:]):
                vector[n_concepts + zlib.crc32((a + b).encode("utf-8")) % span] += 1.0
            out.append(vector)
        return out

    def close(self) -> None:
        self.closed = True
