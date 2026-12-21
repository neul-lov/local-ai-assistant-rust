#!/usr/bin/env python3
"""A stand-in for LAINativeHelper (tests only): same JSON-lines protocol, scripted answers.

Environment:
  LAI_FAKE_HELPER_SCRIPT  JSON file: {"permissions": {...}, "frontmost": [app, ...],
                          "frames": [{"frontmost": app, "hash": "16 hex", "text": "..."}, ...],
                          "protocol": 1, "ignore_shutdown": false, "spawn_child": false,
                          "crash_on": null}
                          frontmost / frames are used in order; the last one repeats.
  LAI_FAKE_HELPER_LOG     every request's op is appended here (one line each), plus "pid <pid>"
                          and "child <pid>" lines. Arguments (secrets) are never logged.
  LAI_FAKE_HELPER_KEYCHAIN  JSON file standing in for the Keychain:
                          {"<service>": {"<account>": "<secret>"}}. Shared across restarts.
  LAI_FAKE_HELPER_CALLS   JSON lines file: automation/activity ops with their arguments.

Phase 7 script keys: ``idle_seconds`` (number or list used in order, last repeats),
``automation_permissions`` ({"accessibility", "automation_targets"}), ``apps``, ``shortcuts``,
``error_on`` ({"<op>": {"code": ..., "message": ...}}), ``open_app_result``,
``create_note_result``, ``run_shortcut_result``.

Phase 8: ``LAI_FAKE_HELPER_PRESSURE`` names a file of ``system.pressure`` answers, one JSON object
per line, read again on every request: answered in order, the last one repeating, and lines
appended later are answered next. Without it a calm machine on AC power is reported.
"""
import json
import os
import subprocess
import sys

script = {}
path = os.environ.get("LAI_FAKE_HELPER_SCRIPT")
if path:
    with open(path) as f:
        script = json.load(f)
log_path = os.environ.get("LAI_FAKE_HELPER_LOG")
calls_path = os.environ.get("LAI_FAKE_HELPER_CALLS")
keychain_path = os.environ.get("LAI_FAKE_HELPER_KEYCHAIN")
KEYCHAIN_PREFIX = "com.localaiassistant.accounts."


def keychain_load():
    if keychain_path and os.path.exists(keychain_path):
        with open(keychain_path) as f:
            return json.load(f)
    return {}


def keychain_save(items):
    if keychain_path:
        with open(keychain_path, "w") as f:
            json.dump(items, f)


def log(line):
    if log_path:
        with open(log_path, "a") as f:
            f.write(line + "\n")


def log_call(op, args):
    if calls_path:
        with open(calls_path, "a") as f:
            f.write(json.dumps({"op": op, "args": args}, ensure_ascii=False) + "\n")


log(f"pid {os.getpid()}")
if script.get("spawn_child"):
    child = subprocess.Popen(["sleep", "300"])
    log(f"child {child.pid}")

permissions = dict(script.get("permissions", {"screen_recording": True, "accessibility": True}))
fronts = script.get("frontmost", [{"bundle_id": "com.apple.Safari", "name": "Safari", "pid": 42}])
frames = script.get("frames", [{"hash": "0000000000000000", "text": "hello"}])
idles = script.get("idle_seconds", 10.0)
if not isinstance(idles, list):
    idles = [idles]
automation_permissions = dict(script.get("automation_permissions", {"accessibility": True, "automation_targets": ["com.apple.Notes"]}))
apps = script.get("apps", [
    {"bundle_id": "com.apple.Notes", "name": "Notes", "running": True},
    {"bundle_id": "com.apple.Calculator", "name": "Calculator", "running": False},
])
shortcuts = script.get("shortcuts", [{"name": "텍스트를 알림으로"}, {"name": "집중 모드"}])
error_on = script.get("error_on", {})
counters = {"frontmost": 0, "capture": 0, "idle": 0, "pressure": 0}
pressure_path = os.environ.get("LAI_FAKE_HELPER_PRESSURE")
CALM = {"memory_pressure": "normal", "memory_total_bytes": 34359738368,
        "memory_available_bytes": 21474836480, "cpu_load": 0.2, "thermal_state": "nominal",
        "power_source": "ac", "battery_percent": None, "low_power_mode": False}


def next_pressure():
    if not pressure_path or not os.path.exists(pressure_path):
        return CALM
    with open(pressure_path) as f:
        lines = [l for l in (x.strip() for x in f) if l and not l.startswith("#")]
    if not lines:
        return CALM
    at = counters["pressure"]
    counters["pressure"] = min(at + 1, len(lines))
    return json.loads(lines[min(at, len(lines) - 1)])


def next_of(items, key):
    i = min(counters[key], len(items) - 1)
    counters[key] += 1
    return items[i]


def distance(a, b):
    return bin(int(a, 16) ^ int(b, 16)).count("1")


