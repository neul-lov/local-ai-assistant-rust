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


log(f"pid {os.getpid()}")
if script.get("spawn_child"):
    child = subprocess.Popen(["sleep", "300"])
    log(f"child {child.pid}")

permissions = dict(script.get("permissions", {"screen_recording": True, "accessibility": True}))
fronts = script.get("frontmost", [{"bundle_id": "com.apple.Safari", "name": "Safari", "pid": 42}])
frames = script.get("frames", [{"hash": "0000000000000000", "text": "hello"}])
counters = {"frontmost": 0, "capture": 0}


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
    if script.get("crash_on") == op:
        os._exit(3)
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
