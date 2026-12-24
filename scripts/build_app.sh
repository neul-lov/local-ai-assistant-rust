#!/usr/bin/env bash
# Build LocalAIAssistant.app (and optionally a DMG) on macOS.
#
#   scripts/build_app.sh [--version X.Y.Z] [--sign IDENTITY] [--no-venv] [--extras LIST]
#                        [--dmg] [--out DIR]
#
#   --version X.Y.Z  CFBundleShortVersionString (default: the lai-core crate version)
#   --sign IDENTITY  codesign identity ("Developer ID Application: …", "Apple Development: …" or
#                    its SHA-1); default "-" (ad hoc, fine for your own Mac; Gatekeeper will not
#                    accept it on other Macs). With an identity the hardened runtime is on; the
#                    embedded Python gets packaging/macos/engine-python.entitlements
#   --no-venv        do not embed a Python environment for the engines; the core then uses
#                    $LAI_ENGINE_PYTHON or python3 from PATH, which must have lai_engines' extras
#   --extras LIST    engine extras for the embedded environment (default "mlx,llama")
#   --dmg            also build dist/LocalAIAssistant-<version>.dmg (drag-to-Applications)
#   --out DIR        output folder (default <repo>/dist)
#
# Layout of the bundle:
#
#   LocalAIAssistant.app/Contents/
#     Info.plist                                  packaging/macos/Info.plist.in
#     MacOS/LocalAIAssistant                      the SwiftUI app (swift build -c release)
#     MacOS/LAINativeHelper                       screen / Keychain / automation / pressure helper
#     MacOS/lai-core                              the Rust Agent Core (cargo build --release)
#     Library/LaunchAgents/com.localaiassistant.core.plist
#     Resources/engines/src/lai_engines           the Python model engines (sources)
#     Resources/engines/venv                      their Python environment (unless --no-venv)
#
# The packaged app runs the core through the LaunchAgent (see docs/SETUP.md, "Packaged mode").
#
# For tests on other platforms: LAI_APP_EXECUTABLE and LAI_HELPER_EXECUTABLE name prebuilt
# executables to use instead of `swift build`, and LAI_SKIP_SIGN=1 skips codesign / hdiutil.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

version=""
sign="-"
venv=1
extras="mlx,llama"
dmg=0
out="$ROOT/dist"
while [ $# -gt 0 ]; do
    case "$1" in
        --version) shift; version="${1:?--version needs a value}" ;;
        --sign) shift; sign="${1:?--sign needs a value}" ;;
        --no-venv) venv=0 ;;
        --extras) shift; extras="${1:?--extras needs a value}" ;;
        --dmg) dmg=1 ;;
        --out) shift; out="${1:?--out needs a value}" ;;
        -h|--help) sed -n '2,32p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
    shift
done

skip_sign="${LAI_SKIP_SIGN:-0}"
if [ "$(uname -s)" != Darwin ] && [ "$skip_sign" != 1 ]; then
    echo "build_app.sh builds a macOS app: run it on a Mac (or set LAI_SKIP_SIGN=1 for a layout test)" >&2
    exit 1
fi

if [ -z "$version" ]; then
    version="$(sed -n 's/^version *= *"\(.*\)"/\1/p' "$ROOT/core/Cargo.toml" | head -n 1)"
    version="${version:-0.0.0}"
fi
build="$(git -C "$ROOT" rev-list --count HEAD 2>/dev/null || echo 1)"

echo "==> lai-core (release)"
cargo build --release --manifest-path "$ROOT/core/Cargo.toml" --target-dir "$ROOT/core/target" -p lai-core
core_bin="$ROOT/core/target/release/lai-core"

app_bin="${LAI_APP_EXECUTABLE:-}"
helper_bin="${LAI_HELPER_EXECUTABLE:-}"
if [ -z "$app_bin" ] || [ -z "$helper_bin" ]; then
    echo "==> Swift app and helper (release)"
    (cd "$ROOT/apps/macos" && swift build -c release --product LocalAIAssistant && swift build -c release --product LAINativeHelper)
    bin_dir="$(cd "$ROOT/apps/macos" && swift build -c release --show-bin-path)"
    app_bin="${app_bin:-$bin_dir/LocalAIAssistant}"
    helper_bin="${helper_bin:-$bin_dir/LAINativeHelper}"
fi
for f in "$core_bin" "$app_bin" "$helper_bin"; do
    [ -x "$f" ] || { echo "missing executable: $f" >&2; exit 1; }
done

app="$out/LocalAIAssistant.app"
contents="$app/Contents"
echo "==> assembling $app"
rm -rf "$app"
mkdir -p "$contents/MacOS" "$contents/Library/LaunchAgents" "$contents/Resources/engines"
sed -e "s/@VERSION@/$version/" -e "s/@BUILD@/$build/" "$ROOT/packaging/macos/Info.plist.in" > "$contents/Info.plist"
cp "$app_bin" "$contents/MacOS/LocalAIAssistant"
cp "$helper_bin" "$contents/MacOS/LAINativeHelper"
cp "$core_bin" "$contents/MacOS/lai-core"
cp "$ROOT/packaging/macos/com.localaiassistant.core.plist" "$contents/Library/LaunchAgents/"
mkdir -p "$contents/Resources/engines/src"
cp -R "$ROOT/core/engines/src/lai_engines" "$contents/Resources/engines/src/"
cp "$ROOT/core/engines/pyproject.toml" "$contents/Resources/engines/"
find "$contents/Resources/engines" -name '__pycache__' -type d -prune -exec rm -rf {} +

