#!/usr/bin/env bash
# Build the Rust Agent Core and set up the Python venv for the model engines (core/engines).
#
#   scripts/bootstrap.sh [--debug] [--no-venv] [--extras LIST] [--dev] [--test-models]
#
#   --debug         build core/target/debug/lai-core instead of the release binary
#   --no-venv       only build the Rust core
#   --extras LIST   engine extras from core/engines/pyproject.toml, comma separated
#                   (default: "mlx,llama" on macOS, none elsewhere; "none" installs no engine)
#   --dev           also install the engines' dev extra (pytest)
#   --test-models   also install the writers scripts/tiny_models.py needs (gguf, which pulls
#                   in numpy, safetensors, tokenizers); the Swift end-to-end tests use them
#
# The venv is <repo>/.venv, the interpreter the core picks when LAI_ENGINE_PYTHON is unset.
# Choose the Python with PYTHON=/path/to/python3.12 (3.12 or newer).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

profile=release
venv=1
extras=default
dev=0
test_models=0
while [ $# -gt 0 ]; do
    case "$1" in
        --debug) profile=debug ;;
        --no-venv) venv=0 ;;
        --extras) shift; extras="${1:?--extras needs a value}" ;;
        --dev) dev=1 ;;
        --test-models) test_models=1 ;;
        -h|--help) sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
    shift
done

# Always build into core/target: the app and the Swift tests look for the binary there.
echo "==> building lai-core ($profile)"
if [ "$profile" = release ]; then
    cargo build --release --manifest-path "$ROOT/core/Cargo.toml" --target-dir "$ROOT/core/target" -p lai-core
else
    cargo build --manifest-path "$ROOT/core/Cargo.toml" --target-dir "$ROOT/core/target" -p lai-core
fi
echo "    $ROOT/core/target/$profile/lai-core"

[ "$venv" = 1 ] || exit 0

python="${PYTHON:-}"
if [ -z "$python" ]; then
    for candidate in python3.12 python3; do
        if command -v "$candidate" >/dev/null 2>&1; then python="$(command -v "$candidate")"; break; fi
    done
fi
[ -n "$python" ] || { echo "no python3 found; set PYTHON=/path/to/python3.12" >&2; exit 1; }
"$python" -c 'import sys; sys.exit(0 if sys.version_info >= (3, 12) else 1)' \
    || { echo "$python is older than 3.12; set PYTHON=/path/to/python3.12" >&2; exit 1; }

if [ ! -x "$ROOT/.venv/bin/python" ]; then
    echo "==> creating $ROOT/.venv with $python"
    "$python" -m venv "$ROOT/.venv"
fi
pip=("$ROOT/.venv/bin/python" -m pip)

if [ "$extras" = default ]; then
    if [ "$(uname -s)" = Darwin ]; then extras="mlx,llama"; else extras=""; fi
fi
[ "$extras" = none ] && extras=""
[ "$dev" = 1 ] && extras="${extras:+$extras,}dev"

spec="$ROOT/core/engines"
[ -n "$extras" ] && spec="${spec}[$extras]"
echo "==> installing lai_engines (${extras:-no extras})"
case ",$extras," in
    *,llama,*)
        # llama-cpp-python builds from source; use Metal on macOS unless CMAKE_ARGS is set.
        if [ "$(uname -s)" = Darwin ] && [ -z "${CMAKE_ARGS:-}" ]; then export CMAKE_ARGS="-DGGML_METAL=on"; fi ;;
esac
"${pip[@]}" install -e "$spec"

if [ "$test_models" = 1 ]; then
    echo "==> installing tiny-model writers"
    "${pip[@]}" install "gguf==0.19.0" "safetensors==0.8.0" "tokenizers==0.23.3"
fi
echo "==> done. Engines run with $ROOT/.venv/bin/python (override with LAI_ENGINE_PYTHON)."
