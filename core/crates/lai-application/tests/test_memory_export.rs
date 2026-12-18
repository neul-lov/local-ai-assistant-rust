//! Memory export: the files, their permissions and the redaction of sensitive archive events
//! (the export parts of tests/integration/test_phase3_core.py and test_phase35_core.py, run against
//! the in-memory database instead of the IPC server).

mod common;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use lai_application::memory_export::export_memory;
use lai_application::memory_manager::MemoryManager;
use lai_contracts::components::memory::{
    ArchiveKind, MemoryKind, MemoryProposal, NewArchiveEvent, Principal, PrincipalKind,
    Sensitivity, SourceRef, Trust,
};
use lai_contracts::JsonValue;
use uuid::Uuid;

use common::db::FakeDb;
use common::MemAudit;

fn user() -> Principal {
    Principal {
        kind: PrincipalKind::User,
        name: "ui".into(),
        session_id: None,
        task_id: None,
    }
}

fn manager() -> MemoryManager {
    MemoryManager::new(Arc::new(FakeDb::default()), Arc::new(MemAudit::default()))
}

fn read_lines(path: &Path) -> Vec<JsonValue> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn export_writes_private_files() {
    let memory = manager();
    let proposal = MemoryProposal {
        predicate: Some("pet".into()),
        object: Some("나비".into()),
        tags: vec!["cat".into()],
        ..MemoryProposal::new(MemoryKind::Semantic, "user", "사용자의 고양이는 나비다.")
    };
    let written = memory.remember(proposal, user(), "remember").await.unwrap();
    assert!(written.memory.is_some());

    let root = tempfile::tempdir().unwrap();
    let exports = root.path().join("exports");
    let (directory, files, memories, events) =
        export_memory(&memory, &user(), &exports, true, false)
            .await
            .unwrap();
    assert_eq!(directory.parent().unwrap(), exports);
    assert!(directory
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("memory-export-"));
    assert_eq!(memories, 1);
    let mut names = files.clone();
    names.sort();
    assert_eq!(names, ["archive.jsonl", "memories.jsonl", "memories.md"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&directory), 0o700);
        for f in &files {
            assert_eq!(mode(&directory.join(f)), 0o600, "{f}");
        }
    }
    let lines = read_lines(&directory.join("memories.jsonl"));
    assert!(lines.iter().any(|m| m["object"] == "나비"));
    let md = std::fs::read_to_string(directory.join("memories.md")).unwrap();
    assert!(md.starts_with("# Long-term memory export\n\nExported "));
    assert!(md.contains(" — 1 memories.\n\n## semantic\n"));
    assert!(
        md.contains("\n- **사용자의 고양이는 나비다.** (user · pet = 나비)\n  - status active, ")
    );
    assert!(md.contains("  - tags: cat\n"));
    assert_eq!(
        read_lines(&directory.join("archive.jsonl")).len() as i64,
        events
    );

    // Without the archive only the two memory files are written.
    let (_, files, _, _) = export_memory(
        &memory,
        &user(),
        &root.path().join("no-archive"),
        false,
        false,
    )
    .await
    .unwrap();
    assert_eq!(files, ["memories.jsonl", "memories.md"]);
}

#[tokio::test]
async fn archive_export_redacts_sensitive_events_unless_asked() {
    let memory = manager();
    let session = Uuid::new_v4();
    let texts = [
        "나는 녹차를 좋아해",
        "어제 병원에서 우울증 진단을 받았어",
        "나 매주 화요일 상담 다녀",
    ];
    let events = memory
        .archive(
            texts
                .iter()
                .enumerate()
                .map(|(i, text)| NewArchiveEvent {
                    session_id: Some(session),
                    role: Some("user".into()),
                    ..NewArchiveEvent::new(
                        format!("e:{i}"),
                        ArchiveKind::Message,
                        Trust::User,
                        *text,
                    )
                })
                .collect(),
        )
        .await
        .unwrap();
    let (plain, medical, behind) = (events[0].id, events[1].id, events[2].id);
    // the memory is sensitive (정신과); the event it rests on does not say so in words of its own
    let proposal = MemoryProposal {
        sources: vec![SourceRef {
            archive_event_id: Some(behind),
            memory_uid: None,
            excerpt: "매주 화요일 상담 다녀".into(),
        }],
        ..MemoryProposal::new(
            MemoryKind::Semantic,
            "user",
            "사용자는 매주 화요일 정신과 상담을 다닌다",
        )
    };
    let written = memory.remember(proposal, user(), "remember").await.unwrap();
    assert_eq!(written.memory.unwrap().sensitivity, Sensitivity::Sensitive);

    let root = tempfile::tempdir().unwrap();
    let export = |include_sensitive: bool| {
        let memory = &memory;
        let dir = root.path().join(include_sensitive.to_string());
        async move {
            let (target, _, _, _) = export_memory(memory, &user(), &dir, true, include_sensitive)
                .await
                .unwrap();
            read_lines(&target.join("archive.jsonl"))
                .into_iter()
                .map(|line| {
                    (
                        line["id"].as_i64().unwrap(),
                        line["content"].as_str().unwrap().to_string(),
                    )
                })
                .collect::<HashMap<i64, String>>()
        }
    };

    let redacted = export(false).await;
    assert_eq!(redacted[&plain], "나는 녹차를 좋아해");
    assert!(!redacted[&medical].contains("우울증") && !redacted[&behind].contains("상담"));
    let full = export(true).await;
    assert!(full[&medical].contains("우울증") && full[&behind].contains("상담"));
}
