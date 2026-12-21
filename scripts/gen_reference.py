#!/usr/bin/env python3
"""Generate docs/REFERENCE.md: the IPC message catalog and the SQLite schema.

Both come from the sources of truth, never typed by hand:

* IPC: schemas/ipc/v1/{client,server}_message.schema.json (checked against the Rust contracts by
  `lai-core export-schemas --check`), with each message's description and payload fields;
* database: the migrations in core/crates/lai-infra-db/migrations, applied to an in-memory SQLite
  database, then read back (tables, columns, indexes, triggers).

    scripts/gen_reference.py           write docs/REFERENCE.md
    scripts/gen_reference.py --check   exit 1 if docs/REFERENCE.md is out of date
"""

from __future__ import annotations

import json
import sqlite3
import sys
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
SCHEMAS = ROOT / "schemas/ipc/v1"
MIGRATIONS = ROOT / "core/crates/lai-infra-db/migrations"
OUT = ROOT / "docs/REFERENCE.md"


def resolve(defs: dict[str, Any], node: dict[str, Any]) -> dict[str, Any]:
    while "$ref" in node:
        node = defs[node["$ref"].rsplit("/", 1)[-1]]
    return node


def type_of(defs: dict[str, Any], node: dict[str, Any]) -> str:
    if "$ref" in node:
        return str(node["$ref"]).rsplit("/", 1)[-1]
    if "anyOf" in node:
        return " | ".join(type_of(defs, n) for n in node["anyOf"])
    if "const" in node:
        return json.dumps(node["const"], ensure_ascii=False)
    if "enum" in node:
        return " | ".join(json.dumps(v, ensure_ascii=False) for v in node["enum"])
    kind = node.get("type", "any")
    if kind == "array":
        return f"[{type_of(defs, node.get('items', {}))}]"
    if isinstance(kind, list):
        return " | ".join(str(k) for k in kind)
    return str(kind)


def messages(schema_file: str) -> list[tuple[str, str, list[tuple[str, str, bool]]]]:
    schema = json.loads((SCHEMAS / schema_file).read_text())
    defs = schema["$defs"]
    out = []
    for ref in schema["oneOf"]:
        envelope = resolve(defs, ref)
        name = envelope["properties"]["type"]["const"]
        doc = " ".join(envelope.get("description", "").split())
        payload = resolve(defs, envelope["properties"].get("payload", {}))
        required = set(payload.get("required", []))
        fields = [(key, type_of(defs, value), key in required)
                  for key, value in payload.get("properties", {}).items()]
        out.append((name, doc, fields))
    return sorted(out)


def ipc_section() -> list[str]:
    lines = ["## IPC messages (protocol version 1)", "",
             "Requests the app (client) sends, then responses and events the core sends. Every "
             "message is a JSON envelope (`protocol_version`, `request_id`, `timestamp`, `type`, "
             "`payload`; requests may add `timeout_ms`) framed by a 4-byte big-endian length on the "
             "Unix socket. Unknown keys, types and versions are rejected on both sides.", ""]
    for title, file in (("Client → core", "client_message.schema.json"),
                        ("Core → client", "server_message.schema.json")):
        found = messages(file)
        lines += [f"### {title} ({len(found)})", "", "| type | payload fields (* = required) | description |",
                  "|---|---|---|"]
        for name, doc, fields in found:
            shown = ", ".join(f"`{k}`{'*' if req else ''}: {t}" for k, t, req in fields) or "–"
            pipe = "\\|"
            lines.append("| `{}` | {} | {} |".format(name, shown.replace("|", pipe), doc.replace("|", pipe)))
        lines.append("")
    return lines


def db_section() -> list[str]:
    conn = sqlite3.connect(":memory:")
    applied = []
    for migration in sorted(MIGRATIONS.glob("*.sql")):
        try:
            conn.executescript(migration.read_text())
        except sqlite3.OperationalError as exc:
            # A feature this Python's SQLite lacks (e.g. FTS5): note it, keep going.
            applied.append(f"{migration.name} (partly: {exc})")
            continue
        applied.append(migration.name)
    lines = ["## Database schema", "",
             "One SQLite file (`<base>/data/lai.sqlite3`, WAL, owner-only), the single source of "
             "truth. Migrations, in order:", ""]
    lines += [f"* `{m}`" for m in applied]
    lines.append("")
    rows = conn.execute(
        "SELECT name, type FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' "
        "AND name NOT LIKE '%_data' AND name NOT LIKE '%_idx' AND name NOT LIKE '%_docsize' "
        "AND name NOT LIKE '%_config' AND name NOT LIKE '%_content' ORDER BY name").fetchall()
    for (table, _) in rows:
        lines += [f"### `{table}`", "", "| column | type | not null | default | key |", "|---|---|---|---|---|"]
        for _, name, kind, notnull, default, pk in conn.execute(f"PRAGMA table_info('{table}')"):
            lines.append(f"| `{name}` | {kind or '–'} | {'yes' if notnull else ''} | "
                         f"{('`' + str(default) + '`') if default is not None else ''} | {'PK' if pk else ''} |")
        indexes = [r[0] for r in conn.execute(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = ? AND sql IS NOT NULL ORDER BY name",
            (table,))]
        triggers = [r[0] for r in conn.execute(
            "SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name = ? ORDER BY name", (table,))]
        if indexes:
            lines.append("")
            lines.append("Indexes: " + ", ".join(f"`{i}`" for i in indexes))
        if triggers:
            lines.append("")
            lines.append("Triggers: " + ", ".join(f"`{t}`" for t in triggers))
        lines.append("")
    return lines


def render() -> str:
    lines = ["# Reference: IPC messages and database schema", "",
             "Generated by `scripts/gen_reference.py` from the JSON Schemas and the migrations; "
             "do not edit by hand (`scripts/verify.sh` checks it is current).", ""]
    lines += ipc_section()
    lines += db_section()
    return "\n".join(lines).rstrip() + "\n"


def main() -> int:
    text = render()
    if "--check" in sys.argv[1:]:
        current = OUT.read_text() if OUT.exists() else ""
        if current != text:
            print(f"{OUT} is out of date: run scripts/gen_reference.py", file=sys.stderr)
            return 1
        return 0
    OUT.write_text(text)
    print(OUT)
    return 0


if __name__ == "__main__":
    sys.exit(main())
