"""The worker protocol end to end, against the scripted fake engine (no MLX / llama.cpp needed)."""

import json
import os
import resource
import time
import subprocess
import sys
import threading
from collections.abc import Iterator
from pathlib import Path
from typing import IO, Any

import pytest

from lai_engines.engines import ContextOverflow, fit_messages
from lai_engines.fake import approx_tokens
from lai_engines.worker import Worker

SRC = Path(__file__).resolve().parents[1] / "src"


class WorkerProc:
    def __init__(self, tmp: Path) -> None:
        read_fd, write_fd = os.pipe()
        self.log = (tmp / "engine.log").open("ab")
        env = {**os.environ, "PYTHONPATH": str(SRC), "LAI_ENGINES_FAKE": "1"}
        self.proc = subprocess.Popen(
            [sys.executable, "-m", "lai_engines.worker", "--event-fd", str(write_fd)],
            stdin=subprocess.PIPE,
            stdout=self.log,
            stderr=self.log,
            pass_fds=(write_fd,),
            env=env,
        )
        os.close(write_fd)
        self.events: IO[bytes] = os.fdopen(read_fd, "rb")

    def send(self, command: dict[str, Any]) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write((json.dumps(command) + "\n").encode())
        self.proc.stdin.flush()

    def next(self) -> dict[str, Any]:
        line = self.events.readline()
        assert line, "event pipe closed"
        return dict(json.loads(line))

    def close(self) -> None:
        if self.proc.poll() is None:
            self.proc.kill()
        self.proc.wait(10)
        self.events.close()
        self.log.close()


@pytest.fixture
def worker(tmp_path: Path) -> Iterator[WorkerProc]:
    w = WorkerProc(tmp_path)
    try:
        yield w
    finally:
        w.close()


def spec(tmp_path: Path, **values: Any) -> str:
    path = tmp_path / "fake-model.json"
    path.write_text(json.dumps(values))
    return str(path)


def load(worker: WorkerProc, path: str, context_length: int = 2048) -> dict[str, Any]:
    worker.send({"op": "load", "engine": "llama_cpp", "path": path, "context_length": context_length,
                 "memory_limit_bytes": 1 << 30})
    return worker.next()


def generate(worker: WorkerProc, gen_id: str, text: str, max_tokens: int = 64) -> None:
    worker.send({"op": "generate", "id": gen_id, "messages": [{"role": "user", "content": text}],
                 "temperature": 0.0, "top_p": 1.0, "top_k": 0, "max_tokens": max_tokens, "json_schema": None})


def test_hello_load_generate_count_and_bye(worker: WorkerProc, tmp_path: Path) -> None:
    hello = worker.next()
    assert hello == {"ev": "hello", "pid": worker.proc.pid}
    loaded = load(worker, spec(tmp_path, reply="hello world", stdout_noise=True))
    assert loaded["ev"] == "loaded" and loaded["context_length"] == 2048 and loaded["constrains_json"]
    generate(worker, "g1", "hi")
    chunks = []
    while (event := worker.next())["ev"] == "chunk":
        chunks.append(event["text"])
    assert "".join(chunks) == "hello world"
    assert event == {"ev": "done", "id": "g1", "finish_reason": "stop", "prompt_tokens": 1 + 4 + 2,
                     "completion_tokens": 4}
    worker.send({"op": "count", "id": "c1", "texts": ["abcd", ""]})
    assert worker.next() == {"ev": "counted", "id": "c1", "counts": [2, 0]}
    worker.send({"op": "count", "id": "c2", "messages": [{"role": "user", "content": "abc"}]})
    assert worker.next() == {"ev": "counted", "id": "c2", "tokens": 7}
    worker.send({"op": "shutdown"})
    assert worker.next() == {"ev": "bye"}
    assert worker.proc.wait(10) == 0
    # stdout noise went to the log, never to the event pipe
    assert "stdout noise" in (tmp_path / "engine.log").read_text()


def test_load_failure_and_second_load(worker: WorkerProc, tmp_path: Path) -> None:
    worker.next()
    failed = load(worker, str(tmp_path / "missing.json"))
    assert failed["ev"] == "load_failed" and "FileNotFoundError" in failed["error"]
    assert load(worker, spec(tmp_path))["ev"] == "loaded"
    again = load(worker, spec(tmp_path))
    assert again == {"ev": "load_failed", "error": "a model is already loaded in this worker"}


