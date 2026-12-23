#!/usr/bin/env python3
"""Repeatable resource and speed measurements of the running core (standard library only).

    python3 scripts/bench_core.py [--core PATH] [--json OUT] [--idle SECONDS] [--chunks N]

Starts the given ``lai-core`` (default: the release build of this checkout) on a throwaway data
folder with a cloud stand-in on 127.0.0.1, and reports:

* cold start: process start to the first answered ping, with an empty and with a filled database;
* memory of the core after the start and after chats (Linux: Pss, and the part that is not files; macOS: ps rss);
* idle: CPU time and thread wakeups of the core over ``--idle`` seconds, and how often the pressure
  helper was asked in that time (a stand-in helper answers);
* a chat turn: time to the first piece, the core's CPU time per streamed piece, frames sent;
* prompt sizes: what one chat turn and an agent task send to the model.

No provider, key, model or network is used. Compare two builds with ``--core old --core new``.
"""

import argparse
import json
import os
import shutil
import signal
import socket
import sqlite3
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent.parent
LINUX = sys.platform.startswith("linux")

# --------------------------------------------------------------------------- cloud stand-in


class Cloud:
    """Streams ``chunks`` pieces per answer, ``delay`` seconds apart; keeps the request bodies."""

    def __init__(self) -> None:
        self.bodies: list[dict[str, Any]] = []
        self.replies: list[str] = []
        self.chunks = 10
        self.burst = 1
        self.delay = 0.0
        outer = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: Any) -> None:
                pass

            def do_POST(self) -> None:
                size = int(self.headers.get("content-length") or 0)
                body = json.loads(self.rfile.read(size))
                outer.bodies.append(body)
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.send_header("connection", "close")
                self.end_headers()
                if outer.replies:
                    pieces = [outer.replies.pop(0)]
                else:
                    pieces = [f"조각{i} " for i in range(outer.chunks)]
                for start in range(0, len(pieces), outer.burst):
                    out = "".join(self.event({"content": p}, None) for p in pieces[start : start + outer.burst])
                    self.wfile.write(out.encode())
                    if outer.delay:
                        time.sleep(outer.delay)
                self.wfile.write((self.event({}, "stop") + "data: [DONE]\n\n").encode())
                self.close_connection = True

            @staticmethod
            def event(delta: dict[str, str], finish: str | None) -> str:
                choice = {"index": 0, "delta": delta, "finish_reason": finish}
                return "data: " + json.dumps({"id": "x", "choices": [choice]}) + "\n\n"

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.base_url = f"http://127.0.0.1:{self.server.server_address[1]}/v1"


# --------------------------------------------------------------------------- the core


class Client:
    def __init__(self, base: Path, timeout: float = 20.0) -> None:
        deadline = time.monotonic() + timeout
        while True:
            try:
                token = next((base / "run").glob("*token*")).read_text().strip()
                self.sock = socket.socket(socket.AF_UNIX)
                self.sock.connect(str(next((base / "run").glob("*.sock"))))
                break
            except (StopIteration, OSError):
                if time.monotonic() > deadline:
                    raise
                time.sleep(0.001)
        self.request("auth.hello", {"client_name": "bench", "client_version": "1", "token": token})

    def _read(self, size: int) -> bytes:
        out = b""
        while len(out) < size:
            got = self.sock.recv(size - len(out))
            if not got:
                raise ConnectionError("the core closed the connection")
            out += got
        return out

    def request(self, kind: str, payload: dict[str, Any], events: list[Any] | None = None) -> dict[str, Any]:
        rid = str(uuid.uuid4())
        frame = json.dumps(
            {
                "type": kind,
                "payload": payload,
                "protocol_version": 1,
                "request_id": rid,
                "timeout_ms": 300_000,
                "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000000Z", time.gmtime()),
            }
        ).encode()
        self.sock.sendall(struct.pack(">I", len(frame)) + frame)
        while True:
            message = json.loads(self._read(struct.unpack(">I", self._read(4))[0]))
            if events is not None and message["type"] in ("chat.delta", "agent.step"):
                events.append((time.perf_counter(), message))
            if message["request_id"] != rid or message["type"] in ("chat.delta", "agent.step", "agent.task"):
                continue
            if message["type"] == "error":
                raise RuntimeError(f"{kind}: {message['payload']}")
            return dict(message["payload"])


