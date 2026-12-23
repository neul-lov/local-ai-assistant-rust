#!/usr/bin/env bash
# One command that checks the whole project (Phase 9). Run it before tagging a release.
#
#   scripts/verify.sh [--soak] [--real] [--app] [--no-swift] [--keep-going]
#
#   (default)     Rust: fmt (changed files only, warning), clippy (warning), all tests; IPC schema
#                 check; Python engines: tests (pytest), the leak audit and mypy --strict; packaging files lint;
#                 shell scripts syntax; on macOS also `swift build` and `swift test`.
#   --soak        sustained-workload leak audits with many rounds (LAI_SOAK_ROUNDS=40 for the
#                 core, 2000 for the engine worker)
#   --real        also the ignored tests that need real model files (see docs/SETUP.md)
#   --app         also build the .app and the DMG (macOS) and check the bundle
#   --no-swift    skip the Swift package even on macOS
#   --keep-going  run every step even after a failure
#
# Writes a summary to stdout and a full log to dist/verify-<time>.log. Exit status 0 only when
# every step passed. Steps that cannot run on this machine are reported as "skip", never "pass".
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

soak=0 real=0 app=0 swift=1 keep=0
while [ $# -gt 0 ]; do
    case "$1" in
        --soak) soak=1 ;;
        --real) real=1 ;;
        --app) app=1 ;;
        --no-swift) swift=0 ;;
        --keep-going) keep=1 ;;
        -h|--help) sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
    shift
done

mkdir -p "$ROOT/dist"
log="$ROOT/dist/verify-$(date +%Y%m%dT%H%M%S).log"
: > "$log"
darwin=0; [ "$(uname -s)" = Darwin ] && darwin=1
# Linux CI runners have a small disk: the debug test build with full debug info, plus the release
# bundle build, did not fit (the runner died with "No space left on device"). Line tables keep
# backtraces readable and take less than half the space. Only on CI off macOS; a Mac build keeps
# the full debug info.
if [ "$darwin" = 0 ] && [ -n "${CI:-}" ]; then
    export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-line-tables-only}"
fi
python="${PYTHON:-}"
if [ -z "$python" ]; then
    if [ -x "$ROOT/.venv/bin/python" ]; then python="$ROOT/.venv/bin/python"; else python="$(command -v python3 || true)"; fi
fi
export LAI_TEST_PYTHON="${LAI_TEST_PYTHON:-$python}"

results=()
failed=0
step() {
    local name="$1"; shift
    if [ "$failed" = 1 ] && [ "$keep" = 0 ]; then results+=("skip  $name (an earlier step failed)"); return; fi
    printf '==> %s\n' "$name" | tee -a "$log"
    local started=$SECONDS out
    out="$(mktemp)"
    if "$@" >"$out" 2>&1; then
        results+=("pass  $name ($((SECONDS - started))s)")
    else
        results+=("FAIL  $name ($((SECONDS - started))s, see $log)")
        failed=1
        # Show why right away (CI logs and terminals): failing tests, panics, errors, the tail.
        echo "---- $name failed:"
        grep -E -A12 '^---- .* stdout ----|panicked at|^error(\[|:)|FAILED|^failures:|^In .* line [0-9]+:' "$out" | head -n 200
        echo "---- last lines:"
        tail -n 40 "$out"
        echo "----"
    fi
    cat "$out" >>"$log"
    rm -f "$out"
}
skip() { results+=("skip  $1 ($2)"); }
warn_step() {
    local name="$1"; shift
    printf '==> %s\n' "$name" | tee -a "$log"
    if "$@" >>"$log" 2>&1; then results+=("pass  $name"); else results+=("warn  $name (see $log)"); fi
}

cargo_core() { local sub="$1"; shift; cargo "$sub" --manifest-path "$ROOT/core/Cargo.toml" "$@"; }

# ---- Rust
fmt_changed() {
    local files
    files="$(git -C "$ROOT" diff --name-only origin/main...HEAD -- 'core/*.rs' 2>/dev/null || true)"
    [ -z "$files" ] && return 0
    (cd "$ROOT" && rustfmt --edition 2021 --check $files)
}
warn_step "rustfmt (files changed on this branch)" fmt_changed
warn_step "clippy" cargo_core clippy --workspace --all-targets --quiet
step "Rust tests (all crates)" cargo_core test --workspace --no-fail-fast
step "IPC schemas match the contracts" cargo_core run --quiet -p lai-core -- export-schemas --check
step "docs/REFERENCE.md is current" "${python:-python3}" "$ROOT/scripts/gen_reference.py" --check
if [ "$soak" = 1 ]; then
    step "core soak (40 rounds)" env LAI_SOAK_ROUNDS=40 cargo test --manifest-path "$ROOT/core/Cargo.toml" -p lai-core --test soak -- --nocapture
    step "browser soak (200 sessions)" env LAI_SOAK_ROUNDS=200 cargo test --manifest-path "$ROOT/core/Cargo.toml" -p lai-agent --test test_browser repeated_task_sessions