def reply(rid, result=None, error=None):
    msg = {"id": rid, "ok": error is None}
    if error is None:
        msg["result"] = result
    else:
        msg["error"] = error
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    try:
        req = json.loads(line)
    except ValueError:
        continue
    rid, op, args = req.get("id"), req.get("op"), req.get("args") or {}
    log(op)
    if op.startswith("automation.") or op == "activity.idle_seconds":
        log_call(op, args)
    if script.get("crash_on") == op:
        os._exit(3)
    if op in error_on:
        reply(rid, error=error_on[op])
        continue
    if op == "hello":
        reply(rid, {"protocol": script.get("protocol", 1), "pid": os.getpid(), "version": "fake"})
    elif op == "permissions":
        reply(rid, permissions)
    elif op == "request_permission":
        permissions[args["permission"]] = True
        reply(rid, {"granted": True})
    elif op == "frontmost":
        reply(rid, next_of(fronts, "frontmost"))
    elif op == "capture":
        if not permissions.get("screen_recording"):
            reply(rid, error={"code": "permission_denied", "message": "Screen Recording is not granted"})
            continue
        frame = next_of(frames, "capture")
        front = frame.get("frontmost", fronts[-1])
        if front.get("bundle_id") in args.get("excluded_bundle_ids", []):
            reply(rid, {"outcome": "excluded", "frontmost": front})
            continue
        prev = args.get("previous_hash")
        if prev and distance(prev, frame["hash"]) <= args.get("unchanged_distance", 0):
            reply(rid, {"outcome": "unchanged", "frontmost": front, "perceptual_hash": frame["hash"]})
            continue
        reply(rid, {
            "outcome": "captured", "frontmost": front, "perceptual_hash": frame["hash"],
            "display_id": 1, "width": 1728, "height": 1117,
            "text": frame.get("text", "")[: args.get("max_text_chars", 20000)],
            "redacted_fields": frame.get("redacted_fields", 0),
        })
    elif op in ("keychain_set", "keychain_get", "keychain_delete"):
        delay_ms = script.get("keychain_delay_ms", 0)
        if delay_ms:
            import time
            time.sleep(delay_ms / 1000.0)
        service = args.get("service", "")
        if not service.startswith(KEYCHAIN_PREFIX) or len(service) == len(KEYCHAIN_PREFIX):
            reply(rid, error={"code": "permission_denied", "message": "not an assistant Keychain item"})
            continue
        items = keychain_load()
        if op == "keychain_set":
            items.setdefault(service, {})[args["account"]] = args["secret"]
            keychain_save(items)
            reply(rid, {})
        elif op == "keychain_get":
            secret = items.get(service, {}).get(args["account"])
            reply(rid, {"secret": secret} if secret is not None else {})
        else:
            deleted = len(items.pop(service, {}))
            keychain_save(items)
            reply(rid, {"deleted": deleted})
    elif op == "activity.idle_seconds":
        reply(rid, {"idle_seconds": float(next_of(idles, "idle"))})
    elif op == "automation.permissions":
        reply(rid, automation_permissions)
    elif op == "automation.request_permission":
        target = args.get("target", "")
        if target == "accessibility":
            automation_permissions["accessibility"] = True
        elif target and target not in automation_permissions["automation_targets"]:
            automation_permissions["automation_targets"].append(target)
        reply(rid, automation_permissions)
    elif op == "automation.list_apps":
        reply(rid, {"apps": apps})
    elif op == "automation.list_shortcuts":
        reply(rid, {"shortcuts": shortcuts})
    elif op == "automation.open_app":
        bundle = args.get("bundle_id", "")
        known = next((a for a in apps if a.get("bundle_id") == bundle), None)
        if known is None:
            reply(rid, error={"code": "not_found", "message": "no such app"})
            continue
        result = script.get("open_app_result", {"opened": True, "bundle_id": bundle,
                                                    "name": known.get("name"), "activated": False})
        reply(rid, result)
    elif op == "automation.create_note":
        result = script.get("create_note_result", {"note_id": "x-coredata://fake/note/1",
                                                   "title": args.get("title", "")})
        reply(rid, result)
    elif op == "automation.run_shortcut":
        name = args.get("name", "")
        if not any(s.get("name") == name for s in shortcuts):
            reply(rid, error={"code": "not_found", "message": "no such shortcut"})
            continue
        result = script.get("run_shortcut_result", {"ran": True, "name": name, "exit_code": 0,
                                                     "input_chars": len(args.get("input") or ""),
                                                     "timeout_seconds": args.get("timeout_seconds")})
        reply(rid, result)
    elif op == "system.pressure":
        log_call(op, args)
        reply(rid, next_pressure())
    elif op == "shutdown":
        if script.get("ignore_shutdown"):
            reply(rid, {})
            continue
        reply(rid, {})
        sys.exit(0)
    else:
        reply(rid, error={"code": "invalid", "message": f"unknown op {op}"})

if script.get("linger"):
    # Ignore the closed stdin too: only SIGKILL ends this helper.
    import signal
    import time
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    time.sleep(300)
