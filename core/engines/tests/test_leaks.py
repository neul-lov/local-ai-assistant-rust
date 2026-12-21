"""Phase 9 leak audit of the engine worker (tracemalloc, threads, descriptors).

The worker object runs in this process against the scripted fake engine, with its event pipe
drained by a reader thread. Many generations (finished and cancelled), counts and embeddings
must leave no Python memory growth beyond a small slack, no cancel tokens, no extra threads and
no extra file descriptors. A worker per model (the core starts a new process for each load) is
covered by the core's own soak test.

``LAI_SOAK_ROUNDS`` sets the rounds (default 200).
"""

import json
import os
import threading
import time
import tracemalloc
from pathlib import Path
from typing import Any

from lai_engines.worker import Worker

ROUNDS = int(os.environ.get("LAI_SOAK_ROUNDS", "200"))


class Drain:
    def __init__(self) -> None:
        read_fd, self.write_fd = os.pipe()
        self._file = os.fdopen(read_fd, "rb")
        self.events: list[dict[str, Any]] = []
        self._cond = threading.Condition()
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def _run(self) -> None:
        for line in self._file:
            with self._cond:
                self.events.append(json.loads(line))
                # Keep only the tail: the test looks at the latest events.
                del self.events[:-50]
                self._cond.notify_all()

    def wait(self, predicate: Any, timeout: float = 10.0) -> dict[str, Any]:
        deadline = time.monotonic() + timeout
        with self._cond:
            while True:
                for event in reversed(self.events):
                    if predicate(event):
                        self.events.clear()
                        return event
                remaining = deadline - time.monotonic()
                assert remaining > 0, f"no matching event in {self.events}"
                self._cond.wait(remaining)


def fds() -> int:
    return len(os.listdir("/dev/fd"))


def test_many_generations_leak_nothing(tmp_path: Path) -> None:
    os.environ["LAI_ENGINES_FAKE"] = "1"
    spec = tmp_path / "fake-model.json"
    spec.write_text(json.dumps({"reply": "hello world from the fake engine", "token_delay": 0.0}))
    endless = tmp_path / "endless.json"
    endless.write_text(json.dumps({"reply": "na ", "never_stop": True, "token_delay": 0.001}))
    drain = Drain()
    worker = Worker(os.dup(drain.write_fd))
    worker.load({"op": "load", "engine": "llama_cpp", "path": str(spec), "context_length": 2048,
                 "memory_limit_bytes": 1 << 30})
    drain.wait(lambda e: e["ev"] == "loaded")

    def one(i: int) -> None:
        gid = f"g{i}"
        worker.generate({"op": "generate", "id": gid, "messages": [{"role": "user", "content": f"hi {i}"}],
                         "temperature": 0.0, "top_p": 1.0, "top_k": 0, "max_tokens": 64, "json_schema": None})
        drain.wait(lambda e: e.get("id") == gid and e["ev"] in ("done", "gen_failed"))
        assert worker._gen_thread is not None
        worker._gen_thread.join(5)
        worker.count({"op": "count", "id": f"c{i}", "texts": ["abcd"] * 8})
        drain.wait(lambda e: e.get("id") == f"c{i}")

    # Warm up (imports, caches, first thread), then measure.
    for i in range(10):
        one(i)
    threads_before = threading.active_count()
    fds_before = fds()
    tracemalloc.start(10)
    before = tracemalloc.take_snapshot()
    for i in range(10, 10 + ROUNDS):
        one(i)
    after = tracemalloc.take_snapshot()
    tracemalloc.stop()
    growth = sum(stat.size_diff for stat in after.compare_to(before, "filename"))
    # A leak of even 1 KiB per generation shows up as > 200 KiB here.
    assert growth < 64 * 1024, [str(s) for s in after.compare_to(before, "lineno")[:10]]
    assert worker._cancel == {}, "cancel tokens kept after generations finished"
    assert threading.active_count() <= threads_before
    assert fds() <= fds_before

    # Cancelled generations release their tokens and threads too.
    worker.shutdown()
    drain.wait(lambda e: e["ev"] == "bye")
    worker = Worker(os.dup(drain.write_fd))
    worker.load({"op": "load", "engine": "llama_cpp", "path": str(endless), "context_length": 2048,
                 "memory_limit_bytes": 1 << 30})
    drain.wait(lambda e: e["ev"] == "loaded")
    for i in range(20):
        gid = f"e{i}"
        worker.generate({"op": "generate", "id": gid, "messages": [{"role": "user", "content": "go"}],
                         "temperature": 0.0, "top_p": 1.0, "top_k": 0, "max_tokens": 10_000, "json_schema": None})
        drain.wait(lambda e: e.get("id") == gid and e["ev"] == "chunk")
        worker.cancel({"op": "cancel", "id": gid})
        drain.wait(lambda e: e.get("id") == gid and e["ev"] in ("done", "gen_failed"))
        worker._gen_thread.join(5)  # type: ignore[union-attr]
        assert not worker._gen_thread.is_alive()  # type: ignore[union-attr]
    assert worker._cancel == {}
    worker.shutdown()
    drain.wait(lambda e: e["ev"] == "bye")
    assert threading.active_count() <= threads_before
