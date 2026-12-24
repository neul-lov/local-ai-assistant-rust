//! Chat with `memory.persist_chat` off (tests/integration/test_unsaved_chat.py): nothing reaches the
//! database, but the model still sees the conversation (kept in RAM only), trimmed to the model's
//! window, and `forget_unsaved` drops it.
//!
//! The model is a stand-in that records the prompt it was given and streams a fixed reply, so the
//! assertions are on the prompt the chat service built.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use uuid::Uuid;

use lai_application::chat_service::{ChatGeneration, ChatModels, ChatService};
use lai_application::consolidation::ConsolidationService;
use lai_application::context_manager::ContextManager;
use lai_application::memory_manager::MemoryManager;
use lai_application::tasks::TaskRegistry;
use lai_contracts::chat::ChatStore;
use lai_contracts::components::llm::LanguageModel;
use lai_contracts::components::model_runtime::{
    ChatMessage, FinishReason, GenerationChunk, SamplingOverrides,
};
use lai_contracts::components::routing::{RouteHint, RouteTaken, RouteTier};
use lai_contracts::errors::{ErrorKind, LaiResult};

use common::db::FakeDb;
use common::scripted_lm::ScriptedLm;
use common::MemAudit;

const REPLY: &str = "네 알겠습니다";

#[derive(Default)]
struct FakeModels {
    prompts: Mutex<Vec<Vec<ChatMessage>>>,
    /// Stream these pieces, this far apart, instead of [`REPLY`].
    pieces: Mutex<Option<(Vec<String>, Duration)>>,
}

#[async_trait]
impl ChatModels for FakeModels {
    async fn generate(
        &self,
        messages: Vec<ChatMessage>,
        _stored: Option<&str>,
        _overrides: Option<SamplingOverrides>,
        _actor: &str,
        _request_id: Option<Uuid>,
        _title: &str,
        _hint: RouteHint,
    ) -> LaiResult<ChatGeneration> {
        self.prompts.lock().unwrap().push(messages);
        let (pieces, apart) = self
            .pieces
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| (vec![REPLY.into()], Duration::ZERO));
        let piece = |text: String, finished: bool| {
            Ok(GenerationChunk {
                id: Uuid::nil(),
                text,
                finished,
                finish_reason: finished.then_some(FinishReason::Stop),
                prompt_tokens: finished.then_some(1),
                completion_tokens: finished.then_some(3),
            })
        };
        let mut chunks: Vec<_> = pieces.into_iter().map(|t| piece(t, false)).collect();
        chunks.push(piece(String::new(), true));
        let chunks = stream::iter(chunks).then(move |chunk| async move {
            if !apart.is_zero() {
                tokio::time::sleep(apart).await;
            }
            chunk
        });
        Ok(ChatGeneration {
            stream: chunks.boxed(),
            route: Arc::new(Mutex::new(RouteTaken {
                tier: RouteTier::HeavyLocal,
                model_id: "fake".into(),
                fell_back: false,
                reason: "test".into(),
            })),
        })
    }
}

struct Stack {
    chats: Arc<FakeDb>,
    models: Arc<FakeModels>,
    service: ChatService,
    persist: Arc<AtomicBool>,
}

impl Stack {
    fn build(lm: Arc<ScriptedLm>) -> Self {
        let db = Arc::new(FakeDb::default());
        let audit = Arc::new(MemAudit::default());
        let memory = Arc::new(MemoryManager::new(db.clone(), audit.clone()));
        let context = Arc::new(
            ContextManager::new(
                db.clone(),
                db.clone(),
                memory.clone(),
                lm,
                Arc::new(|| 100_000),
            )
            .with_retrieval_max(Arc::new(|| 8)),
        );
        let consolidation = ConsolidationService::new(
            db.clone(),
            memory.clone(),
            context.clone(),
            None,
            TaskRegistry::new(),
            audit,
        );
        let models = Arc::new(FakeModels::default());
        let persist = Arc::new(AtomicBool::new(false));
        let flag = persist.clone();
        let service = ChatService::new(
            db.clone(),
            models.clone(),
            Arc::new(move || flag.load(Ordering::SeqCst)),
            memory,
            context,
            consolidation,
        )
        .with_auto_consolidate(Arc::new(|| false));
        Self {
            chats: db,
            models,
            service,
            persist,
        }
    }

    fn new() -> Self {
        Self::build(Arc::new(ScriptedLm::new(Some(32_768), 256)))
    }

    async fn session(&self, title: &str) -> Uuid {
        self.chats
            .create_session(Some(title.into()))
            .await
            .unwrap()
            .id
    }

