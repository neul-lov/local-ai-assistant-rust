#!/usr/bin/env bash
# Regenerate IPC JSON Schemas + canonical examples from the Rust contracts (lai-contracts).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT/core"
cargo run --quiet -p lai-core -- export-schemas --out "$ROOT/schemas/ipc/v1"