def test_a_reply_that_is_about_to_end_is_not_busy() -> None:
    """The core asks for the next reply as soon as it has the last event of the one before."""
    read_fd, write_fd = os.pipe()
    ending = Worker(write_fd)
    ending._gen_thread = threading.Thread(target=time.sleep, args=(0.05,))
    ending._gen_thread.start()
    assert not ending._busy()
    os.close(read_fd)


def test_busy_cancel_and_overflow(worker: WorkerProc, tmp_path: Path) -> None:
    worker.next()
    load(worker, spec(tmp_path, reply="abc", never_stop=True, token_delay=0.01), context_length=256)
    generate(worker, "g1", "go", max_tokens=100)
    assert worker.next()["ev"] == "chunk"
    generate(worker, "g2", "also")
    while (event := worker.next())["id"] != "g2":
        pass
    assert event == {"ev": "gen_failed", "id": "g2", "code": "CONFLICT", "error": "engine busy"}
    worker.send({"op": "cancel", "id": "g1"})
    while (event := worker.next())["ev"] == "chunk":
        pass
    assert event["ev"] == "done" and event["finish_reason"] == "cancelled"
    generate(worker, "g3", "x" * 2000, max_tokens=8)
    event = worker.next()
    assert event["ev"] == "gen_failed" and event["code"] == "CONTEXT_OVERFLOW"


def test_stdin_eof_ends_the_worker(worker: WorkerProc) -> None:
    worker.next()
    assert worker.proc.stdin is not None
    worker.proc.stdin.close()
    assert worker.proc.wait(10) == 0
    assert worker.events.readline() == b""


def test_count_without_model_and_generate_without_model(worker: WorkerProc) -> None:
    worker.next()
    worker.send({"op": "count", "id": "c", "texts": ["a"]})
    assert worker.next() == {"ev": "count_failed", "id": "c", "error": "no model"}
    generate(worker, "g", "hi")
    assert worker.next() == {"ev": "gen_failed", "id": "g", "code": "MODEL_NOT_LOADED", "error": "no model"}


def test_fit_messages_drops_oldest_but_keeps_system_and_latest() -> None:
    def count(messages: list[dict[str, str]]) -> int:
        return sum(approx_tokens(m["content"]) for m in messages)

    messages = [
        {"role": "system", "content": "s" * 9},
        {"role": "user", "content": "a" * 30},
        {"role": "assistant", "content": "b" * 30},
        {"role": "user", "content": "c" * 9},
    ]
    fitted, n = fit_messages(messages, count, 10)
    assert [m["content"][0] for m in fitted] == ["s", "c"] and n == 6
    with pytest.raises(ContextOverflow):
        fit_messages(messages, count, 5)


def test_sidecar_spec_reply_list_and_prompt_log(worker: WorkerProc, tmp_path: Path) -> None:
    worker.next()
    model = tmp_path / "tiny.gguf"
    model.write_bytes(b"GGUF\x00binary")
    log = tmp_path / "prompts.jsonl"
    (tmp_path / "tiny.gguf.fake.json").write_text(
        json.dumps({"replies": ["one", "two"], "reply": "rest", "prompt_log": str(log)}))
    assert load(worker, str(model))["ev"] == "loaded"
    answers = []
    for i, text in enumerate(["a", "b", "c"]):
        generate(worker, f"g{i}", text)
        chunks = []
        while (event := worker.next())["ev"] == "chunk":
            chunks.append(event["text"])
        answers.append("".join(chunks))
    assert answers == ["one", "two", "rest"]
    logged = [json.loads(line) for line in log.read_text().splitlines()]
    assert [entry["messages"] for entry in logged] == [[{"role": "user", "content": t}] for t in "abc"]
    assert not any(entry["json_schema"] for entry in logged)


def test_model_directory_spec_and_broken_file(worker: WorkerProc, tmp_path: Path) -> None:
    worker.next()
    broken = tmp_path / "broken.gguf"
    broken.write_bytes(b"GGUF\x00\xff\xfe")
    assert load(worker, str(broken))["ev"] == "load_failed"  # no sidecar: the file itself is no spec
    directory = tmp_path / "tiny-mlx"
    directory.mkdir()
    (directory / "fake.json").write_text(json.dumps({"reply": "mlx", "memory_bytes": 1 << 20}))
    assert load(worker, str(directory))["ev"] == "loaded"