    async fn send(&self, session: Uuid, text: &str) -> LaiResult<()> {
        self.service
            .send(Some(session), text, None, "pytest", None, |_, _, _| async {
                Ok(())
            })
            .await
            .map(|_| ())
    }

    fn last_prompt(&self) -> Vec<String> {
        self.models
            .prompts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .iter()
            .map(|m| m.content.clone())
            .collect()
    }
}

#[tokio::test]
async fn unsaved_turns_reach_the_next_prompt() {
    let stack = Stack::new();
    let session = stack.session("pytest").await;
    stack
        .send(session, "내 고양이 이름은 나비야")
        .await
        .unwrap();
    stack.send(session, "고양이 이름이 뭐였지?").await.unwrap();
    let prompt = stack.last_prompt();
    assert_eq!(
        prompt[1..],
        ["내 고양이 이름은 나비야", REPLY, "고양이 이름이 뭐였지?"]
    );
    assert!(
        stack
            .chats
            .history(session, 50, false)
            .await
            .unwrap()
            .is_empty(),
        "nothing is written while saving is off"
    );
}

#[tokio::test]
async fn unsaved_turns_are_per_session_and_can_be_forgotten() {
    let stack = Stack::new();
    let a = stack.session("a").await;
    let b = stack.session("b").await;
    stack.send(a, "세션 A 이야기").await.unwrap();
    stack.send(b, "세션 B 질문").await.unwrap();
    assert!(!stack.last_prompt().contains(&"세션 A 이야기".to_string()));
    stack.service.forget_unsaved();
    stack.send(a, "다시 질문").await.unwrap();
    assert_eq!(stack.last_prompt()[1..], ["다시 질문"]);
}

#[tokio::test]
async fn turning_saving_on_drops_unsaved_turns() {
    let stack = Stack::new();
    let session = stack.session("pytest").await;
    stack.send(session, "저장 안 되는 말").await.unwrap();
    stack.persist.store(true, Ordering::SeqCst);
    stack.send(session, "이제 저장").await.unwrap();
    stack.persist.store(false, Ordering::SeqCst);
    stack.send(session, "다시 끔").await.unwrap();
    let prompt = stack.last_prompt();
    assert!(!prompt.contains(&"저장 안 되는 말".to_string()));
    assert!(
        prompt.contains(&"이제 저장".to_string()),
        "saved live messages are still part of the conversation"
    );
}

#[tokio::test]
async fn unsaved_history_is_trimmed_to_the_window() {
    let lm = Arc::new(ScriptedLm::new(Some(300), 40));
    let stack = Stack::build(lm.clone());
    let session = stack.session("pytest").await;
    for i in 0..20 {
        stack
            .send(
                session,
                &format!("{i}번째 메시지 {}", "가나다라마바사".repeat(5)),
            )
            .await
            .unwrap();
    }
    let prompt = stack.models.prompts.lock().unwrap().last().unwrap().clone();
    assert!(lm.count_tokens(prompt.clone()).await.unwrap() + lm.reserve <= 300);
    assert!(
        prompt.last().unwrap().content.starts_with("19번째"),
        "the new input is always kept"
    );
    assert!(
        prompt[prompt.len() - 3].content.starts_with("18번째"),
        "the newest earlier turns are kept first"
    );
    assert!(
        !prompt.iter().any(|m| m.content.starts_with("0번째")),
        "the oldest turns are left out"
    );
    let err = stack
        .send(session, &"아주 긴 입력 ".repeat(400))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::ContextOverflow);
}

#[tokio::test]
async fn saved_turns_are_written_and_listed() {
    let stack = Stack::new();
    stack.persist.store(true, Ordering::SeqCst);
    let session = stack.session("pytest").await;
    let reply = stack
        .service
        .send(
            Some(session),
            "안녕",
            None,
            "pytest",
            None,
            |_, _, _| async { Ok(()) },
        )
        .await
        .unwrap();
    assert_eq!(reply.session_id, session);
    let (info, records) = stack.service.history(Some(session), 50).await.unwrap();
    assert_eq!(info.unwrap().id, session);
    let texts: Vec<&str> = records.iter().map(|r| r.content.as_str()).collect();
    assert_eq!(texts, ["안녕", REPLY]);
}

// ---- "new chat" must not pile up empty conversations -------------------------------------

