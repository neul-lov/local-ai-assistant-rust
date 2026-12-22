//! Chat: conversation history + streaming replies from the loaded model, inside the context
//! lifecycle.
//!
//! Each turn: build the live context (summary + handoff + recalled verified memories + live
//! messages + input), measure it with the model's tokenizer, consolidate *before* replying when it
//! is past the urgent threshold, reply, then schedule background consolidation when it is past the
//! prepare threshold. Messages are archived (immutable) in the same transaction as the transcript
//! row.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use futures::StreamExt;
use uuid::Uuid;

use lai_contracts::base::utc_now;
use lai_contracts::chat::{ChatRecord, ChatRole, ChatSessionInfo, ChatStore};
use lai_contracts::components::context::{ConsolidationTrigger, ContextLevel, ContextStatus};
use lai_contracts::components::memory::{ErasureTarget, Principal, PrincipalKind};
use lai_contracts::components::model_runtime::{
    ChatMessage, ChunkStream, FinishReason, GenerationChunk, SamplingOverrides,
};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::ipc_payloads::ChatReplyPayload;
use lai_contracts::text_search::py_isspace;

use crate::consolidation::ConsolidationService;
use crate::context_manager::{BuildOptions, ContextManager, ContextPlan, SYSTEM_PROMPT};
use crate::memory_manager::MemoryManager;
use crate::model_service::ModelService;
use crate::util::{round_to, truncate_chars};

pub const HISTORY_LIMIT: i64 = 200;

fn retention_principal() -> Principal {
    Principal {
        kind: PrincipalKind::System,
        name: "retention".into(),
        session_id: None,
        task_id: None,
    }
}

/// A setting read on every use (`memory.persist_chat`, `memory.auto_consolidate`).
pub type FlagSource = Arc<dyn Fn() -> bool + Send + Sync>;

/// What the chat needs from the Model Runtime (implemented by [`ModelService`]; tests substitute a
/// model that records the prompt it was given).
#[async_trait]
pub trait ChatModels: Send + Sync {
    /// Id of the model in the status (`ModelService.status().model.id`), if any.
    fn status_model_id(&self) -> Option<String>;
    async fn generate(
        &self,
        messages: Vec<ChatMessage>,
        overrides: Option<SamplingOverrides>,
        actor: &str,
        request_id: Option<Uuid>,
        title: &str,
    ) -> LaiResult<ChunkStream>;
}

#[async_trait]
impl ChatModels for ModelService {
    fn status_model_id(&self) -> Option<String> {
        self.status().model.map(|m| m.id)
    }

    async fn generate(
        &self,
        messages: Vec<ChatMessage>,
        overrides: Option<SamplingOverrides>,
        actor: &str,
        request_id: Option<Uuid>,
        title: &str,
    ) -> LaiResult<ChunkStream> {
        ModelService::generate(self, messages, overrides, actor, request_id, title, None).await
    }
}

pub struct ChatService {
    store: Arc<dyn ChatStore>,
    models: Arc<dyn ChatModels>,
    persist: FlagSource,
    memory: Arc<MemoryManager>,
    context: Arc<ContextManager>,
    consolidation: Arc<ConsolidationService>,
    auto: FlagSource,
    /// Turns of a session held only in RAM while `memory.persist_chat` is off, so the model still
    /// sees the conversation. Never written to disk; gone on restart, `memory.clear` or when saving
    /// is turned back on.
    unsaved: Arc<Mutex<HashMap<Uuid, Vec<ChatMessage>>>>,
    busy: BusySessions,
    /// One "new chat" at a time, so rapid repeated requests all see the blank one just made.
    creating: Arc<tokio::sync::Mutex<()>>,
}

fn role_message(role: ChatRole, content: String) -> ChatMessage {
    match role {
        ChatRole::User => ChatMessage::user(content),
        ChatRole::Assistant => ChatMessage::assistant(content),
    }
}

