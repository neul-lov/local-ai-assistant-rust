# Local AI Assistant (Rust core)

Derived from [local-ai-assistant](https://github.com/neul-lov/local-ai-assistant). The original
project stays as it is; this repository ports its Python Agent Core (`core/`) to Rust.

What stays the same:

* the SwiftUI menu bar app (`apps/macos`, copied from the original),
* the IPC protocol and its JSON Schemas (`schemas/ipc/v1`, unchanged),
* the SQLite schema and migrations,
* the layer rules (contracts → application / infrastructure / platform → bootstrap), now as Cargo crates.

Status: the port is in progress and lands in stages. See [docs/PORTING.md](docs/PORTING.md).