if [ "$venv" = 1 ]; then
    python="${PYTHON:-}"
    if [ -z "$python" ]; then
        for candidate in python3.12 python3; do
            if command -v "$candidate" >/dev/null 2>&1; then python="$(command -v "$candidate")"; break; fi
        done
    fi
    [ -n "$python" ] || { echo "no python3 found; set PYTHON=/path/to/python3.12 or use --no-venv" >&2; exit 1; }
    echo "==> embedded Python environment ($extras) with $python"
    "$python" -m venv --copies "$contents/Resources/engines/venv"
    spec="$ROOT/core/engines"
    [ -n "$extras" ] && [ "$extras" != none ] && spec="${spec}[$extras]"
    if [ "$(uname -s)" = Darwin ] && [ -z "${CMAKE_ARGS:-}" ]; then export CMAKE_ARGS="-DGGML_METAL=on"; fi
    # A regular (non-editable) install: the bundle must not point back into this checkout.
    "$contents/Resources/engines/venv/bin/python" -m pip install --quiet "$spec"
    find "$contents/Resources/engines/venv" -name '__pycache__' -type d -prune -exec rm -rf {} +
    # llama-cpp-python installs its libraries twice, and in each place every one under three names.
    # It loads those next to its own code.
    for site in "$contents"/Resources/engines/venv/lib/python3*/site-packages; do
        [ -f "$site/llama_cpp/lib/libllama.dylib" ] || continue
        rm -rf "$site/lib/cmake" "$site/lib/pkgconfig"
        rm -f "$site"/lib/libggml*.dylib "$site"/lib/libllama*.dylib "$site"/lib/libmtmd*.dylib
        rmdir "$site/lib" 2>/dev/null || true
        for real in "$site"/llama_cpp/lib/lib*.[0-9]*.[0-9]*.[0-9]*.dylib; do
            [ -f "$real" ] || continue
            name="$(basename "$real")"
            base="${name%%.*}"
            major="${name#"$base".}"
            major="${major%%.*}"
            for link in "$base.dylib" "$base.$major.dylib"; do
                [ -f "$site/llama_cpp/lib/$link" ] && ln -sf "$name" "$site/llama_cpp/lib/$link"
            done
        done
    done
fi

# Every bundle part must be where the app and the core look for it.
for required in \
    "$contents/Info.plist" \
    "$contents/MacOS/LocalAIAssistant" \
    "$contents/MacOS/LAINativeHelper" \
    "$contents/MacOS/lai-core" \
    "$contents/Library/LaunchAgents/com.localaiassistant.core.plist" \
    "$contents/Resources/engines/src/lai_engines/worker.py"; do
    [ -e "$required" ] || { echo "bundle is missing $required" >&2; exit 1; }
done

if [ "$skip_sign" = 1 ]; then
    echo "==> skipping codesign and DMG (LAI_SKIP_SIGN=1)"
    echo "$app"
    exit 0
fi

plutil -lint "$contents/Info.plist" "$contents/Library/LaunchAgents/com.localaiassistant.core.plist"

echo "==> codesign ($sign)"
runtime=()
if [ "$sign" != "-" ]; then runtime=(--options runtime --timestamp); fi
# `${runtime[@]+"${runtime[@]}"}` instead of `"${runtime[@]}"`: macOS /bin/bash 3.2 treats an empty
# array as unset under `set -u` and would fail with "unbound variable" for ad-hoc signing (--sign -).
# Inside out: embedded Python binaries and libraries, the helpers, then the app.
if [ -d "$contents/Resources/engines/venv" ]; then
    find "$contents/Resources/engines/venv" -type f \( -name '*.so' -o -name '*.dylib' -o -perm -u+x \) \
        -exec sh -c 'file -b "$1" | grep -q Mach-O' _ {} \; -print0 \
        | xargs -0 -I{} codesign --force --sign "$sign" ${runtime[@]+"${runtime[@]}"} {}
    # With the hardened runtime the interpreter must be allowed to load the Python framework the venv
    # was made from (another team's signature): packaging/macos/engine-python.entitlements.
    if [ "$sign" != "-" ]; then
        find "$contents/Resources/engines/venv/bin" -type f -perm -u+x \
            -exec sh -c 'file -b "$1" | grep -q Mach-O' _ {} \; -print0 \
            | xargs -0 -I{} codesign --force --sign "$sign" ${runtime[@]+"${runtime[@]}"} \
                --entitlements "$ROOT/packaging/macos/engine-python.entitlements" {}
    fi
fi
codesign --force --sign "$sign" ${runtime[@]+"${runtime[@]}"} "$contents/MacOS/lai-core"
codesign --force --sign "$sign" ${runtime[@]+"${runtime[@]}"} "$contents/MacOS/LAINativeHelper"
codesign --force --sign "$sign" ${runtime[@]+"${runtime[@]}"} "$app"
codesign --verify --deep --strict "$app"

if [ "$dmg" = 1 ]; then
    image="$out/LocalAIAssistant-$version.dmg"
    staging="$(mktemp -d)"
    trap 'rm -rf "$staging"' EXIT
    cp -R "$app" "$staging/"
    ln -s /Applications "$staging/Applications"
    echo "==> $image"
    rm -f "$image"
    hdiutil create -volname "Local AI Assistant" -srcfolder "$staging" -ov -format UDZO "$image" >/dev/null
    [ "$sign" != "-" ] && codesign --force --sign "$sign" "$image"
    hdiutil verify "$image" >/dev/null
    echo "$image"
fi
echo "$app"