/// Extra rows `sessions` reads so hiding blank conversations still fills the requested page.
const BLANK_SESSION_SLACK: i64 = 200;

fn session_not_found(session_id: Uuid) -> LaiError {
    LaiError::not_found("chat session not found").detail("session_id", session_id.to_string())
}

/// Sessions with a chat request in flight, counted (two requests may share one session).
type BusySessions = Arc<Mutex<HashMap<Uuid, usize>>>;

/// Marks a session busy until dropped, so "new chat" never hands out a session a reply or a
/// chat tool run is still working in, and the list keeps showing it.
pub struct SessionHold {
    busy: BusySessions,
    session_id: Uuid,
}

impl Drop for SessionHold {
    fn drop(&mut self) {
        let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = busy.get_mut(&self.session_id) {
            *n -= 1;
            if *n == 0 {
                busy.remove(&self.session_id);
            }
        }
    }
}

fn keep_unsaved(
    unsaved: &Mutex<HashMap<Uuid, Vec<ChatMessage>>>,
    session_id: Uuid,
    user_text: &str,
    reply: &str,
) {
    let mut all = unsaved.lock().unwrap_or_else(|e| e.into_inner());
    let turns = all.entry(session_id).or_default();
    turns.push(ChatMessage::user(user_text));
    if !reply.is_empty() {
        turns.push(ChatMessage::assistant(reply));
    }
    let limit = HISTORY_LIMIT as usize;
    if turns.len() > limit {
        let excess = turns.len() - limit;
        turns.drain(..excess);
    }
}

/// Keeps what the user already saw when the reply is cut short. On an error the service saves it
/// itself; when the request is cancelled (the future dropped) this guard saves it on drop.
struct Partial {
    store: Arc<dyn ChatStore>,
    unsaved: Arc<Mutex<HashMap<Uuid, Vec<ChatMessage>>>>,
    session_id: Uuid,
    user_text: String,
    persist: bool,
    pieces: Vec<String>,
    armed: bool,
}

impl Partial {
    fn text(&self) -> String {
        self.pieces.concat()
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let reply = self.text();
        if self.persist && !self.pieces.is_empty() {
            // Python shields this append from the cancellation.
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let store = self.store.clone();
                let session_id = self.session_id;
                runtime.spawn(async move {
                    if let Err(err) = store
                        .append(session_id, ChatRole::Assistant, reply, 0)
                        .await
                    {
                        log::error!("chat.partial_reply_not_saved error={err}");
                    }
                });
            }
        } else if !self.persist {
            keep_unsaved(&self.unsaved, self.session_id, &self.user_text, &reply);
        }
    }
}

