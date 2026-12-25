//! Chat: conversation history + streaming replies from the loaded model, inside the context
//! lifecycle.
//!
//! Each turn: build the live context (summary + handoff + recalled verified memories + live
//! messages + input), measure it with the model's tokenizer, consolidate *before* replying when it
//! is past the urgent threshold, reply, then schedule background consolidation when it is past the
//! prepare threshold. Messages are archived (immutable) in the same transaction as the transcript
//! row.
//!
//! Hybrid routing: every turn is judged first ([`ChatModels::decide`]). A private one marks its
//! conversation local-only *before* any model sees it, and so does screen text in the prompt. The
//! mark stays, so the private turn is never part of a later cloud prompt.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
use lai_contracts::components::routing::{
    DecisionSource, RouteDecision, RouteHint, RouteTaken, RouteTier,
};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::ipc_payloads::ChatReplyPayload;
use lai_contracts::text_search::py_isspace;

use crate::consolidation::ConsolidationService;
use crate::context_manager::{BuildOptions, ContextManager, ContextPlan, SYSTEM_PROMPT};
use crate::memory_manager::MemoryManager;
use crate::routing::{is_pleasantry, NOT_SORTED};
use crate::util::{round_to, truncate_chars};

pub const HISTORY_LIMIT: i64 = 200;

/// The shortest time between two pieces sent to the client. A fast model makes hundreds of pieces a
/// second; each one sent wakes both processes and lays the chat out again. The first piece, and any
/// that comes after a pause, goes out at once.
const DELTA_EVERY: Duration = Duration::from_millis(40);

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

/// A reply being generated.
pub struct ChatGeneration {
    pub stream: ChunkStream,
    /// The model answering. It changes when a local model takes over; read it after the stream.
    pub route: Arc<Mutex<RouteTaken>>,
}