def test_engine_options_reach_the_engine_and_are_checked(tmp_path: Path) -> None:
    log = tmp_path / "loads.jsonl"
    model = spec(tmp_path, reply="ok", load_log=str(log))
    llama = {"gpu_layers": 0, "batch_size": 128, "threads": 4, "flash_attention": True,
             "use_mmap": False, "min_p": 0.05, "repeat_penalty": 1.1, "seed": 42}
    mlx = {"cache_limit_mb": 64, "min_p": 0.1, "repetition_penalty": 1.2, "seed": 0}
    for engine, options in (("llama_cpp", llama), ("mlx", mlx), ("llama_cpp", None)):
        w = WorkerProc(tmp_path)
        try:
            w.next()
            w.send({"op": "load", "engine": engine, "path": model, "context_length": 2048,
                    "memory_limit_bytes": 1 << 30, "options": options})
            assert w.next()["ev"] == "loaded"
        finally:
            w.close()
    logged = [json.loads(line) for line in log.read_text().splitlines()]
    assert logged[0] == {"engine": "llama_cpp", "options": llama}
    assert logged[1] == {"engine": "mlx", "options": mlx}
    # No options: the engine's defaults (the same as the core's setting defaults).
    assert logged[2]["options"] == {"gpu_layers": -1, "batch_size": 512, "threads": 0, "flash_attention": False,
                                    "use_mmap": True, "min_p": 0.0, "repeat_penalty": 1.0, "seed": -1}

    bad: list[tuple[str, Any]] = [
        ("llama_cpp", {"gpu_layers": -2}),
        ("llama_cpp", {"batch_size": 8192}),
        ("llama_cpp", {"threads": True}),
        ("llama_cpp", {"min_p": "0.1"}),
        ("llama_cpp", {"cache_limit_mb": 64}),  # an MLX option is not a llama.cpp option
        ("mlx", {"repetition_penalty": 0.5}),
        ("mlx", {"seed": -2}),
        ("llama_cpp", {"seed": 2**31}),
        ("mlx", {"flash_attention": True}),
        ("mlx", ["not", "an", "object"]),
        ("whatever", {}),
    ]
    for engine, options in bad:
        w = WorkerProc(tmp_path)
        try:
            w.next()
            w.send({"op": "load", "engine": engine, "path": model, "context_length": 2048,
                    "memory_limit_bytes": 1 << 30, "options": options})
            failed = w.next()
            assert failed["ev"] == "load_failed" and "ValueError" in failed["error"], (engine, options, failed)
        finally:
            w.close()
    assert len(log.read_text().splitlines()) == 3  # refused before anything was loaded


# --------------------------------------------------------------------------- inference pacing


def timed_generation(worker: WorkerProc, gen_id: str, max_tokens: int, pace_ms: int,
                     change: tuple[int, int] | None = None) -> tuple[list[float], dict[str, Any]]:
    """Generate with a pause of ``pace_ms`` between steps; returns chunk arrival times and ``done``.
    ``change`` = (after this many chunks, new pause) sends a ``pace`` command mid-generation."""
    worker.send({"op": "generate", "id": gen_id, "messages": [{"role": "user", "content": "go"}],
                 "temperature": 0.0, "top_p": 1.0, "top_k": 0, "max_tokens": max_tokens, "json_schema": None,
                 "pace_ms": pace_ms})
    times: list[float] = []
    while (event := worker.next())["ev"] == "chunk":
        times.append(time.monotonic())
        if change is not None and len(times) == change[0]:
            worker.send({"op": "pace", "id": gen_id, "pace_ms": change[1]})
    assert event["ev"] == "done", event
    return times, event


def test_pacing_spaces_steps_and_can_change_mid_generation(worker: WorkerProc, tmp_path: Path) -> None:
    worker.next()
    load(worker, spec(tmp_path, reply="abc", never_stop=True))
    times, done = timed_generation(worker, "g0", 10, 0)
    assert "paused_ms" not in done and done["completion_tokens"] == 10
    times, done = timed_generation(worker, "g1", 10, 50)
    gaps = [b - a for a, b in zip(times, times[1:])]
    assert min(gaps) >= 0.045, gaps  # chunks are spaced, not buffered and sent in a burst
    assert done["paused_ms"] >= 9 * 45 and done["completion_tokens"] == 10
    # Faster under the same generation once the pressure drops.
    times, done = timed_generation(worker, "g2", 12, 200, change=(2, 0))
    gaps = [b - a for a, b in zip(times, times[1:])]
    assert gaps[0] >= 0.18 and max(gaps[3:]) < 0.1, gaps
    # Out-of-range or malformed pauses are clamped / ignored, never trusted.
    _, done = timed_generation(worker, "g3", 2, "9" * 4)  # type: ignore[arg-type]
    assert "paused_ms" not in done
    worker.send({"op": "pace", "id": "no-such-generation", "pace_ms": 100})  # ignored


