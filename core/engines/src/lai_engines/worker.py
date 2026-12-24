"""Engine worker process: hosts exactly one model, isolated from the core process.

Started by the core's ``SubprocessEngineHost`` (Rust, ``lai-infra-models``) as
``python -m lai_engines.worker --event-fd N``. Commands arrive as JSON lines on stdin; events are
written as JSON lines to the inherited pipe ``N`` (stdout is redirected to stderr so that library
prints can never corrupt the protocol). If stdin closes — the core exited or crashed — the worker
exits, so a model never outlives its core.

Commands: ``load``, ``generate``, ``count``, ``embed``, ``cancel``, ``shutdown``.
Events:   ``hello``, ``loaded``, ``load_failed``, ``chunk``, ``done``, ``gen_failed``, ``counted``,
          ``count_failed``, ``embedded``, ``embed_failed``, ``bye``.

A worker loaded with ``"mode": "embedding"`` hosts an embedding model: it answers ``embed`` (one
vector per text, run on a thread and cancellable with ``cancel``) and nothing else.

``count`` uses only the tokenizer and chat template (never the KV cache), so it is answered
immediately on the command thread, even while a generation runs.
"""

import argparse
import json
import os
import sys
import threading
import time
import traceback
from typing import Any

from lai_engines.engines import (
    Cancelled,
    ContextOverflow,
    Embedder,
    Engine,
    Finished,
    GenParams,
    Keep,
    Throttle,
    open_embedder,
    open_engine,
)


#: The longest pause between two generation steps (the core's ``MAX_TOKEN_PAUSE_MS``).
MAX_PACE_MS = 1000


def clamp_pace(value: object) -> int:
    """A pause in ms from the core: an integer, clamped to 0..MAX_PACE_MS; anything else is 0."""
    if isinstance(value, bool) or not isinstance(value, int):
        return 0
    return max(0, min(MAX_PACE_MS, value))


def clamp_duty(value: object) -> int:
    """The engine's share of the time in percent: an integer, clamped to 5..100; else 100."""
    if isinstance(value, bool) or not isinstance(value, int):
        return 100
    return max(5, min(100, value))