/// What the chat needs from the models (implemented by [`crate::routing::HybridRouter`]; tests
/// substitute a model that records the prompt it was given).
#[async_trait]
pub trait ChatModels: Send + Sync {
    /// How this message is routed. Without a router everything stays on this Mac.
    async fn decide(&self, _text: &str, _local_only: bool) -> RouteDecision {
        RouteDecision::private(DecisionSource::Rules, "no_router")
    }
    /// Fails when no model could answer, before anything of the turn is stored.
    async fn check(&self, _hint: RouteHint) -> LaiResult<()> {
        Ok(())
    }
    /// A title for a chat that begins with this message (`None`: leave it untitled).
    async fn title(&self, _user_text: &str) -> Option<String> {
        None
    }
    async fn generate(
        &self,
        messages: Vec<ChatMessage>,
        overrides: Option<SamplingOverrides>,
        actor: &str,
        request_id: Option<Uuid>,
        title: &str,
        hint: RouteHint,
    ) -> LaiResult<ChatGeneration>;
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
    /// Messages the tiny model could not sort (`not_sorted`) in each conversation. They stay on
    /// this Mac until a later turn sorts them, without locking the whole conversation.
    unsorted: Arc<Mutex<HashMap<Uuid, Vec<String>>>>,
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

/// A chat is named by its first real message: "hello" says nothing about it.
fn wants_title(session: &ChatSessionInfo, text: &str) -> bool {
    session.title.is_none() && session.message_count <= 4 && !is_pleasantry(text)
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
            unsorted: Arc::new(Mutex::new(HashMap::new())),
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
    /// no title the user gave it, not kept on this Mac by them, and nothing else (agent task,
    /// archived event, memory) about it.
    async fn is_blank(&self, session: &ChatSessionInfo) -> LaiResult<bool> {
        let cheap = session.message_count == 0
            && session.title.is_none()
            && !session.local_only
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

    /// The conversation a request is for (the latest, or a new one, when it names none).
    pub async fn session(&self, session_id: Option<Uuid>) -> LaiResult<ChatSessionInfo> {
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

    /// Keep a conversation on this Mac from now on.
    pub async fn mark_local_only(&self, session_id: Uuid) -> LaiResult<ChatSessionInfo> {
        self.store.mark_local_only(session_id).await?;
        self.session(Some(session_id)).await
    }

    /// Judge a message, and mark its conversation local-only when it is private. Nothing of the
    /// message may reach a model before this returned.
    pub async fn decide(
        &self,
        session: &ChatSessionInfo,
        text: &str,
        local_only: bool,
    ) -> LaiResult<RouteDecision> {
        let decision = self
            .models
            .decide(text, local_only || session.local_only)
            .await;
        if decision.reason == NOT_SORTED {
            // The tiny model failed or timed out: this turn stays on this Mac (fail-closed), but
            // the conversation is not marked local-only for good. Keep the message so a later
            // turn sorts it again before anything of it may reach the cloud.
            if !session.local_only {
                self.unsorted
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry(session.id)
                    .or_default()
                    .push(text.to_string());
            }
            return Ok(decision);
        }
        if decision.is_private() {
            if !session.local_only {
                self.store.mark_local_only(session.id).await?;
            }
            self.unsorted
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&session.id);
            return Ok(decision);
        }
        self.unsorted_decision(session, decision).await
    }

    /// A public decision for a conversation with messages the tiny model could not sort earlier:
    /// sort them again first. Until all of them are judged public, the conversation stays on this
    /// Mac; one judged private marks it local-only like any other private request.
    async fn unsorted_decision(
        &self,
        session: &ChatSessionInfo,
        decision: RouteDecision,
    ) -> LaiResult<RouteDecision> {
        let pending = self
            .unsorted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&session.id)
            .cloned()
            .unwrap_or_default();
        for earlier in &pending {
            let sorted = self.models.decide(earlier, false).await;
            if sorted.reason == NOT_SORTED {
                // Still unsorted: this turn stays on this Mac too, and it is tried again later.
                return Ok(RouteDecision::private(DecisionSource::Rules, NOT_SORTED));
            }
            if sorted.is_private() {
                if !session.local_only {
                    self.store.mark_local_only(session.id).await?;
                }
                self.unsorted
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&session.id);
                return Ok(sorted);
            }
        }
        if !pending.is_empty() {
            self.unsorted
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&session.id);
        }
        Ok(decision)
    }

    /// `decision`, or the private one when the conversation became local-only since it was made
    /// (a tool run read the screen, the user marked it).
    async fn still_valid(
        &self,
        session: &ChatSessionInfo,
        decision: RouteDecision,
    ) -> RouteDecision {
        if session.local_only && !decision.is_private() {
            RouteDecision::private(DecisionSource::LocalOnly, "conversation_local_only")
        } else {
            decision
        }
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
        for_cloud: bool,
    ) -> LaiResult<ContextPlan> {
        self.context
            .build_with(
                session_id,
                Some(text),
                BuildOptions {
                    reserve,
                    live,
                    for_cloud,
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
        for_cloud: bool,
    ) -> LaiResult<ContextPlan> {
        let mut plan = self
            .build(session_id, text, reserve, None, for_cloud)
            .await?;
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
                plan = self
                    .build(session_id, text, reserve, None, for_cloud)
                    .await?;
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
                .build(session_id, text, reserve, Some(live.clone()), for_cloud)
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

    /// Generate a reply. `on_delta(session_id, index, text)` is awaited for every piece sent: all the
    /// text in order, at most one piece every [`DELTA_EVERY`].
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
        self.send_with_results(
            session_id, text, None, None, overrides, actor, request_id, on_delta,
        )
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
        let first_turn = wants_title(&session, text);
        let persist = (self.persist)();
        let mut message_id = None;
        let mut tokens = vec![0, 0];
        if persist {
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
                .append(
                    session.id,
                    ChatRole::Assistant,
                    reply.to_string(),
                    tokens[1],
                )
                .await?;
            message_id = Some(record.id);
            if first_turn && !reply.is_empty() {
                self.name_session(session.id, text);
            }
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
            model_id: String::new(),
            duration_ms: round_to(started.elapsed().as_secs_f64() * 1000.0, 3),
            tool_task_id: None,
            route: None,
        })
    }

    /// `send`, with `tool_results` (what tools found for this message, untrusted) shown to the
    /// model after the user's text. Only the user's text is stored as their message; the results
    /// count against the context budget of this reply. `decision` is the message's routing when the
    /// caller already asked for it ([`ChatService::decide`]); it is made here otherwise.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_with_results<F, Fut>(
        &self,
        session_id: Option<Uuid>,
        text: &str,
        tool_results: Option<&str>,
        decision: Option<RouteDecision>,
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
        let decision = match decision {
            Some(decision) => self.still_valid(&session, decision).await,
            None => self.decide(&session, text, false).await?,
        };
        let mut hint = decision.hint();
        self.models.check(hint).await?;
        let first_turn = wants_title(&session, text);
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
            let made = self
                .plan(session.id, &model_text, reserve, !hint.is_private())
                .await?;
            if made.screen_capture.is_some() {
                if !hint.is_private() {
                    // Screen text is in the prompt: this turn, and the conversation from here on,
                    // stays on this Mac.
                    self.store.mark_local_only(session.id).await?;
                    hint = RouteHint::default();
                    self.models.check(hint).await?;
                }
                // Screen text is never small talk, even in a conversation that is already
                // local-only.
                hint = hint.without_tiny();
            }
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
            if first_turn {
                // Now, not after the reply: a large local model may take minutes for that.
                self.name_session(session.id, text);
            }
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
        // Another message of this conversation may have made it local-only while this prompt was
        // built, and be part of the prompt. It marks before it stores, so looking again now is
        // enough.
        if !hint.is_private() && self.session(Some(session.id)).await?.local_only {
            hint = RouteHint::default();
            self.models.check(hint).await?;
        }
        let mut route: Option<RouteTaken> = None;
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
            let generation = self
                .models
                .generate(messages, overrides, actor, request_id, &title, hint)
                .await?;
            let taken = generation.route.clone();
            let mut chunks = generation.stream;
            // The screen capture's text is only consumed once the model actually answered
            // (first output, or completion): a generation that fails before producing anything
            // leaves the capture for the next try (P5-L2).
            let mut screen_marked = false;
            // What the client has not been sent yet, and when the next piece may go out.
            let mut unsent = String::new();
            let mut due = tokio::time::Instant::now();
            let mut index = 0;
            loop {
                let next = tokio::select! {
                    biased;
                    next = chunks.next() => next,
                    _ = tokio::time::sleep_until(due), if !unsent.is_empty() => {
                        due = tokio::time::Instant::now() + DELTA_EVERY;
                        on_delta(session.id, index, std::mem::take(&mut unsent)).await?;
                        index += 1;
                        continue;
                    }
                };
                let last = !matches!(&next, Some(Ok(chunk)) if !chunk.finished);
                if last && !unsent.is_empty() {
                    on_delta(session.id, index, std::mem::take(&mut unsent)).await?;
                }
                let Some(chunk) = next else {
                    return Ok(None);
                };
                let chunk = chunk?;
                if !screen_marked {
                    if let Some(made) = &plan {
                        self.context.screen_used(made).await;
                    }
                    screen_marked = true;
                }
                if chunk.finished {
                    route = Some(taken.lock().unwrap_or_else(|e| e.into_inner()).clone());
                    return Ok(Some(chunk));
                }
                unsent.push_str(&chunk.text);
                partial.pieces.push(chunk.text);
                let now = tokio::time::Instant::now();
                if now >= due && !unsent.is_empty() {
                    due = now + DELTA_EVERY;
                    on_delta(session.id, index, std::mem::take(&mut unsent)).await?;
                    index += 1;
                }
            }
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
        let mut completion_tokens = final_chunk.completion_tokens.unwrap_or(0);
        if route
            .as_ref()
            .is_some_and(|r| r.tier != RouteTier::HeavyLocal)
        {
            // Another tokenizer, and cloud models also count their hidden thinking. This number is
            // the message's size in later prompts, so it has to be the text's own.
            completion_tokens = self
                .context
                .llm()
                .count_texts(vec![reply.clone()])
                .await?
                .into_iter()
                .next()
                .unwrap_or(completion_tokens);
        }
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
            model_id: route.as_ref().map_or(String::new(), |r| r.model_id.clone()),
            duration_ms: round_to(started.elapsed().as_secs_f64() * 1000.0, 3),
            tool_task_id: None,
            route,
        })
    }

    /// Give a new conversation a title in the background (never one the user typed over).
    fn name_session(&self, session_id: Uuid, text: &str) {
        let (models, store) = (self.models.clone(), self.store.clone());
        let text = text.to_string();
        tokio::spawn(async move {
            let Some(title) = models.title(&text).await else {
                return;
            };
            if let Err(err) = store.set_auto_title(session_id, title).await {
                log::warn!("chat.title_not_saved error={}", err.message);
            }
        });
    }
}
