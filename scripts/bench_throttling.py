#!/usr/bin/env python3
"""Benchmark resource-aware inference pacing (the Resource Governor's pause between steps).

For each pause (the governor's levels: 0, 15, 60, 200 ms by default) one engine worker loads the
model, generates ``--tokens`` tokens with that pause, and exits. Reported per pause:

* tokens and wall time, tokens per second;
* the worker's CPU time (``getrusage`` of the finished child: exact, includes model loading) and
  its CPU utilization over the generation (CPU seconds / wall seconds);
* the gaps between streamed chunks (they show that tokens are paced, not buffered).

What it can and cannot show:

* With the fake engine (default) each step burns ``--work`` seconds of CPU, so the numbers show
  the mechanism: the same work spread over more time, lower utilization.
* With a real model (``--engine mlx|llama_cpp --model PATH``, on the Mac) CPU time is measured the
  same way. GPU (Metal) time is **not** measured here: macOS has no supported per-process GPU
  counter. Watch ``sudo powermetrics --samplers gpu_power -i 500`` (GPU active residency) while
  it runs to see the GPU idle during pauses. Nothing is estimated.

Usage::

    scripts/bench_throttling.py                          # fake engine, no model needed
    scripts/bench_throttling.py --engine llama_cpp --model ~/models/gemma.gguf --tokens 128
    scripts/bench_throttling.py --json results.json
"""

from __future__ import annotations

import argparse
import json
import os
import resource
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import IO, Any

ROOT = Path(__file__).resolve().parents[1]
ENGINES_SRC = ROOT / "core" / "engines" / "src"


class Worker:
    def __init__(self, fake: bool, log: IO[bytes]) -> None:
        read_fd, write_fd = os.pipe()
        env = {**os.environ, "PYTHONPATH": str(ENGINES_SRC)}
        if fake:
            env["LAI_ENGINES_FAKE"] = "1"
        self.proc = subprocess.Popen(
            [sys.executable, "-m", "lai_engines.worker", "--event-fd", str(write_fd)],
            stdin=subprocess.PIPE, stdout=log, stderr=log, pass_fds=(write_fd,), env=env,
        )
        os.close(write_fd)
        self.events = os.fdopen(read_fd, "rb")

    def send(self, command: dict[str, Any]) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write((json.dumps(command) + "\n").encode())
        self.proc.stdin.flush()

    def next(self) -> dict[str, Any]:
        line = self.events.readline()
        if not line:
            raise RuntimeError("the worker exited (see the engine log)")
        return dict(json.loads(line))

    def close(self) -> None:
        if self.proc.poll() is None:
            self.send({"op": "shutdown"})
            try:
                self.proc.wait(30)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(10)
        self.events.close()


def run_one(args: argparse.Namespace, model: str, pace: int, log: IO[bytes]) -> dict[str, Any]:
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    worker = Worker(args.engine == "fake", log)
    try:
        assert worker.next()["ev"] == "hello"
        engine = "llama_cpp" if args.engine == "fake" else args.engine
        worker.send({"op": "load", "engine": engine, "path": model, "context_length": args.context,
                     "memory_limit_bytes": args.memory_limit})
        loaded = worker.next()
        if loaded["ev"] != "loaded":
            raise RuntimeError(f"load failed: {loaded}")
        worker.send({"op": "generate", "id": f"bench-{pace}",
                     "messages": [{"role": "user", "content": args.prompt}],
                     "temperature": 0.0, "top_p": 1.0, "top_k": 0, "max_tokens": args.tokens,
                     "json_schema": None, "pace_ms": pace})
        started = time.monotonic()
        times: list[float] = []
        while (event := worker.next())["ev"] == "chunk":
            times.append(time.monotonic())
        wall = time.monotonic() - started
        if event["ev"] != "done":
            raise RuntimeError(f"generation failed: {event}")
    finally:
        worker.close()
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu = (after.ru_utime + after.ru_stime) - (before.ru_utime + before.ru_stime)
    gaps = [b - a for a, b in zip(times, times[1:])]
    tokens = int(event["completion_tokens"])
    return {
        "pace_ms": pace,
        "tokens": tokens,
        "wall_s": round(wall, 3),
        "tokens_per_s": round(tokens / wall, 2) if wall > 0 else None,
        "worker_cpu_s": round(cpu, 3),
        "cpu_utilization": round(cpu / wall, 3) if wall > 0 else None,
        "paused_ms": event.get("paused_ms", 0),
        "gap_median_ms": round(statistics.median(gaps) * 1000, 1) if gaps else None,
        "gap_min_ms": round(min(gaps) * 1000, 1) if gaps else None,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--engine", choices=["fake", "mlx", "llama_cpp"], default="fake")
    parser.add_argument("--model", help="model path (required unless --engine fake)")
    parser.add_argument("--tokens", type=int, default=40)
    parser.add_argument("--paces", default="0,15,60,200", help="pauses in ms, comma separated")
    parser.add_argument("--work", type=float, default=0.02, help="fake engine: CPU seconds per step")
    parser.add_argument("--context", type=int, default=4096)
    parser.add_argument("--memory-limit", type=int, default=15_000_000_000)
    parser.add_argument("--prompt", default="Write a long story about the sea.")
    parser.add_argument("--json", type=Path, help="also write the results here")
    args = parser.parse_args()
    paces = [int(p) for p in args.paces.split(",") if p.strip()]
    with tempfile.TemporaryDirectory() as tmp:
        if args.engine == "fake":
            model = str(Path(tmp) / "fake.json")
            Path(model).write_text(json.dumps({"reply": "abc", "never_stop": True, "token_work": args.work}))
        elif args.model:
            model = os.path.expanduser(args.model)
        else:
            parser.error("--model is required with a real engine")
        with open(Path(tmp) / "engine.log", "ab") as log:
            results = [run_one(args, model, pace, log) for pace in paces]
    header = f"{'pause':>6} {'tokens':>6} {'wall s':>8} {'tok/s':>7} {'cpu s':>7} {'cpu util':>8} {'gap ms':>7}"
    print(f"engine: {args.engine}" + (f" ({args.model})" if args.model else f" (fake, {args.work}s CPU per step)"))
    print(header)
    for r in results:
        print(f"{r['pace_ms']:>6} {r['tokens']:>6} {r['wall_s']:>8} {r['tokens_per_s']!s:>7} "
              f"{r['worker_cpu_s']:>7} {r['cpu_utilization']!s:>8} {r['gap_median_ms']!s:>7}")
    print("worker CPU time includes loading the model; GPU time is not measured (see --help).")
    if args.json:
        args.json.write_text(json.dumps({"engine": args.engine, "model": args.model, "results": results}, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