class Worker:
    def __init__(self, event_fd: int) -> None:
        self._out = os.fdopen(event_fd, "w", encoding="utf-8", buffering=1)
        self._out_lock = threading.Lock()
        self._engine: Engine | None = None
        self._embedder: Embedder | None = None
        self._gen_thread: threading.Thread | None = None
        self._cancel: dict[str, threading.Event] = {}
        #: Pause between generation steps, per running generation (ms; changed by ``pace``).
        self._pace: dict[str, int] = {}
        #: Share of the time the engine may work, per running generation (percent; ``pace``).
        self._duty: dict[str, int] = {}
        self._pace_lock = threading.Lock()
        self._engine_lock = threading.Lock()

    def emit(self, event: dict[str, Any]) -> None:
        line = json.dumps(event, ensure_ascii=False)
        with self._out_lock:
            self._out.write(line + "\n")
            self._out.flush()

    # ----------------------------------------------------------------- commands

    def load(self, cmd: dict[str, Any]) -> None:
        if self._engine is not None or self._embedder is not None:
            self.emit({"ev": "load_failed", "error": "a model is already loaded in this worker"})
            return
        if cmd.get("mode") == "embedding":
            try:
                embedder, seconds = open_embedder(str(cmd["engine"]), str(cmd["path"]), int(cmd["context_length"]))
            except Exception as exc:  # noqa: BLE001
                traceback.print_exc(file=sys.stderr)
                self.emit({"ev": "load_failed", "error": f"{type(exc).__name__}: {exc}"[:2000]})
                return
            self._embedder = embedder
            self.emit(
                {
                    "ev": "loaded",
                    "load_seconds": seconds,
                    "context_length": embedder.context_length,
                    "constrains_json": False,
                    "dimensions": embedder.dimensions,
                    "pooling": getattr(embedder, "pooling", None),
                }
            )
            return
        try:
            engine, seconds = open_engine(
                str(cmd["engine"]),
                str(cmd["path"]),
                int(cmd["context_length"]),
                int(cmd["memory_limit_bytes"]),
                cmd.get("options"),
            )
        except Exception as exc:  # noqa: BLE001 - reported to the core, which owns error mapping
            traceback.print_exc(file=sys.stderr)
            self.emit({"ev": "load_failed", "error": f"{type(exc).__name__}: {exc}"[:2000]})
            return
        self._engine = engine
        self.emit(
            {
                "ev": "loaded",
                "load_seconds": seconds,
                "context_length": engine.context_length,
                "constrains_json": engine.constrains_json,
            }
        )

    def count(self, cmd: dict[str, Any]) -> None:
        count_id = str(cmd["id"])
        engine = self._engine
        if engine is None:
            self.emit({"ev": "count_failed", "id": count_id, "error": "no model"})
            return
        try:
            if "texts" in cmd:
                counts = engine.count_texts([str(t) for t in cmd["texts"]])
                self.emit({"ev": "counted", "id": count_id, "counts": counts})
            else:
                messages = [{"role": str(m["role"]), "content": str(m["content"])} for m in cmd["messages"]]
                self.emit({"ev": "counted", "id": count_id, "tokens": engine.count(messages)})
        except Exception as exc:  # noqa: BLE001
            traceback.print_exc(file=sys.stderr)
            self.emit({"ev": "count_failed", "id": count_id, "error": f"{type(exc).__name__}: {exc}"[:2000]})

    def _busy(self) -> bool:
        """Whether a reply is still being made. A thread that has just sent its last event is only
        about to end: the core may ask for the next reply before it has."""
        thread = self._gen_thread
        if thread is not None:
            thread.join(timeout=0.2)
        return thread is not None and thread.is_alive()

    def generate(self, cmd: dict[str, Any]) -> None:
        gen_id = str(cmd["id"])
        engine = self._engine
        if engine is None:
            self.emit({"ev": "gen_failed", "id": gen_id, "code": "MODEL_NOT_LOADED", "error": "no model"})
            return
        if self._busy():
            self.emit({"ev": "gen_failed", "id": gen_id, "code": "CONFLICT", "error": "engine busy"})
            return
        cancel = threading.Event()
        self._cancel[gen_id] = cancel
        params = GenParams(
            temperature=float(cmd["temperature"]),
            top_p=float(cmd["top_p"]),
            top_k=int(cmd["top_k"]),
            max_tokens=int(cmd["max_tokens"]),
        )
        messages = [{"role": str(m["role"]), "content": str(m["content"])} for m in cmd["messages"]]
        schema = cmd.get("json_schema")
        json_schema = str(schema) if schema else None
        keep: Keep | None = None
        if cmd.get("keep"):
            lasting = [{"role": str(m["role"]), "content": str(m["content"])} for m in cmd["keep"]["messages"]]
            keep = Keep(str(cmd["keep"]["dir"]), lasting)
        with self._pace_lock:
            self._pace[gen_id] = clamp_pace(cmd.get("pace_ms"))
            self._duty[gen_id] = clamp_duty(cmd.get("duty_percent"))

        def duty() -> int:
            with self._pace_lock:
                return self._duty.get(gen_id, 100)

        def run() -> None:
            paused = 0.0
            throttle = Throttle(duty, cancel.wait)  # a cancel ends a rest at once
            try:
                with self._engine_lock:
                    # The engines generate lazily: the next step is computed only when the loop
                    # asks for it, so waiting here suspends the engine itself (llama.cpp: no work
                    # at all; MLX: the one step it already queued finishes, then the GPU idles).
                    # The KV cache and the sampler state stay as they are.
                    for event in engine.generate(messages, params, cancel.is_set, json_schema, throttle, keep):
                        if isinstance(event, Finished):
                            done: dict[str, Any] = {
                                "ev": "done",
                                "id": gen_id,
                                "finish_reason": event.reason,
                                "prompt_tokens": event.prompt_tokens,
                                "completion_tokens": event.completion_tokens,
                            }
                            if paused > 0:
                                done["paused_ms"] = round(paused * 1000)
                            if throttle.rested > 0:
                                done["rested_ms"] = round(throttle.rested * 1000)
                            self.emit(done)
                        else:
                            self.emit({"ev": "chunk", "id": gen_id, "text": event.text})
                            with self._pace_lock:
                                pause = self._pace.get(gen_id, 0) / 1000
                            if pause > 0 and not cancel.is_set():
                                started = time.monotonic()
                                cancel.wait(pause)  # a cancel ends the pause at once
                                paused += time.monotonic() - started
                                throttle.resume()  # the pause was not engine work
            except ContextOverflow as exc:
                self.emit({"ev": "gen_failed", "id": gen_id, "code": "CONTEXT_OVERFLOW", "error": str(exc)})
            except Exception as exc:  # noqa: BLE001
                traceback.print_exc(file=sys.stderr)
                self.emit(
                    {"ev": "gen_failed", "id": gen_id, "code": "MODEL_ERROR", "error": f"{type(exc).__name__}: {exc}"[:2000]}
                )
            finally:
                self._cancel.pop(gen_id, None)
                with self._pace_lock:
                    self._pace.pop(gen_id, None)
                    self._duty.pop(gen_id, None)

        self._gen_thread = threading.Thread(target=run, name=f"gen-{gen_id[:8]}", daemon=True)
        self._gen_thread.start()

    def embed(self, cmd: dict[str, Any]) -> None:
        embed_id = str(cmd["id"])
        embedder = self._embedder
        if embedder is None:
            self.emit({"ev": "embed_failed", "id": embed_id, "error": "no embedding model"})
            return
        if self._busy():
            self.emit({"ev": "embed_failed", "id": embed_id, "error": "engine busy"})
            return
        cancel = threading.Event()
        self._cancel[embed_id] = cancel
        texts = [str(t) for t in cmd["texts"]]

        def run() -> None:
            try:
                with self._engine_lock:
                    vectors = embedder.embed(texts, cancel.is_set)
                self.emit({"ev": "embedded", "id": embed_id, "vectors": vectors})
            except Cancelled:
                self.emit({"ev": "embed_failed", "id": embed_id, "error": "cancelled", "cancelled": True})
            except Exception as exc:  # noqa: BLE001
                traceback.print_exc(file=sys.stderr)
                self.emit({"ev": "embed_failed", "id": embed_id, "error": f"{type(exc).__name__}: {exc}"[:2000]})
            finally:
                self._cancel.pop(embed_id, None)

        self._gen_thread = threading.Thread(target=run, name=f"embed-{embed_id[:8]}", daemon=True)
        self._gen_thread.start()

    def pace(self, cmd: dict[str, Any]) -> None:
        """Change the pause and the duty of a running generation (unknown ids are ignored)."""
        gen_id = str(cmd.get("id"))
        with self._pace_lock:
            if gen_id in self._pace:
                self._pace[gen_id] = clamp_pace(cmd.get("pace_ms"))
                self._duty[gen_id] = clamp_duty(cmd.get("duty_percent"))

    def cancel(self, cmd: dict[str, Any]) -> None:
        event = self._cancel.get(str(cmd["id"]))
        if event is not None:
            event.set()

    def shutdown(self) -> None:
        for event in list(self._cancel.values()):
            event.set()
        if self._gen_thread is not None:
            self._gen_thread.join(timeout=30)
        if self._engine is not None:
            with self._engine_lock:
                self._engine.close()
            self._engine = None
        if self._embedder is not None:
            with self._engine_lock:
                self._embedder.close()
            self._embedder = None
        self.emit({"ev": "bye"})

    # ----------------------------------------------------------------- loop

    def serve(self) -> int:
        self.emit({"ev": "hello", "pid": os.getpid()})
        for raw in sys.stdin:
            line = raw.strip()
            if not line:
                continue
            try:
                cmd = json.loads(line)
                op = cmd["op"]
            except (ValueError, KeyError, TypeError):
                print(f"worker: bad command {line[:200]!r}", file=sys.stderr)
                continue
            if op == "load":
                self.load(cmd)
            elif op == "generate":
                self.generate(cmd)
            elif op == "count":
                self.count(cmd)
            elif op == "embed":
                self.embed(cmd)
            elif op == "cancel":
                self.cancel(cmd)
            elif op == "pace":
                self.pace(cmd)
            elif op == "shutdown":
                self.shutdown()
                return 0
            else:
                print(f"worker: unknown op {op!r}", file=sys.stderr)
        # stdin closed: the core is gone.
        for event in list(self._cancel.values()):
            event.set()
        return 0


def main() -> int:
    parser = argparse.ArgumentParser(prog="lai-engine-worker")
    parser.add_argument("--event-fd", type=int, required=True)
    args = parser.parse_args()
    # Anything printed to stdout by native libraries goes to stderr (the engine log), never to the
    # event pipe.
    os.dup2(2, 1)
    sys.stdout = sys.stderr
    return Worker(args.event_fd).serve()


if __name__ == "__main__":
    sys.exit(main())