impl ChatService {
    /// Python default: `auto_consolidate = lambda: True` (see [`ChatService::with_auto_consolidate`]).
    pub fn new(
        store: Arc<dyn ChatStore>,
        models: Arc<dyn ChatModels>,
        persist: FlagSource,
        memory: Arc<MemoryManager>,
        context: Arc<ContextManager>,
        consolidation: Arc<ConsolidationService>,
    ) -> Self {
        Self {
            store,
            models,
            persist,
            memory,
            context,
            consolidation,
            auto: Arc::new(|| true),
            unsaved: Arc::new(Mutex::new(HashMap::new())),
            busy: Arc::new(Mutex::new(HashMap::new())),
            creating: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Hold `session_id` as in use for as long as the returned guard lives.
    pub fn hold(&self, session_id: Uuid) -> SessionHold {
        *self
            .busy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id)
            .or_default() += 1;
        SessionHold {
            busy: self.busy.clone(),
            session_id,
        }
    }

    /// Nothing in it yet: no saved message, no turn kept only in memory, no request in flight,
    /// no title the user gave it, and nothing else (agent task, archived event, memory) about it.
    async fn is_blank(&self, session: &ChatSessionInfo) -> LaiResult<bool> {
        let cheap = session.message_count == 0
            && session.title.is_none()
            && !self
                .unsaved
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&session.id)
                .is_some_and(|turns| !turns.is_empty())
            && !self
                .busy
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&session.id);
        Ok(cheap && !self.store.has_activity(session.id).await?)
    }

    pub fn with_auto_consolidate(mut self, auto: FlagSource) -> Self {
        self.auto = auto;
        self
    }

    /// Drop every turn that was kept only in memory (`memory.clear`).
    pub fn forget_unsaved(&self) {
        self.unsaved
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// System prompt + as many of the newest earlier messages as fit the model's window + input.
    async fn fit_unsaved(
        &self,
        earlier: Vec<ChatMessage>,
        text: &str,
        reserve: Option<i64>,
    ) -> LaiResult<Vec<ChatMessage>> {
        let llm = self.context.llm();
        let limit = self.context.limit();
        let reserve = reserve.unwrap_or_else(|| llm.reserve_tokens());
        let system = ChatMessage::system(SYSTEM_PROMPT);
        let user = ChatMessage::user(text);
        let counts = llm
            .count_texts(earlier.iter().map(|m| m.content.clone()).collect())
            .await?;
        // Rough cut first (per-message counts plus a few template tokens each), then the real count.
        let fixed: i64 = llm
            .count_texts(vec![SYSTEM_PROMPT.to_string(), text.to_string()])
            .await?
            .iter()
            .sum::<i64>()
            + 8;
        let mut total = fixed + counts.iter().map(|n| n + 4).sum::<i64>();
        let mut start = 0;
        while start < earlier.len() && total + reserve > limit {
            total -= counts.get(start).copied().unwrap_or(0) + 4;
            start += 1;
        }
        let mut kept = &earlier[start..];
        loop {
            let mut messages = Vec::with_capacity(kept.len() + 2);
            messages.push(system.clone());
            messages.extend(kept.iter().cloned());
            messages.push(user.clone());
            if llm.count_tokens(messages.clone()).await? + reserve <= limit {
                return Ok(messages);
            }
            if kept.is_empty() {
                return Err(LaiError::context_overflow(
                    "the message does not fit in the model's context",
                )
                .detail("limit_tokens", limit));
            }
            kept = &kept[1..];
        }
    }

    async fn session(&self, session_id: Option<Uuid>) -> LaiResult<ChatSessionInfo> {
        if let Some(session_id) = session_id {
            return self
                .store
                .session(session_id)
                .await?
                .ok_or_else(|| session_not_found(session_id));
        }
        match self.store.latest_session().await? {
            Some(latest) => Ok(latest),
            None => self.store.create_session(None).await,
        }
    }

    /// Apply `memory.retention_days` (0 keeps everything) through the erasure procedure: raw
    /// transcripts older than the cutoff go; long-term memories keep their cited excerpt.
    pub async fn prune_expired(&self, retention_days: i64) -> LaiResult<i64> {
        if retention_days <= 0 {
            return Ok(0);
        }
        let cutoff = utc_now().plus_seconds(-(retention_days as f64) * 86_400.0);
        let report = self
            .memory
            .erase(
                ErasureTarget::Retention,
                None,
                &retention_principal(),
                Some(format!("retention {retention_days} days")),
                Some(cutoff),
            )
            .await?;
        Ok(report.removed.get("chat_messages").copied().unwrap_or(0))
    }

    /// A new conversation. When the most recent one is still blank (see `is_blank`) it is handed
    /// back instead, so pressing "new chat" again and again does not pile up empty conversations.
    pub async fn new_session(&self, title: Option<String>) -> LaiResult<ChatSessionInfo> {
        let _one_at_a_time = self.creating.lock().await;
        if title.is_none() {
            if let Some(latest) = self.store.latest_session().await? {
                if self.is_blank(&latest).await? {
                    return Ok(latest);
                }
            }
        }
        self.store.create_session(title).await
    }

    /// Conversations, newest first, without blank ones (hidden, not deleted).
    pub async fn sessions(&self, limit: i64) -> LaiResult<Vec<ChatSessionInfo>> {
        // Blank conversations are filtered after the query, so ask for some spare rows; with
        // `new_session` reusing a blank one there are few of them.
        let wanted = limit.max(0);
        let fetched = self
            .store
            .sessions(wanted.saturating_add(BLANK_SESSION_SLACK))
            .await?;
        let mut shown = Vec::new();
        for session in fetched {
            if shown.len() as i64 >= wanted {
                break;
            }
            if !self.is_blank(&session).await? {
                shown.push(session);
            }
        }
        Ok(shown)
    }

    pub async fn rename_session(
        &self,
        session_id: Uuid,
        title: Option<String>,
    ) -> LaiResult<ChatSessionInfo> {
        let title = title
            .map(|t| t.trim_matches(py_isspace).to_string())
            .filter(|t| !t.is_empty());
        self.store
            .rename_session(session_id, title)
            .await?
            .ok_or_else(|| session_not_found(session_id))
    }

    pub async fn history(
        &self,
        session_id: Option<Uuid>,
        limit: i64,
    ) -> LaiResult<(Option<ChatSessionInfo>, Vec<ChatRecord>)> {
        let info = match session_id {
            Some(id) => self.store.session(id).await?,
            None => self.store.latest_session().await?,
        };
        let Some(info) = info else {
            if let Some(id) = session_id {
                return Err(session_not_found(id));
            }
            return Ok((None, Vec::new()));
        };
        let records = self.store.history(info.id, limit, false).await?;
        Ok((Some(info), records))
    }

    pub async fn context_status(&self, session_id: Option<Uuid>) -> LaiResult<ContextStatus> {
        let session = self.session(session_id).await?;
        Ok(self.context.build(session.id, None).await?.status)
    }

    async fn build(
        &self,
        session_id: Uuid,
        text: &str,
        reserve: Option<i64>,
        live: Option<Vec<lai_contracts::components::context::LiveItem>>,
    ) -> LaiResult<ContextPlan> {
        self.context
            .build_with(
                session_id,
                Some(text),
                BuildOptions {
                    reserve,
                    live,
                    ..BuildOptions::default()
                },
            )
            .await
    }

    async fn plan(
        &self,
        session_id: Uuid,
        text: &str,
        reserve: Option<i64>,
    ) -> LaiResult<ContextPlan> {
        let mut plan = self.build(session_id, text, reserve, None).await?;
        if matches!(plan.status.level, ContextLevel::Urgent | ContextLevel::Over) {
            // Never wait for the limit: consolidate before this reply. A failed run changes nothing
            // (the old context stays live), so the reply goes ahead while the context still fits.
            let report = match self
                .consolidation
                .consolidate(session_id, ConsolidationTrigger::Urgent)
                .await
            {
                Ok(report) => report,
                Err(err) => {
                    log::error!("context.urgent_consolidation_failed error={err}");
                    None
                }
            };
            if report.is_some() {
                plan = self.build(session_id, text, reserve, None).await?;
            }
        }
        let mut live = plan.live.clone();
        while plan.status.level == ContextLevel::Over && !live.is_empty() {
            // Last resort when consolidation could not shrink the context (it failed, or the
            // model's window is tiny): leave the oldest live messages out of THIS prompt only. They
            // stay live in the database and are consolidated (summarized) by a later run.
            let excess = plan.status.used_tokens - plan.status.limit_tokens;
            let mut dropped = 0;
            while !live.is_empty() && dropped < excess {
                dropped += live[0].token_count + 4;
                live.remove(0);
            }
            plan = self
                .build(session_id, text, reserve, Some(live.clone()))
                .await?;
            log::warn!("context.window_trimmed kept_messages={}", live.len());
        }
        if plan.status.level == ContextLevel::Over {
            return Err(LaiError::context_overflow(
                "the message does not fit in the context even after consolidation",
            )
            .detail("used_tokens", plan.status.used_tokens)
            .detail("limit_tokens", plan.status.limit_tokens));
        }
        Ok(plan)
    }

    /// Generate a reply. `on_delta(session_id, index, text)` is awaited for every streamed piece.
    pub async fn send<F, Fut>(
        &self,
        session_id: Option<Uuid>,
        text: &str,
        overrides: Option<SamplingOverrides>,
        actor: &str,
        request_id: Option<Uuid>,
        on_delta: F,
    ) -> LaiResult<ChatReplyPayload>
    where
        F: FnMut(Uuid, i64, String) -> Fut + Send,
        Fut: Future<Output = LaiResult<()>> + Send,
    {
        self.send_with_results(session_id, text, None, overrides, actor, request_id, on_delta)
            .await
    }

    /// A turn whose reply the app already knows: stored and sent like any other, without the model.
    pub async fn send_known<F, Fut>(
        &self,
        session_id: Option<Uuid>,
        text: &str,
        reply: &str,
        mut on_delta: F,
    ) -> LaiResult<ChatReplyPayload>
    where
        F: FnMut(Uuid, i64, String) -> Fut + Send,
        Fut: Future<Output = LaiResult<()>> + Send,
    {
        let started = Instant::now();
        let session = self.session(session_id).await?;
        let _hold = self.hold(session.id);
        let mut message_id = None;
        let mut tokens = vec![0, 0];
        if (self.persist)() {
            // As in `send_with_results`: nothing is counted twice, and a stored turn needs its size.
            tokens = self
                .context
                .llm()
                .count_texts(vec![text.to_string(), reply.to_string()])
                .await?;
            tokens.resize(2, 0);
            self.unsaved
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&session.id);
            self.store
                .append(session.id, ChatRole::User, text.to_string(), tokens[0])
                .await?;
            let record = self
                .store
                .append(session.id, ChatRole::Assistant, reply.to_string(), tokens[1])
                .await?;
            message_id = Some(record.id);
        } else {
            keep_unsaved(&self.unsaved, session.id, text, reply);
        }
        on_delta(session.id, 0, reply.to_string()).await?;
        Ok(ChatReplyPayload {
            session_id: session.id,
            message_id,
            text: reply.to_string(),
            finish_reason: FinishReason::Stop,
            prompt_tokens: 0,
            completion_tokens: tokens[1],
            model_id: self.models.status_model_id().unwrap_or_default(),
            duration_ms: round_to(started.elapsed().as_secs_f64() * 1000.0, 3),
            tool_task_id: None,
        })
    }

    /// `send`, with `tool_results` (what tools found for this message, untrusted) shown to the
    /// model after the user's text. Only the user's text is stored as their message; the results
    /// count against the context budget of this reply.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_with_results<F, Fut>(
        &self,
        session_id: Option<Uuid>,
        text: &str,
        tool_results: Option<&str>,
        overrides: Option<SamplingOverrides>,
        actor: &str,
        request_id: Option<Uuid>,
        mut on_delta: F,
    ) -> LaiResult<ChatReplyPayload>
    where
        F: FnMut(Uuid, i64, String) -> Fut + Send,
        Fut: Future<Output = LaiResult<()>> + Send,
    {
        let model_text = match tool_results {
            Some(results) if !results.trim().is_empty() => format!("{text}\n\n{results}"),
            _ => text.to_string(),
        };
        let session = self.session(session_id).await?;
        let _hold = self.hold(session.id);
        let persist = (self.persist)();
        // The generation reserve is this request's max_tokens when it sets one.
        let reserve = overrides
            .as_ref()
            .and_then(|o| o.max_tokens)
            .filter(|n| *n != 0);
        let mut plan: Option<ContextPlan> = None;
        let messages = if persist {
            self.unsaved
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&session.id);
            let made = self.plan(session.id, &model_text, reserve).await?;
            let messages = made.messages.clone();
            plan = Some(made);
            let user_tokens = self
                .context
                .llm()
                .count_texts(vec![text.to_string()])
                .await?
                .into_iter()
                .next()
                .unwrap_or(0);
            self.store
                .append(session.id, ChatRole::User, text.to_string(), user_tokens)
                .await?;
            messages
        } else {
            // Nothing is stored for this turn, so there is no lifecycle to manage. The model still
            // sees the saved live messages and this session's unsaved turns, newest first within
            // its window.
            let previous = self.store.history(session.id, HISTORY_LIMIT, true).await?;
            let mut earlier: Vec<ChatMessage> = previous
                .into_iter()
                .map(|r| role_message(r.role, r.content))
                .collect();
            earlier.extend(
                self.unsaved
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&session.id)
                    .cloned()
                    .unwrap_or_default(),
            );
            self.fit_unsaved(earlier, &model_text, reserve).await?
        };
        let model_id = self.models.status_model_id();
        let started = Instant::now();
        let mut partial = Partial {
            store: self.store.clone(),
            unsaved: self.unsaved.clone(),
            session_id: session.id,
            user_text: text.to_string(),
            persist,
            pieces: Vec::new(),
            armed: true,
        };
        let title = format!("Reply: {}", truncate_chars(text, 60));
        let streamed: LaiResult<Option<GenerationChunk>> = async {
            let mut chunks = self
                .models
                .generate(messages, overrides, actor, request_id, &title)
                .await?;
            // The screen capture's text is only consumed once the model actually answered
            // (first output, or completion): a generation that fails before producing anything
            // leaves the capture for the next try (P5-L2).
            let mut screen_marked = false;
            while let Some(chunk) = chunks.next().await {
                let chunk = chunk?;
                if !screen_marked {
                    if let Some(made) = &plan {
                        self.context.screen_used(made).await;
                    }
                    screen_marked = true;
                }
                if chunk.finished {
                    return Ok(Some(chunk));
                }
                partial.pieces.push(chunk.text.clone());
                on_delta(session.id, partial.pieces.len() as i64 - 1, chunk.text).await?;
            }
            Ok(None)
        }
        .await;
        partial.armed = false;
        let reply = partial.text();
        let final_chunk = match streamed {
            Ok(final_chunk) => final_chunk,
            Err(err) => {
                if persist && !partial.pieces.is_empty() {
                    // Keep what the user already saw.
                    self.store
                        .append(session.id, ChatRole::Assistant, reply, 0)
                        .await?;
                } else if !persist {
                    keep_unsaved(&self.unsaved, session.id, text, &reply);
                }
                return Err(err);
            }
        };
        if !persist {
            keep_unsaved(&self.unsaved, session.id, text, &reply);
        }
        let Some(final_chunk) = final_chunk else {
            return Err(LaiError::model(
                "the model stopped without finishing the reply",
            ));
        };
        let completion_tokens = final_chunk.completion_tokens.unwrap_or(0);
        let mut message_id = None;
        if persist && !reply.is_empty() {
            let record = self
                .store
                .append(
                    session.id,
                    ChatRole::Assistant,
                    reply.clone(),
                    completion_tokens,
                )
                .await?;
            message_id = Some(record.id);
        }
        if let Some(plan) = plan {
            let used_after =
                plan.status.prompt_tokens + completion_tokens + plan.status.reserve_tokens;
            self.context.observe_turn(session.id, used_after);
            let (prepare, _) = self
                .context
                .thresholds(session.id, plan.status.limit_tokens);
            if (self.auto)() && used_after >= prepare {
                self.consolidation
                    .schedule(session.id, ConsolidationTrigger::Prepare);
            }
        }
        Ok(ChatReplyPayload {
            session_id: session.id,
            message_id,
            text: reply,
            finish_reason: final_chunk.finish_reason.unwrap_or(FinishReason::Stop),
            prompt_tokens: final_chunk.prompt_tokens.unwrap_or(0),
            completion_tokens,
            model_id: model_id.unwrap_or_default(),
            duration_ms: round_to(started.elapsed().as_secs_f64() * 1000.0, 3),
            tool_task_id: None,
        })
    }
}