def test_cancel_ends_a_pause_at_once(worker: WorkerProc, tmp_path: Path) -> None:
    worker.next()
    load(worker, spec(tmp_path, reply="abc", never_stop=True))
    worker.send({"op": "generate", "id": "g1", "messages": [{"role": "user", "content": "go"}],
                 "temperature": 0.0, "top_p": 1.0, "top_k": 0, "max_tokens": 100, "json_schema": None,
                 "pace_ms": 1000})
    assert worker.next()["ev"] == "chunk"  # now pausing for a second
    started = time.monotonic()
    worker.send({"op": "cancel", "id": "g1"})
    done = worker.next()
    assert done["ev"] == "done" and done["finish_reason"] == "cancelled"
    assert time.monotonic() - started < 0.5
    # The engine and its state are fine afterwards.
    generate(worker, "g2", "hi", max_tokens=3)
    while (event := worker.next())["ev"] == "chunk":
        pass
    assert event["ev"] == "done" and event["completion_tokens"] == 3


def test_pacing_lowers_the_engines_cpu_use(tmp_path: Path) -> None:
    """The pause suspends the engine: the same work is spread over more time, so the engine's CPU
    utilization (CPU time / wall time) falls. Output buffering would leave it at ~100 %."""
    model = spec(tmp_path, reply="abc", never_stop=True, token_work=0.02)
    results = {}
    for pace in (0, 60):
        before = resource.getrusage(resource.RUSAGE_CHILDREN)
        w = WorkerProc(tmp_path)
        try:
            w.next()
            assert load(w, model)["ev"] == "loaded"
            started = time.monotonic()
            times, done = timed_generation(w, "g", 15, pace)
            wall = time.monotonic() - started
            w.send({"op": "shutdown"})
            while w.next()["ev"] != "bye":
                pass
            w.proc.wait(10)
        finally:
            w.close()
        after = resource.getrusage(resource.RUSAGE_CHILDREN)
        cpu = (after.ru_utime + after.ru_stime) - (before.ru_utime + before.ru_stime)
        results[pace] = (cpu, wall, cpu / wall)
    (cpu0, wall0, util0), (cpu1, wall1, util1) = results[0], results[60]
    assert wall1 > wall0 + 15 * 0.05
    assert cpu1 < cpu0 * 1.5  # the same work, not more
    assert util1 < util0 * 0.6, results


def test_low_duty_spreads_the_same_work_over_more_time(tmp_path: Path) -> None:
    """``duty_percent`` (the effort setting) keeps the engine busy for that share of the time."""
    model = spec(tmp_path, reply="abc", never_stop=True, token_work=0.02)
    w = WorkerProc(tmp_path)
    try:
        w.next()
        assert load(w, model)["ev"] == "loaded"
        walls: dict[int, float] = {}
        for duty in (100, 25):
            started = time.monotonic()
            w.send({"op": "generate", "id": f"d{duty}", "messages": [{"role": "user", "content": "go"}],
                    "temperature": 0.0, "top_p": 1.0, "top_k": 0, "max_tokens": 15, "json_schema": None,
                    "duty_percent": duty})
            while (event := w.next())["ev"] == "chunk":
                pass
            walls[duty] = time.monotonic() - started
            assert event["completion_tokens"] == 15
            assert ("rested_ms" in event) == (duty < 100)
        # 15 steps x 20 ms of work at 25 % -> at least 3 x as much rest as work.
        assert event["rested_ms"] >= 15 * 20 * 3 * 0.9
        assert walls[25] > walls[100] * 2.5, walls
    finally:
        w.close()


def test_duty_is_clamped() -> None:
    from lai_engines.worker import clamp_duty

    assert [clamp_duty(v) for v in (None, "50", True, 0, 35, 500)] == [100, 100, 100, 5, 35, 100]