class Core:
    def __init__(self, binary: str, base: Path, helper_log: Path) -> None:
        self.base = base
        config = base.parent / "config.toml"
        config.write_text("[logging]\nstderr = false\n")
        env = {k: v for k, v in os.environ.items() if not k.startswith("LAI_")}
        env.update(
            LAI_ALLOW_NON_DARWIN="1",
            LAI_ENGINES_FAKE="1",
            LAI_ENGINE_PYTHON=sys.executable,
            PYTHONPATH=str(ROOT / "core/engines/src"),
            LAI_NATIVE_HELPER=str(base.parent / "helper.py"),
        )
        write_helper(base.parent / "helper.py", helper_log)
        started = time.perf_counter()
        self.process = subprocess.Popen(
            [binary, "serve", "--config", str(config), "--base-dir", str(base)],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        self.client = Client(base)
        self.client.request("system.ping", {"nonce": "bench"})
        self.start_ms = (time.perf_counter() - started) * 1000

    def stop(self) -> None:
        self.process.send_signal(signal.SIGTERM)
        self.process.wait(20)

    def cpu_seconds(self) -> float:
        if LINUX:
            # The CPU clock of the whole process, threads that have ended included.
            return float(time.clock_gettime((~self.process.pid << 3) | 2))
        out = subprocess.check_output(["ps", "-o", "cputime=", "-p", str(self.process.pid)], text=True)
        parts = [float(p) for p in out.strip().split(":")]
        return float(sum(p * 60**i for i, p in enumerate(reversed(parts))))

    def wakeups(self) -> dict[str, int]:
        """Voluntary context switches by thread: each is a sleep that ended (Linux only)."""
        out = {}
        if LINUX:
            for task in Path(f"/proc/{self.process.pid}/task").iterdir():
                try:
                    status = (task / "status").read_text()
                except OSError:
                    continue
                out[task.name] = int(status.split("\nvoluntary_ctxt_switches:")[1].split()[0])
        return out

    def wakeups_since(self, before: dict[str, int]) -> int:
        """A thread that ended in between is not counted."""
        return sum(n - before.get(thread, 0) for thread, n in self.wakeups().items())

    def memory_mb(self) -> dict[str, float]:
        if LINUX:
            rows = Path(f"/proc/{self.process.pid}/smaps_rollup").read_text().splitlines()
            values = {r.split(":")[0]: int(r.split()[1]) / 1024 for r in rows[1:]}
            return {"pss": round(values["Pss"], 1), "heap": round(values["Anonymous"], 1)}
        out = subprocess.check_output(["ps", "-o", "rss=", "-p", str(self.process.pid)], text=True)
        return {"rss": round(int(out) / 1024, 1)}

    def threads(self) -> int:
        return len(list(Path(f"/proc/{self.process.pid}/task").iterdir())) if LINUX else 0


def write_helper(path: Path, log: Path) -> None:
    fake = ROOT / "core/crates/lai-infra-screen/tests/fake_helper.py"
    path.write_text(
        f"#!{sys.executable}\n"
        "import runpy, sys\n"
        f"log = open({str(log)!r}, 'a', buffering=1)\n"
        "log.write('start\\n')\n"
        "class Tee:\n"
        "    def __init__(self, f): self.f = f\n"
        "    def __iter__(self): return self\n"
        "    def __next__(self):\n"
        "        line = self.readline()\n"
        "        if not line: raise StopIteration\n"
        "        return line\n"
        "    def readline(self):\n"
        "        line = self.f.readline()\n"
        "        if line: log.write('call\\n')\n"
        "        return line\n"
        "    def __getattr__(self, name): return getattr(self.f, name)\n"
        "sys.stdin = Tee(sys.stdin)\n"
        f"runpy.run_path({str(fake)!r}, run_name='__main__')\n"
    )
    path.chmod(0o755)


def fill(database: Path, sessions: int, per_session: int) -> None:
    """Rows a year of use would leave: conversations with their archive, and an audit log."""
    text = "오늘 회의에서 정한 내용을 정리하면 예산은 그대로 두고 일정은 한 주 미루기로 했어요. "
    now = "2026-12-01T00:00:00.000000Z"
    db = sqlite3.connect(database)
    db.execute("PRAGMA synchronous=OFF")
    for s in range(sessions):
        sid = str(uuid.UUID(int=(1 << 100) + s))
        db.execute(
            "INSERT INTO memory_sessions (id, title, created_at, updated_at) VALUES (?,?,?,?)",
            (sid, f"대화 {s}", now, now),
        )
        for i in range(per_session):
            role = "user" if i % 2 == 0 else "assistant"
            db.execute(
                "INSERT INTO memory_items (session_id, role, content, token_count, created_at) VALUES (?,?,?,?,?)",
                (sid, role, text * 4, 60, now),
            )
            db.execute(
                "INSERT INTO archive_events (event_uid, session_id, kind, role, trust, content, content_sha256,"
                " created_at) VALUES (?,?,'message',?,?,?,?,?)",
                (f"item:{sid}:{i}", sid, role, "user" if role == "user" else "model", text * 4, "0" * 64, now),
            )
    db.executemany(
        "INSERT INTO audit_log (occurred_at, event_type, actor, outcome) VALUES (?,?,?,?)",
        [(now, "chat.reply", "bench", "success")] * (sessions * per_session),
    )
    db.commit()
    db.close()


def percentile(values: list[float], q: float) -> float:
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(len(ordered) * q))]