#[tokio::test]
async fn new_chat_reuses_the_blank_latest_conversation() {
    let stack = Stack::new();
    stack.persist.store(true, Ordering::SeqCst);
    let first = stack.service.new_session(None).await.unwrap();
    // Rapid repeated presses while the chat is still empty: one conversation, not five.
    for _ in 0..5 {
        assert_eq!(stack.service.new_session(None).await.unwrap().id, first.id);
    }
    // Concurrent presses too.
    let ids = futures::future::join_all((0..8).map(|_| stack.service.new_session(None))).await;
    assert!(ids.into_iter().all(|r| r.unwrap().id == first.id));
    // Once it has a message, the next "new chat" is a new conversation.
    stack.send(first.id, "안녕").await.unwrap();
    let second = stack.service.new_session(None).await.unwrap();
    assert_ne!(second.id, first.id);
    assert_eq!(stack.service.new_session(None).await.unwrap().id, second.id);
}

#[tokio::test]
async fn blank_conversations_are_hidden_from_the_list_not_deleted() {
    let stack = Stack::new();
    stack.persist.store(true, Ordering::SeqCst);
    let used = stack.service.new_session(None).await.unwrap().id;
    stack.send(used, "안녕").await.unwrap();
    // Empty conversations left over from before the fix (made straight in the store).
    let mut blank = Vec::new();
    for _ in 0..3 {
        blank.push(stack.chats.create_session(None).await.unwrap().id);
    }
    let titled = stack.session("named but empty").await;
    let listed: Vec<Uuid> = stack
        .service
        .sessions(100)
        .await
        .unwrap()
        .iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(listed, [titled, used]);
    for id in blank {
        assert!(
            stack.chats.session(id).await.unwrap().is_some(),
            "hidden, not deleted"
        );
    }
    // The page is still filled after the blank ones are dropped.
    assert_eq!(stack.service.sessions(1).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_conversation_in_use_is_neither_reused_nor_hidden() {
    let stack = Stack::new();
    stack.persist.store(true, Ordering::SeqCst);
    let busy = stack.service.new_session(None).await.unwrap().id;
    let hold = stack.service.hold(busy);
    let other = stack.service.new_session(None).await.unwrap().id;
    assert_ne!(other, busy);
    assert!(stack
        .service
        .sessions(100)
        .await
        .unwrap()
        .iter()
        .any(|s| s.id == busy));
    drop(hold);
    assert_eq!(stack.service.new_session(None).await.unwrap().id, other);
}

#[tokio::test]
async fn unsaved_turns_keep_a_conversation_from_being_reused() {
    let stack = Stack::new();
    // memory.persist_chat off: nothing is written, but the conversation is not blank.
    let session = stack.service.new_session(None).await.unwrap().id;
    stack.send(session, "안녕").await.unwrap();
    let next = stack.service.new_session(None).await.unwrap().id;
    assert_ne!(next, session);
    let listed: Vec<Uuid> = stack
        .service
        .sessions(100)
        .await
        .unwrap()
        .iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(listed, [session]);
}

impl Stack {
    /// What the client is sent for a reply made of `pieces`, `apart` from each other.
    async fn sent(&self, pieces: &[String], apart: Duration) -> Vec<(i64, String)> {
        *self.models.pieces.lock().unwrap() = Some((pieces.to_vec(), apart));
        let session = self.session("pytest").await;
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sink = sent.clone();
        let reply = self
            .service
            .send(
                Some(session),
                "길게",
                None,
                "pytest",
                None,
                |_, index, text| {
                    sink.lock().unwrap().push((index, text));
                    async { Ok(()) }
                },
            )
            .await
            .unwrap();
        assert_eq!(reply.text, pieces.concat());
        let sent = sent.lock().unwrap().clone();
        assert_eq!(
            sent.iter().map(|(_, t)| t.as_str()).collect::<String>(),
            reply.text
        );
        assert!(sent.iter().enumerate().all(|(n, (i, _))| n as i64 == *i));
        sent
    }
}

#[tokio::test(start_paused = true)]
async fn a_fast_reply_is_sent_in_fewer_pieces_and_a_slow_one_as_it_comes() {
    let stack = Stack::new();
    let pieces: Vec<String> = (0..500).map(|i| format!("{i} ")).collect();
    // 500 pieces in one second: about 25 frames, and the first piece does not wait.
    let sent = stack.sent(&pieces, Duration::from_millis(2)).await;
    assert!((20..=30).contains(&sent.len()), "{}", sent.len());
    assert_eq!(sent[0].1, "0 ");
    // All at once: the first piece, then the rest.
    let sent = stack.sent(&pieces, Duration::ZERO).await;
    assert_eq!(sent.len(), 2);
    // A local model at 20 tokens a second: every token when it is made.
    let sent = stack.sent(&pieces[..40], Duration::from_millis(50)).await;
    assert_eq!(sent.len(), 40);
}