fi
if [ "$real" = 1 ]; then
    step "real-model tests (ignored by default)" cargo_core test --workspace -- --ignored
else
    skip "real-model tests" "pass --real"
fi

# ---- Python engines
if [ -n "$python" ] && "$python" -c 'import pytest' >/dev/null 2>&1; then
    step "engines tests" env PYTHONPATH="$ROOT/core/engines/src" "$python" -m pytest -q "$ROOT/core/engines/tests"
    step "inference pacing benchmark (fake engine)" "$python" "$ROOT/scripts/bench_throttling.py" --tokens 20 --paces 0,60
    if [ "$soak" = 1 ]; then
        step "engine worker leak audit (2000 rounds)" env LAI_SOAK_ROUNDS=2000 PYTHONPATH="$ROOT/core/engines/src" "$python" -m pytest -q "$ROOT/core/engines/tests/test_leaks.py"
    fi
else
    skip "engines tests" "no Python with pytest; scripts/bootstrap.sh --dev"
fi
if [ -n "$python" ] && "$python" -m mypy --version >/dev/null 2>&1; then
    mypy_engines() { (cd "$ROOT/core/engines" && "$python" -m mypy); }
    step "mypy --strict (engines and their tests)" mypy_engines
    step "mypy --strict (Python scripts)" "$python" -m mypy --strict --python-version 3.12 \
        --ignore-missing-imports "$ROOT/scripts/gen_reference.py" "$ROOT/scripts/tiny_models.py" \
        "$ROOT/scripts/bench_throttling.py" "$ROOT/scripts/bench_core.py"
else
    skip "mypy --strict" "no Python with mypy; scripts/bootstrap.sh --dev"
fi

# ---- packaging and scripts
lint_plists() {
    local f="$ROOT/packaging/macos/com.localaiassistant.core.plist"
    if [ "$darwin" = 1 ]; then plutil -lint "$f"; else "$python" -c 'import plistlib,sys; plistlib.load(open(sys.argv[1],"rb"))' "$f"; fi
    "$python" - "$ROOT/packaging/macos/Info.plist.in" <<'PY'
import plistlib, sys
data = open(sys.argv[1], "rb").read().replace(b"@VERSION@", b"1.0").replace(b"@BUILD@", b"1")
info = plistlib.loads(data)
assert info["CFBundleIdentifier"] == "com.localaiassistant.app"
assert info["LSUIElement"] is True
PY
}
step "packaging plists" lint_plists
shell_syntax() {
    local f
    for f in "$ROOT"/scripts/*.sh; do bash -n "$f"; done
    if command -v shellcheck >/dev/null 2>&1; then shellcheck -S error "$ROOT"/scripts/*.sh; fi
}
step "shell scripts" shell_syntax

# ---- Swift (macOS only)
if [ "$darwin" = 1 ] && [ "$swift" = 1 ]; then
    step "swift build" bash -c "cd '$ROOT/apps/macos' && swift build"
    step "swift test" bash -c "cd '$ROOT/apps/macos' && swift test"
else
    skip "Swift build and tests" "macOS only"
fi

# ---- app bundle and DMG (macOS only)
if [ "$app" = 1 ]; then
    if [ "$darwin" = 1 ]; then
        step "app bundle and DMG" "$ROOT/scripts/build_app.sh" --dmg
    else
        bundle_layout() {
            local stubs; stubs="$(mktemp -d)"
            printf '#!/bin/sh\n' > "$stubs/app"; cp "$stubs/app" "$stubs/helper"; chmod +x "$stubs/app" "$stubs/helper"
            LAI_SKIP_SIGN=1 LAI_APP_EXECUTABLE="$stubs/app" LAI_HELPER_EXECUTABLE="$stubs/helper" \
                "$ROOT/scripts/build_app.sh" --no-venv --out "$stubs/dist"
            local rc=$?; rm -rf "$stubs"; return $rc
        }
        step "app bundle layout (no signing off macOS)" bundle_layout
    fi
else
    skip "app bundle and DMG" "pass --app"
fi

echo
echo "verify summary ($(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo '?'), $(uname -sm))"
for line in "${results[@]}"; do echo "  $line"; done
echo "  log: $log"
exit "$failed"