def run(binary: str, idle: float, chunks: int, turns: int) -> dict[str, Any]:
    out: dict[str, Any] = {"core": binary, "binary_mb": round(os.path.getsize(binary) / 1e6, 1)}
    top = Path(tempfile.mkdtemp(prefix="laib-", dir="/tmp"))
    cloud = Cloud()
    helper_log = top / "helper.log"
    base = top / "b"
    try:
        starts = []
        for n in range(5):
            shutil.rmtree(base, ignore_errors=True)
            core = Core(binary, base, helper_log)
            starts.append(core.start_ms)
            if n < 4:
                core.stop()
        out["start_empty_ms"] = round(statistics.median(starts), 1)
        core.stop()
        database = next((base / "data").glob("*.sqlite3"))
        fill(database, 200, 100)
        out["database_mb"] = round(database.stat().st_size / 1e6, 1)
        starts = []
        for n in range(5):
            core = Core(binary, base, helper_log)
            starts.append(core.start_ms)
            if n < 4:
                core.stop()
        out["start_filled_ms"] = round(statistics.median(starts), 1)

        # idle
        time.sleep(4)
        out["memory_idle_mb"] = core.memory_mb()
        out["threads_idle"] = core.threads()
        calls = helper_log.read_text().count("call") if helper_log.exists() else 0
        cpu, wakes = core.cpu_seconds(), core.wakeups()
        time.sleep(idle)
        out["idle_cpu_ms_per_min"] = round((core.cpu_seconds() - cpu) * 1000 * 60 / idle, 1)
        out["idle_wakeups_per_min"] = round(core.wakeups_since(wakes) * 60 / idle, 1)
        now = helper_log.read_text().count("call") if helper_log.exists() else 0
        out["idle_helper_calls_per_min"] = round((now - calls) * 60 / idle, 1)

        # chat turns
        client = core.client
        values = {
            "routing.cloud_provider": "custom",
            "routing.cloud_base_url": cloud.base_url,
            "routing.cloud_model": "bench",
            "chat.tools_enabled": False,
        }
        client.request("settings.update", {"values": values})
        cloud.chunks = 1
        # What the app sends when its chat window opens, a moment before anyone can have typed.
        client.request("chat.presence", {"open": True})
        time.sleep(0.5)
        first, total, cpus = [], [], []
        session = None
        for n in range(turns):
            events: list[Any] = []
            cpu, begin = core.cpu_seconds(), time.perf_counter()
            payload: dict[str, Any] = {"text": f"러스트 소유권 규칙 {n} 설명해줘"}
            if session:
                payload["session_id"] = session
            reply = client.request("chat.send", payload, events)
            total.append((time.perf_counter() - begin) * 1000)
            first.append((events[0][0] - begin) * 1000)
            cpus.append((core.cpu_seconds() - cpu) * 1000)
            session = reply["session_id"]
        out["turn_first_piece_ms"] = {
            "first": round(first[0], 1),
            "p50": round(statistics.median(first[1:]), 1),
            "p95": round(percentile(first[1:], 0.95), 1),
        }
        out["turn_cpu_ms_p50"] = round(statistics.median(cpus[1:]), 1)

        # one long streamed answer: as fast as it goes, then at the speed of a real provider
        for name, delay, burst in (("fast", 0.0, 64), ("paced", 0.004, 2)):
            cloud.chunks, cloud.delay, cloud.burst = chunks, delay, burst
            # A new conversation each time: a long one would also be summed up, by more answers.
            session = client.request("chat.new_session", {"title": None})["session"]["id"]
            events = []
            cpu, wakes, begin = core.cpu_seconds(), core.wakeups(), time.perf_counter()
            reply = client.request("chat.send", {"text": "러스트 수명 길게 설명해줘", "session_id": session}, events)
            assert reply["text"] == "".join(f"조각{i} " for i in range(chunks)), "the reply was changed"
            assert "".join(m["payload"]["text"] for _, m in events) == reply["text"], "pieces were lost"
            out[f"stream_{name}"] = {
                "seconds": round(time.perf_counter() - begin, 3),
                "cpu_us_per_piece": round((core.cpu_seconds() - cpu) * 1e6 / chunks, 1),
                "wakeups_per_piece": round(core.wakeups_since(wakes) / chunks, 2),
                "frames": len(events),
            }
        cloud.chunks, cloud.delay, cloud.burst = 1, 0.0, 1

        # list and dashboard requests the app sends again and again
        polls: tuple[tuple[str, dict[str, Any]], ...] = (
            ("dashboard.snapshot", {}),
            ("chat.sessions", {"limit": 50}),
            ("chat.history", {"limit": 100}),
            ("model.list", {}),
        )
        for kind, payload in polls:
            client.request(kind, payload)
            times, cpu = [], core.cpu_seconds()
            for _ in range(30):
                begin = time.perf_counter()
                client.request(kind, payload)
                times.append((time.perf_counter() - begin) * 1000)
            out[kind] = {
                "ms_p50": round(statistics.median(times), 2),
                "cpu_ms": round((core.cpu_seconds() - cpu) * 1000 / 30, 2),
            }

        # an agent task of five tool calls: prompt bytes per step
        cloud.bodies.clear()
        call = {"thought": "확인", "action": "call_tool", "tool": "current_time", "arguments": {}, "answer": ""}
        cloud.replies = [json.dumps({**call, "arguments": {}}, ensure_ascii=False)] * 2
        cloud.replies.append(
            json.dumps({"thought": "끝", "action": "final_answer", "tool": "", "arguments": {}, "answer": "끝"})
        )
        cpu, begin = core.cpu_seconds(), time.perf_counter()
        client.request("agent.run", {"goal": "지금 파리 시간 알려줘", "max_steps": 6})
        deadline = time.monotonic() + 20
        while len(cloud.bodies) < 3 and time.monotonic() < deadline:
            time.sleep(0.02)
        out["agent"] = {
            "steps": len(cloud.bodies),
            "prompt_bytes": [len(json.dumps(b["messages"], ensure_ascii=False).encode()) for b in cloud.bodies],
            "prompt_chars": [sum(len(str(m.get("content"))) for m in b["messages"]) for b in cloud.bodies],
        }
        time.sleep(1)
        out["memory_after_mb"] = core.memory_mb()
        out["threads_after"] = core.threads()
        core.stop()
    finally:
        cloud.server.shutdown()
        if core.process.poll() is None:
            core.process.kill()
        shutil.rmtree(top, ignore_errors=True)
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").split("\n")[0])
    parser.add_argument("--core", action="append", help="lai-core binary (may be given twice to compare)")
    parser.add_argument("--json", type=Path, help="also write the results here")
    parser.add_argument("--idle", type=float, default=30.0, help="seconds of idle time to measure")
    parser.add_argument("--chunks", type=int, default=2000, help="pieces of the long answer")
    parser.add_argument("--turns", type=int, default=30, help="chat turns")
    args = parser.parse_args()
    binaries = args.core or [str(ROOT / "core/target/release/lai-core")]
    results = [run(os.path.abspath(b), args.idle, args.chunks, args.turns) for b in binaries]
    for name in results[0]:
        print(f"{name:28}" + "  |  ".join(json.dumps(r.get(name), ensure_ascii=False) for r in results))
    if args.json:
        args.json.write_text(json.dumps(results, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
