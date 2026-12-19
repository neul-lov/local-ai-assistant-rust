//! Export long-term memory (JSONL + Markdown) and the raw archive (JSONL).
//!
//! SQLite stays the single source of truth; these files are read-only snapshots for the user. They
//! are written into a fresh private directory (0700, files 0600) and never read back by the core.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use lai_contracts::base::{utc_now, JsonValue, Timestamp};
use lai_contracts::components::memory::{
    ArchiveEvent, MemoryQuery, MemoryRecord, MemoryStatus, Principal, Sensitivity,
};
use lai_contracts::errors::{LaiError, LaiResult};

use crate::content_safety::classify_sensitivity;
use crate::memory_manager::MemoryManager;
use crate::util::{py_json, truncate_chars};

pub const REDACTED: &str =
    "[redacted: sensitive — export again with include_sensitive to include it]";

pub const PAGE: i64 = 100;

/// What [`export_memory`] wrote: (directory, file names, memories, archive events).
pub type ExportResult = (PathBuf, Vec<String>, i64, i64);

fn io_error(what: &str, path: &Path, err: std::io::Error) -> LaiError {
    LaiError::storage(format!("could not write the export: {what}"))
        .detail("path", path.display().to_string())
        .detail("error", err.to_string())
}

async fn write(path: &Path, lines: &[String]) -> LaiResult<()> {
    use tokio::io::AsyncWriteExt;
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(path)
        .await
        .map_err(|e| io_error("create file", path, e))?;
    file.write_all(lines.concat().as_bytes())
        .await
        .map_err(|e| io_error("write file", path, e))?;
    file.flush()
        .await
        .map_err(|e| io_error("write file", path, e))?;
    Ok(())
}

async fn make_dir(path: &Path, recursive: bool) -> LaiResult<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unix)]
    builder.mode(0o700);
    match builder.create(path).await {
        // The mode above is filtered by the process-wide umask, which another thread may have
        // narrowed for a moment (the IPC server binds its socket under `umask 0177`): set the
        // new export folder's mode explicitly so it is always exactly 0700.
        #[cfg(unix)]
        Ok(()) if !recursive => {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                .await
                .map_err(|e| io_error("set permissions", path, e))
        }
        Ok(()) => Ok(()),
        Err(e) if recursive && e.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {
            Ok(())
        }
        Err(e) => Err(io_error("create directory", path, e)),
    }
}

/// Python `datetime.isoformat()` of an aware UTC datetime (`+00:00`; no fraction when zero).
fn isoformat(at: &Timestamp) -> String {
    if at.timestamp_subsec_micros() == 0 {
        at.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        at.format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string()
    }
}

fn markdown(records: &[MemoryRecord], exported_at: &Timestamp) -> Vec<String> {
    let mut lines = vec![format!(
        "# Long-term memory export\n\nExported {} — {} memories.\n",
        isoformat(exported_at),
        records.len()
    )];
    let kinds: BTreeSet<&str> = records.iter().map(|r| r.kind.as_str()).collect();
    for kind in kinds {
        lines.push(format!("\n## {kind}\n"));
        for r in records.iter().filter(|r| r.kind.as_str() == kind) {
            let fact = match (&r.predicate, &r.object) {
                (Some(p), Some(o)) if !p.is_empty() && !o.is_empty() => {
                    format!(" ({} · {p} = {o})", r.subject)
                }
                _ => String::new(),
            };
            lines.push(format!(
                "\n- **{}**{fact}\n  - status {}, {}, confidence {:.2}, importance {:.2}, version {}\n",
                r.content,
                r.status.as_str(),
                r.verification.as_str(),
                r.confidence,
                r.importance,
                r.version
            ));
            if !r.tags.is_empty() {
                lines.push(format!("  - tags: {}\n", r.tags.join(", ")));
            }
            for source in &r.sources {
                let excerpt = source.excerpt.replace('\n', " ");
                let origin = match source.archive_event_id {
                    Some(id) if id != 0 => format!("event {id}"),
                    _ => format!(
                        "memory {}",
                        source
                            .memory_uid
                            .map_or_else(|| "None".to_string(), |u| u.to_string())
                    ),
                };
                lines.push(format!(
                    "  - source ({}, {origin}): “{}”\n",
                    source.trust.as_str(),
                    truncate_chars(&excerpt, 200)
                ));
            }
        }
    }
    lines
}

async fn all(
    memory: &MemoryManager,
    principal: &Principal,
    query: MemoryQuery,
) -> LaiResult<Vec<MemoryRecord>> {
    let mut records: Vec<MemoryRecord> = Vec::new();
    loop {
        let page = memory
            .list_memories(query.clone(), principal, records.len() as i64)
            .await?;
        let n = page.len() as i64;
        records.extend(page);
        if n < PAGE {
            return Ok(records);
        }
    }
}

fn archive_line(
    event: &ArchiveEvent,
    sensitive_events: &HashSet<i64>,
    include_sensitive: bool,
) -> LaiResult<String> {
    let mut data = serde_json::to_value(event).map_err(|e| LaiError::internal(e.to_string()))?;
    if !include_sensitive
        && (sensitive_events.contains(&event.id)
            || classify_sensitivity(&event.content) == Sensitivity::Sensitive)
    {
        // The raw event behind a sensitive memory (or sensitive on its own) would leak exactly what
        // the memory export left out; keep the row (ids, times, provenance) but not the text.
        if let JsonValue::Object(map) = &mut data {
            map.insert("content".into(), REDACTED.into());
            map.insert("metadata".into(), serde_json::json!({"redacted": true}));
            map.insert("content_sha256".into(), "redacted".into());
        }
    }
    Ok(py_json(&data) + "\n")
}

fn all_statuses(include_sensitive: bool) -> MemoryQuery {
    MemoryQuery {
        statuses: MemoryStatus::ALL.to_vec(),
        include_sensitive,
        limit: PAGE,
        ..MemoryQuery::default()
    }
}

/// Write `memories.jsonl`, `memories.md` and (with `include_archive`) `archive.jsonl` into a new
/// directory `memory-export-<UTC time>` under `directory`.
pub async fn export_memory(
    memory: &MemoryManager,
    principal: &Principal,
    directory: &Path,
    include_archive: bool,
    include_sensitive: bool,
) -> LaiResult<ExportResult> {
    let exported_at = utc_now();
    make_dir(directory, true).await?;
    let target = directory.join(format!(
        "memory-export-{}",
        exported_at.format("%Y%m%d-%H%M%S-%6f")
    ));
    make_dir(&target, false).await?;
    let records = all(memory, principal, all_statuses(include_sensitive)).await?;
    let mut files: Vec<String> = vec!["memories.jsonl".into(), "memories.md".into()];
    let jsonl = records
        .iter()
        .map(|r| {
            serde_json::to_string(r)
                .map(|line| line + "\n")
                .map_err(|e| LaiError::internal(e.to_string()))
        })
        .collect::<LaiResult<Vec<_>>>()?;
    write(&target.join("memories.jsonl"), &jsonl).await?;
    write(
        &target.join("memories.md"),
        &markdown(&records, &exported_at),
    )
    .await?;
    let mut events = 0;
    if include_archive {
        let mut sensitive_events: HashSet<i64> = HashSet::new();
        if !include_sensitive {
            let everything = all(memory, principal, all_statuses(true)).await?;
            sensitive_events = everything
                .iter()
                .filter(|r| r.sensitivity == Sensitivity::Sensitive)
                .flat_map(|r| r.sources.iter().filter_map(|s| s.archive_event_id))
                .collect();
        }
        let mut lines: Vec<String> = Vec::new();
        let mut after = 0;
        loop {
            let batch = memory.store().events_after(after, 1000).await?;
            let Some(last) = batch.last() else {
                break;
            };
            after = last.id;
            for event in &batch {
                lines.push(archive_line(event, &sensitive_events, include_sensitive)?);
            }
        }
        write(&target.join("archive.jsonl"), &lines).await?;
        files.push("archive.jsonl".into());
        events = lines.len() as i64;
    }
    Ok((target, files, records.len() as i64, events))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isoformat_matches_python() {
        let t = Timestamp::parse("2026-12-18T09:30:15.000120Z").unwrap();
        assert_eq!(isoformat(&t), "2026-12-18T09:30:15.000120+00:00");
        let t = Timestamp::parse("2026-12-18T09:30:15Z").unwrap();
        assert_eq!(isoformat(&t), "2026-12-18T09:30:15+00:00");
        assert_eq!(
            t.format("%Y%m%d-%H%M%S-%6f").to_string(),
            "20261218-093015-000000"
        );
    }
}
