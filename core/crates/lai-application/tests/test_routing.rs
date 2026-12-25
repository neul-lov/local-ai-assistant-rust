//! Hybrid routing: what goes to the cloud, what must not, and which local model is in memory when.
//! The cloud is a scripted model in this process; the engines are the fakes of `common`.

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use serde_json::json;
use uuid::Uuid;

use lai_application::chat_service::{ChatModels, ChatService};
use lai_application::cloud_account::CloudAccount;
use lai_application::consolidation::ConsolidationService;
use lai_application::context_manager::ContextManager;
use lai_application::memory::ModelMemoryGovernor;
use lai_application::memory_manager::MemoryManager;
use lai_application::model_service::ModelService;
use lai_application::routing::{
    clean_title, combine, parse_opinion, pleasantry_reply, HybridRouter, Opinion, RouterDeps,
    Stitch,
};
use lai_application::tasks::TaskRegistry;
use lai_contracts::chat::ChatStore;
use lai_contracts::components::accounts::{Secret, SecretStore};
use lai_contracts::components::governor::{InferencePacing, PressureLevel};
use lai_contracts::components::llm::{CompleteOptions, Completion, LanguageModel};
use lai_contracts::components::model_runtime::{
    ChatMessage, ChunkStream, FinishReason, GenerationChunk, ModelState, SamplingOverrides,
};
use lai_contracts::components::routing::{
    CloudFailure, CloudModel, CloudState, Complexity, DecisionSource, RequestRouter,
    RequestSensitivity, RouteHint, RouteTier, RoutingMode, RETRY_AFTER_DETAIL,
};
use lai_contracts::components::screen::{ScreenContext, ScreenContextSource};
use lai_contracts::config::ModelsConfig;
use lai_contracts::errors::{ErrorKind, LaiError, LaiResult};
use lai_contracts::ipc_payloads::ChatReplyPayload;
use lai_contracts::settings::setting_definitions;
use lai_contracts::{JsonMap, JsonValue};

use common::db::FakeDb;
use common::{model, small_params, FakeCatalog, FakeFactory, FakeProbe, MemAudit, World, GB};

const TINY: &str = "tiny-router.gguf";
const HEAVY: &str = "heavy.gguf";
const CLOUD_ANSWER: &str = "An answer from the cloud.";

// --------------------------------------------------------------------------- a scripted cloud

#[derive(Clone)]
enum Cloud {
    Says(&'static str),
    Fails(CloudFailure, Option<i64>),
    /// Says this much, then breaks off.
    Breaks(&'static str, CloudFailure),
    /// Says this and then nothing more until it is dropped.
    Hangs(&'static str),
}

#[derive(Default)]
struct ScriptedCloud {
    script: Mutex<VecDeque<Cloud>>,
    seen: Mutex<Vec<Vec<ChatMessage>>>,
    unconfigured: Mutex<bool>,
}

impl ScriptedCloud {
    fn push(&self, next: Cloud) -> &Self {
        self.script.lock().unwrap().push_back(next);
        self
    }

    fn calls(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn all_text(&self) -> String {
        let seen = self.seen.lock().unwrap();
        seen.iter().flatten().map(|m| m.content.as_str()).collect()
    }

    fn next(&self, messages: Vec<ChatMessage>) -> Cloud {
        self.seen.lock().unwrap().push(messages);
        let next = self.script.lock().unwrap().pop_front();
        next.unwrap_or(Cloud::Says(CLOUD_ANSWER))
    }
}

fn failed(failure: CloudFailure, retry_after: Option<i64>) -> LaiError {
    let err = failure.error(None);
    match retry_after {
        Some(s) => err.detail(RETRY_AFTER_DETAIL, s),
        None => err,
    }
}

fn piece(text: &str) -> LaiResult<GenerationChunk> {
    Ok(GenerationChunk {
        id: Uuid::nil(),
        text: text.into(),
        finished: false,
        finish_reason: None,
        prompt_tokens: None,
        completion_tokens: None,
    })
}

#[async_trait]
impl LanguageModel for ScriptedCloud {
    fn model_id(&self) -> Option<String> {
        Some("free/model".into())
    }
    fn context_length(&self) -> Option<i64> {
        Some(8000)
    }
    fn reserve_tokens(&self) -> i64 {
        100
    }
    fn constrains_json(&self) -> bool {
        false
    }
    async fn count_tokens(&self, _: Vec<ChatMessage>) -> LaiResult<i64> {
        unreachable!("the router counts by itself")
    }
    async fn count_texts(&self, _: Vec<String>) -> LaiResult<Vec<i64>> {
        unreachable!("the router counts by itself")
    }
    async fn complete(
        &self,
        messages: Vec<ChatMessage>,
        _: CompleteOptions,
    ) -> LaiResult<Completion> {
        match self.next(messages) {
            Cloud::Says(text) => Ok(Completion {
                text: text.into(),
                finish_reason: "stop".into(),
                prompt_tokens: 1,
                completion_tokens: 1,
            }),
            Cloud::Fails(f, wait) => Err(failed(f, wait)),
            Cloud::Breaks(_, f) => Err(failed(f, None)),
            Cloud::Hangs(_) => std::future::pending().await,
        }
    }
}

#[async_trait]
impl CloudModel for ScriptedCloud {
    async fn configured(&self) -> bool {
        !*self.unconfigured.lock().unwrap()
    }
    async fn stream(
        &self,
        messages: Vec<ChatMessage>,
        _: SamplingOverrides,
        _: Option<String>,
    ) -> LaiResult<ChunkStream> {
        let pieces = |text: &str| -> Vec<LaiResult<GenerationChunk>> {
            let chars: Vec<char> = text.chars().collect();
            chars
                .chunks(4)
                .map(|c| piece(&c.iter().collect::<String>()))
                .collect()
        };
        let mut chunks = match self.next(messages) {
            Cloud::Fails(f, wait) => return Err(failed(f, wait)),
            Cloud::Hangs(text) => {
                return Ok(stream::iter(pieces(text)).chain(stream::pending()).boxed())
            }
            Cloud::Breaks(text, f) => {
                let mut chunks = pieces(text);
                chunks.push(Err(failed(f, None)));
                chunks
            }
            Cloud::Says(text) => pieces(text),
        };
        if chunks.last().is_some_and(|c| c.is_ok()) {
            chunks.push(Ok(GenerationChunk {
                finished: true,
                finish_reason: Some(FinishReason::Stop),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
                ..piece("").unwrap()
            }));
        }
        Ok(stream::iter(chunks).boxed())
    }
}

struct NoSecrets;

#[async_trait]
impl SecretStore for NoSecrets {
    async fn put(&self, _: &str, _: &str, _: &Secret) -> LaiResult<()> {
        Ok(())
    }
    async fn get(&self, _: &str, _: &str) -> LaiResult<Option<Secret>> {
        Ok(None)
    }
    async fn delete_service(&self, _: &str) -> LaiResult<i64> {
        Ok(0)
    }
}

// --------------------------------------------------------------------------- the rig

struct Screen(Mutex<Option<ScreenContext>>);

#[async_trait]
impl ScreenContextSource for Screen {
    async fn peek_context(&self) -> Option<ScreenContext> {
        self.0.lock().unwrap().clone()
    }
    async fn mark_used(&self, _: Uuid) {}
}

struct Rig {
    world: Arc<World>,
    cloud: Arc<ScriptedCloud>,
    models: Arc<ModelService>,
    router: Arc<HybridRouter>,
    governor: Arc<ModelMemoryGovernor>,
    values: Arc<Mutex<JsonMap>>,
    level: Arc<Mutex<PressureLevel>>,
    tasks: TaskRegistry,
    db: Arc<FakeDb>,
    chat: ChatService,
    memory: Arc<MemoryManager>,
    screen: Arc<Screen>,
}

fn id(name: &str) -> String {
    model(name, 0).id
}

fn rig_with(set: &[(&str, JsonValue)]) -> Rig {
    let mut values: JsonMap = setting_definitions()
        .iter()
        .map(|d| (d.key.clone(), d.default.clone()))
        .collect();
    values.insert("routing.worker_model_id".into(), json!(id(HEAVY)));
    // An endpoint that needs no key, so the account counts as ready.
    values.insert("routing.cloud_provider".into(), json!("custom"));
    values.insert(
        "routing.cloud_base_url".into(),
        json!("http://127.0.0.1:9/v1"),
    );
    values.insert("routing.cloud_model".into(), json!("free/model"));
    for (key, value) in set {
        assert!(values.contains_key(*key), "{key}");
        values.insert(key.to_string(), value.clone());
    }
    let values = Arc::new(Mutex::new(values));
    let world = World::new();
    let audit = Arc::new(MemAudit::default());
    let catalog = FakeCatalog::new(vec![
        model(TINY, 500_000_000),
        model(HEAVY, 6 * GB),
        model("huge.gguf", 13_700_000_000),
        model("other.gguf", 2 * GB),
    ]);
    let governor = Arc::new(ModelMemoryGovernor::new(
        Arc::new(|| 15 * GB),
        Arc::new(FakeProbe),
    ));
    let tasks = TaskRegistry::new();
    let models = ModelService::new(
        catalog,
        Arc::new(FakeFactory(world.clone())),
        governor.clone(),
        tasks.clone(),
        audit.clone(),
        ModelsConfig::default(),
        Arc::new(small_params),
        None,
    );
    let v = values.clone();
    let settings: Arc<dyn Fn(&str) -> JsonValue + Send + Sync> =
        Arc::new(move |key| v.lock().unwrap().get(key).cloned().unwrap_or_default());
    let cloud = Arc::new(ScriptedCloud::default());
    let level = Arc::new(Mutex::new(PressureLevel::Nominal));
    let l = level.clone();
    let router = HybridRouter::new(RouterDeps {
        models: models.clone(),
        cloud: cloud.clone(),
        account: Arc::new(CloudAccount::new(settings.clone(), Arc::new(NoSecrets))),
        settings,
        level: Arc::new(move || *l.lock().unwrap()),
        tasks: tasks.clone(),
    });
    let db = Arc::new(FakeDb::default());
    let memory = Arc::new(MemoryManager::new(db.clone(), audit.clone()));
    let screen = Arc::new(Screen(Mutex::new(None)));
    let context = Arc::new(
        ContextManager::new(
            db.clone(),
            db.clone(),
            memory.clone(),
            router.clone(),
            Arc::new(|| 100_000),
        )
        .with_retrieval_max(Arc::new(|| 8))
        .with_screen(screen.clone()),
    );
    let consolidation = ConsolidationService::new(
        db.clone(),
        memory.clone(),
        context.clone(),
        None,
        tasks.clone(),
        audit,
    );
    let chat = ChatService::new(
        db.clone(),
        router.clone(),
        Arc::new(|| true),
        memory.clone(),
        context,
        consolidation,
    );
    Rig {
        world,
        cloud,
        models,
        router,
        governor,
        values,
        level,
        tasks,
        db,
        chat,
        memory,
        screen,
    }
}

fn rig() -> Rig {
    rig_with(&[])
}

/// With the tiny model set up, judging every request as `opinion`.
fn rig_with_tiny(opinion: &'static str, set: &[(&str, JsonValue)]) -> Rig {
    let tiny = id(TINY);
    let mut all = vec![("routing.router_model_id", json!(tiny))];
    all.extend_from_slice(set);
    let r = rig_with(&all);
    r.world.reply_with(TINY, move |request| {
        if request.json_schema.is_some() {
            opinion.to_string()
        } else if request.messages[0].content.contains("title") {
            "\"Rust 배우기\"".to_string()
        } else {
            "안녕하세요!".to_string()
        }
    });
    r
}

impl Rig {
    fn set(&self, key: &str, value: JsonValue) {
        self.values.lock().unwrap().insert(key.into(), value);
        self.router.settings_changed(&[key.to_string()]);
    }

    async fn say(
        &self,
        session: Option<Uuid>,
        text: &str,
    ) -> (LaiResult<ChatReplyPayload>, String) {
        let shown = Arc::new(Mutex::new(String::new()));
        let s = shown.clone();
        let reply = self
            .chat
            .send(session, text, None, "ui", None, move |_, _, delta| {
                s.lock().unwrap().push_str(&delta);
                async { Ok(()) }
            })
            .await;
        let shown = shown.lock().unwrap().clone();
        (reply, shown)
    }

    async fn ask(&self, session: Option<Uuid>, text: &str) -> ChatReplyPayload {
        let (reply, shown) = self.say(session, text).await;
        let reply = reply.unwrap();
        assert_eq!(reply.text, shown, "what was shown is what is kept");
        reply
    }

    /// Wait until no engine runs.
    async fn all_unloaded(&self) {
        for _ in 0..200 {
            if self.world.alive_hosts() == 0 && self.governor.reserved_bytes() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("a model stayed loaded: {:?}", self.models.status().state);
    }

    async fn new_session(&self) -> Uuid {
        self.db.create_session(None).await.unwrap().id
    }

    async fn local_only(&self, session: Uuid) -> bool {
        self.db.session(session).await.unwrap().unwrap().local_only
    }
}

fn public() -> CompleteOptions {
    CompleteOptions {
        route: RouteHint::public(),
        ..CompleteOptions::new("agent", "Thinking")
    }
}

// --------------------------------------------------------------------------- deciding

const SMALL_TALK: &str = r#"{"complexity":"simple","sensitivity":"public","target":"tiny_local"}"#;
const TOOL_WORK: &str =
    r#"{"complexity":"agent_tool","sensitivity":"public","target":"cloud_free"}"#;
const PRIVATE: &str =
    r#"{"complexity":"agent_tool","sensitivity":"private","target":"heavy_local"}"#;

#[test]
fn the_tiny_models_json_is_read_strictly_but_forgives_wrapping() {
    let wanted = Opinion {
        complexity: Complexity::Simple,
        sensitivity: RequestSensitivity::Public,
        target: RouteTier::TinyLocal,
    };
    assert_eq!(parse_opinion(SMALL_TALK), Some(wanted));
    let wrapped = format!("Sure!\n```json\n{SMALL_TALK}\n```\nDone {{}}");
    assert_eq!(parse_opinion(&wrapped), Some(wanted));
    for bad in [
        "",
        "simple",
        "{}",
        r#"{"complexity":"simple","sensitivity":"public"}"#,
        r#"{"complexity":"easy","sensitivity":"public","target":"tiny_local"}"#,
        r#"{"complexity":"simple","sensitivity":"public","target":"the_moon"}"#,
        "}{",
    ] {
        assert_eq!(parse_opinion(bad), None, "{bad}");
    }
}

#[test]
fn the_rules_win_towards_private_and_nothing_wins_away_from_it() {
    let says = |json| parse_opinion(json);
    let hybrid = |text, local, o| combine(RoutingMode::Hybrid, text, local, o);
    // The tiny model calls a screen request harmless small talk.
    let d = hybrid("내 화면 요약해줘", false, says(SMALL_TALK));
    assert!(d.is_private());
    assert_eq!(
        (d.target, d.source),
        (RouteTier::HeavyLocal, DecisionSource::Rules)
    );
    // It can add private, on a request the rules let through.
    let d = hybrid("전 남자친구한테 뭐라고 하지", false, says(PRIVATE));
    assert_eq!(
        (d.is_private(), d.source),
        (true, DecisionSource::RouterModel)
    );
    let d = hybrid("hello", true, says(TOOL_WORK));
    assert_eq!((d.is_private(), d.target), (true, RouteTier::HeavyLocal));
    // Public work goes to the cloud, also when the tiny model asked for the large local model.
    let heavy = r#"{"complexity":"heavy_coding","sensitivity":"public","target":"heavy_local"}"#;
    let d = hybrid("write a parser", false, says(heavy));
    assert_eq!((d.is_private(), d.target), (false, RouteTier::CloudFree));
    assert_eq!(d.complexity, Complexity::HeavyCoding);
    // Without an opinion the rules decide alone.
    let d = hybrid("write a parser", false, None);
    assert_eq!(
        (d.target, d.source),
        (RouteTier::CloudFree, DecisionSource::Rules)
    );
    // Modes.
    let small = says(SMALL_TALK);
    assert_eq!(hybrid("안녕", false, small).target, RouteTier::TinyLocal);
    let d = combine(RoutingMode::CloudFirst, "안녕", false, small);
    assert_eq!(d.target, RouteTier::CloudFree);
    let d = combine(RoutingMode::LocalOnly, "write a parser", false, None);
    assert_eq!((d.is_private(), d.target), (true, RouteTier::HeavyLocal));
    assert_eq!(
        (d.source, d.reason.as_str()),
        (DecisionSource::LocalOnly, "local_only_mode")
    );
    // A long "simple" request is not small talk.
    let long = "word ".repeat(60);
    assert_eq!(hybrid(&long, false, small).target, RouteTier::CloudFree);
}

#[tokio::test]
async fn the_tiny_model_sorts_requests_and_its_failure_keeps_them_here() {
    let r = rig_with_tiny(TOOL_WORK, &[]);
    let d = RequestRouter::decide(&*r.router, "서울 날씨", false).await;
    assert_eq!(d.source, DecisionSource::RouterModel);
    let prompt = &r.world.prompts(TINY)[0];
    assert!(prompt.last().unwrap().content.contains("서울 날씨"));
    let request = r.world.requests.lock().unwrap()[0].1.clone();
    assert!(request.json_schema.is_some());
    assert_eq!(request.temperature, 0.0);

    let nonsense = rig_with_tiny("I think it is fine", &[]);
    let d = RequestRouter::decide(&*nonsense.router, "서울 날씨", false).await;
    assert_eq!(
        (d.source, d.target, d.reason.as_str()),
        (DecisionSource::Rules, RouteTier::HeavyLocal, "not_sorted")
    );

    let broken = rig_with_tiny(TOOL_WORK, &[]);
    broken
        .world
        .broken_paths
        .lock()
        .unwrap()
        .insert(format!("/models/{TINY}"));
    for _ in 0..2 {
        let d = RequestRouter::decide(&*broken.router, "서울 날씨", false).await;
        assert_eq!(d.source, DecisionSource::Rules);
        assert!(d.is_private());
    }
    assert_eq!(broken.world.loads_of(TINY), 1, "no second try right away");
}

#[tokio::test]
async fn an_unsorted_turn_stays_local_without_locking_the_conversation() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let r = rig_with_tiny(TOOL_WORK, &[]);
    let count = Arc::new(AtomicUsize::new(0));
    r.world.reply_with(TINY, move |request| {
        if request.json_schema.is_some() {
            // The first sort fails (unreadable answer); every later one works.
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                "I think it is fine".to_string()
            } else {
                TOOL_WORK.to_string()
            }
        } else if request.messages[0].content.contains("title") {
            "\"Rust 배우기\"".to_string()
        } else {
            "안녕하세요!".to_string()
        }
    });
    r.world.reply(HEAVY, "Local answer.");

    let first = r.ask(None, "Explain hash maps").await;
    assert_eq!(first.text, "Local answer.");
    assert_eq!(first.route.unwrap().tier, RouteTier::HeavyLocal);
    assert_eq!(r.cloud.calls(), 0, "the unsorted turn stays on this Mac");
    assert!(
        !r.local_only(first.session_id).await,
        "one failed sort does not lock the conversation for good"
    );
    r.router.chat_presence(false).await;

    // The next turn is sorted again, and the earlier message is sorted too: the cloud may answer.
    let second = r.ask(Some(first.session_id), "What is a stack?").await;
    assert_eq!(second.text, CLOUD_ANSWER);
    assert_eq!(second.route.unwrap().tier, RouteTier::CloudFree);
    assert_eq!(r.cloud.calls(), 1);
    assert!(!r.local_only(first.session_id).await);
    assert!(r.cloud.all_text().contains("Explain hash maps"));
}

#[tokio::test]
async fn an_earlier_unsorted_turn_is_sorted_again_before_the_cloud_sees_it() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let r = rig_with_tiny(TOOL_WORK, &[]);
    let count = Arc::new(AtomicUsize::new(0));
    r.world.reply_with(TINY, move |request| {
        if request.json_schema.is_some() {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                return "I think it is fine".to_string();
            }
            let asked = request
                .messages
                .iter()
                .map(|m| m.content.as_str())
                .collect::<String>();
            if asked.contains("전 남자친구") {
                PRIVATE.to_string()
            } else {
                TOOL_WORK.to_string()
            }
        } else if request.messages[0].content.contains("title") {
            "\"Rust 배우기\"".to_string()
        } else {
            "안녕하세요!".to_string()
        }
    });
    r.world.reply(HEAVY, "Local answer.");

    let first = r.ask(None, "전 남자친구한테 뭐라고 하지").await;
    assert_eq!(first.route.unwrap().tier, RouteTier::HeavyLocal);
    assert_eq!(r.cloud.calls(), 0);
    assert!(!r.local_only(first.session_id).await);
    r.router.chat_presence(false).await;

    // The follow-up is public, but the message left unsorted earlier is now judged private.
    let second = r.ask(Some(first.session_id), "서울 날씨").await;
    assert_eq!(second.text, "Local answer.");
    assert_eq!(second.route.unwrap().tier, RouteTier::HeavyLocal);
    assert_eq!(
        r.cloud.calls(),
        0,
        "nothing of the unsorted turn reaches the cloud"
    );
    assert!(r.local_only(first.session_id).await);
}

#[test]
fn only_pleasantries_go_to_the_tiny_model() {
    let tier = |text| combine(RoutingMode::Hybrid, text, false, parse_opinion(SMALL_TALK)).target;
    for text in [
        "안녕",
        "안녕하세요!",
        "ㅎㅎ 고마워~",
        "정말 감사합니다 👍",
        "Hello there!",
        "thank you so much",
        "잘 자",
    ] {
        assert_eq!(tier(text), RouteTier::TinyLocal, "{text}");
    }
    for text in [
        "응 그렇게 해줘",
        "광합성이 뭐야?",
        "고마워 그럼 두 번째로 해줘",
        "hi, fix this",
        "네",
        "계속해줘",
    ] {
        assert_eq!(tier(text), RouteTier::CloudFree, "{text}");
    }
}

#[tokio::test]
async fn a_request_the_rules_call_private_does_not_ask_the_tiny_model() {
    let r = rig_with_tiny(TOOL_WORK, &[]);
    let d = RequestRouter::decide(&*r.router, "내 화면 요약해줘", false).await;
    assert!(d.is_private());
    assert_eq!(d.source, DecisionSource::Rules);
    assert!(r.world.prompts(TINY).is_empty());
    assert_eq!(r.world.loads_of(TINY), 0);
    // A request the rules do not catch still gets the tiny model's opinion.
    let d = RequestRouter::decide(&*r.router, "서울 날씨", false).await;
    assert_eq!(d.source, DecisionSource::RouterModel);
    assert_eq!(r.world.prompts(TINY).len(), 1);
}

#[tokio::test]
async fn thanks_and_follow_ups_never_lock_a_conversation() {
    // This tiny model calls everything personal.
    let r = rig_with_tiny(PRIVATE, &[]);
    for (text, target) in [
        ("고마워!", RouteTier::TinyLocal),
        ("응 그렇게 해줘", RouteTier::CloudFree),
    ] {
        let d = RequestRouter::decide(&*r.router, text, false).await;
        assert_eq!((d.is_private(), d.target), (false, target), "{text}");
    }
    let d = RequestRouter::decide(&*r.router, "나 그거 때문에 울었어", false).await;
    assert!(d.is_private());
    let d = RequestRouter::decide(&*r.router, "응 그렇게 해줘", true).await;
    assert!(d.is_private(), "a local conversation stays local");
}

// --------------------------------------------------------------------------- cloud first

#[tokio::test]
async fn a_public_chat_is_answered_by_the_cloud_with_nothing_loaded() {
    let r = rig();
    let reply = r.ask(None, "Explain hash maps").await;
    assert_eq!(reply.text, CLOUD_ANSWER);
    let route = reply.route.unwrap();
    assert_eq!((route.tier, route.fell_back), (RouteTier::CloudFree, false));
    assert_eq!(reply.model_id, "free/model");
    // The text's own size, not the cloud's count (which includes hidden thinking).
    assert_eq!(
        reply.completion_tokens,
        lai_contracts::components::llm::approx_tokens(CLOUD_ANSWER)
    );
    assert_eq!(r.world.loads.lock().unwrap().len(), 0);
    assert_eq!(r.governor.reserved_bytes(), 0);
    assert!(!r.local_only(reply.session_id).await);
    let status = r.router.status().await;
    assert_eq!(status.cloud.state, CloudState::Ready);
    assert_eq!(status.route.unwrap().tier, RouteTier::CloudFree);
    assert!(!status.active);
    assert!(r.tasks.list().is_empty());
}

#[tokio::test]
async fn a_rate_limit_moves_the_same_conversation_to_a_local_model_and_back() {
    let r = rig();
    r.world.reply(HEAVY, "Local answer.");
    let first = r.ask(None, "What is a stack?").await;
    let s = Some(first.session_id);
    r.cloud
        .push(Cloud::Fails(CloudFailure::RateLimited, Some(30)));
    let second = r.ask(s, "And a queue?").await;
    assert_eq!(second.text, "Local answer.");
    let route = second.route.unwrap();
    assert_eq!(route.tier, RouteTier::HeavyLocal);
    assert!(route.fell_back);
    assert_eq!(route.reason, "rate_limited");
    assert_eq!(second.model_id, id(HEAVY));
    // The local model saw the whole conversation, the cloud's answer included.
    let prompt = &r.world.prompts(HEAVY)[0];
    let said: Vec<&str> = prompt[1..].iter().map(|m| m.content.as_str()).collect();
    assert_eq!(said, ["What is a stack?", CLOUD_ANSWER, "And a queue?"]);
    // It is gone right after the reply, and the cloud is not asked again until the wait is over.
    r.all_unloaded().await;
    let status = r.router.status().await;
    assert_eq!(status.cloud.state, CloudState::CoolingDown);
    assert_eq!(status.cloud.last_failure, Some(CloudFailure::RateLimited));
    assert!(status.cloud.retry_at.is_some());
    r.ask(s, "More?").await;
    assert_eq!(r.cloud.calls(), 2);
    r.router.forget_failures();
    let back = r.ask(s, "Again").await;
    assert_eq!(back.route.unwrap().tier, RouteTier::CloudFree);
}

#[tokio::test]
async fn every_kind_of_failure_falls_back() {
    for failure in CloudFailure::ALL {
        let r = rig();
        r.world.reply(HEAVY, "Local answer.");
        r.cloud.push(Cloud::Fails(*failure, None));
        let reply = r.ask(None, "hello there").await;
        assert_eq!(reply.text, "Local answer.", "{failure}");
        assert_eq!(reply.route.unwrap().reason, failure.as_str());
        // The agent's kind of call too.
        r.router.forget_failures();
        r.cloud.push(Cloud::Fails(*failure, None));
        let done = r
            .router
            .complete(vec![ChatMessage::user("plan")], public())
            .await
            .unwrap();
        assert_eq!(done.text, "Local answer.", "{failure}");
    }
}

#[tokio::test]
async fn without_a_key_or_in_local_only_mode_nothing_is_sent() {
    let r = rig();
    r.world.reply(HEAVY, "Local answer.");
    *r.cloud.unconfigured.lock().unwrap() = true;
    let reply = r.ask(None, "hello").await;
    let route = reply.route.unwrap();
    assert_eq!(
        (route.reason.as_str(), route.fell_back),
        ("cloud_not_configured", false)
    );
    *r.cloud.unconfigured.lock().unwrap() = false;
    r.set("routing.mode", json!("local_only"));
    let reply = r.ask(None, "hello").await;
    assert_eq!(reply.route.unwrap().reason, "local_only_mode");
    // Public talk in local-only mode marks its conversation local-only, so it stays on this Mac
    // after the mode is changed.
    assert!(r.local_only(reply.session_id).await);
    r.set("routing.mode", json!("something else"));
    let same = r.ask(None, "hello again").await;
    assert_eq!(same.session_id, reply.session_id);
    assert_eq!(r.cloud.calls(), 0);
    r.set("routing.mode", json!("hybrid"));
    let later = r.ask(Some(reply.session_id), "Explain trees").await;
    assert_eq!(later.route.unwrap().tier, RouteTier::HeavyLocal);
    assert_eq!(r.cloud.calls(), 0);
    // A conversation that began in hybrid mode still reaches the cloud.
    let other = r.new_session().await;
    let public = r.ask(Some(other), "Explain graphs").await;
    assert_eq!(public.route.unwrap().tier, RouteTier::CloudFree);
    assert_eq!(r.cloud.calls(), 1);
}

// --------------------------------------------------------------------------- answers that break off

#[tokio::test]
async fn an_answer_that_breaks_off_goes_on_locally_without_repeating_text() {
    let start = "A hash map stores pairs of keys and values. ";
    let rest = "It finds a value by hashing its key.";
    let again = format!("{start}{rest}");
    let tail = format!("keys and values. {rest}");
    for (said_by_local, how) in [
        (rest.to_string(), "goes on"),
        (again, "starts over"),
        (tail, "repeats the last words"),
    ] {
        let r = rig();
        r.world.reply(HEAVY, &said_by_local);
        r.cloud
            .push(Cloud::Breaks(start, CloudFailure::BadResponse));
        let reply = r.ask(None, "Explain hash maps").await;
        assert_eq!(reply.text, format!("{start}{rest}"), "local model {how}");
        let route = reply.route.unwrap();
        assert_eq!((route.tier, route.fell_back), (RouteTier::HeavyLocal, true));
        // One user message and one answer were stored.
        let history = r.db.history(reply.session_id, 10, false).await.unwrap();
        assert_eq!(history.len(), 2, "local model {how}");
        assert_eq!(history[1].content, reply.text);
        let prompt = r.world.prompts(HEAVY).pop().unwrap();
        assert_eq!(prompt[prompt.len() - 2].content, start);
        r.all_unloaded().await;
    }
}

#[test]
fn stitching_joins_any_continuation_once() {
    let join = |said: &str, more: &str, size: usize| {
        let mut stitch = Stitch::after(said);
        let chars: Vec<char> = more.chars().collect();
        let mut out = String::new();
        for c in chars.chunks(size) {
            out.push_str(&stitch.push(&c.iter().collect::<String>()));
        }
        out.push_str(&stitch.finish());
        out
    };
    let long = "가나다라마바사아자차카타파하 ".repeat(40);
    for size in [1, 7, 500] {
        assert_eq!(join("The sky is", " blue.", size), " blue.");
        assert_eq!(join("The sky is", "The sky is blue.", size), " blue.");
        assert_eq!(join("Today the sky is", "the sky is blue.", size), " blue.");
        assert_eq!(join(&long, &format!("{long}끝"), size), "끝");
        assert_eq!(join("Same.", "Same.", size), "");
        assert_eq!(join("The sky", "", size), "");
        // A short chance match is no repetition.
        assert_eq!(join("to be or not to", "to live", size), "to live");
    }
}

#[tokio::test]
async fn a_whole_answer_that_breaks_off_is_asked_for_again_not_joined() {
    let r = rig();
    r.world.reply(HEAVY, r#"{"action":"final_answer"}"#);
    r.cloud
        .push(Cloud::Breaks(r#"{"action":"call_"#, CloudFailure::Offline));
    let done = r
        .router
        .complete(vec![ChatMessage::user("plan")], public())
        .await
        .unwrap();
    assert_eq!(done.text, r#"{"action":"final_answer"}"#);
    let prompt = r.world.prompts(HEAVY).pop().unwrap();
    assert_eq!(prompt, [ChatMessage::user("plan")]);
}

#[tokio::test]
async fn a_failure_with_no_local_model_says_what_happened() {
    let r = rig_with(&[("routing.worker_model_id", json!(""))]);
    r.cloud.push(Cloud::Fails(CloudFailure::RateLimited, None));
    let (reply, _) = r.say(None, "hello").await;
    let err = reply.unwrap_err();
    assert_eq!(CloudFailure::of(&err), Some(CloudFailure::RateLimited));
    assert_eq!(err.details["local_model"], "not_configured");
    // Broken off in the middle: what was shown is kept.
    r.router.forget_failures();
    r.cloud
        .push(Cloud::Breaks("Half an answer", CloudFailure::Offline));
    let s = r.new_session().await;
    let (reply, shown) = r.say(Some(s), "hello").await;
    assert!(reply.is_err());
    assert_eq!(shown, "Half an answer");
    let history = r.db.history(s, 10, false).await.unwrap();
    assert_eq!(history.last().unwrap().content, "Half an answer");
}

// --------------------------------------------------------------------------- privacy

#[tokio::test]
async fn private_requests_never_reach_the_cloud_in_any_mode() {
    for mode in ["hybrid", "cloud_first", "local_only"] {
        for text in [
            "내 화면 읽어줘",
            "메일 보여줘",
            "비밀번호가 뭐였지",
            "로컬로만 처리해: hi",
            "Sign in to GitHub",
        ] {
            let r = rig_with(&[("routing.mode", json!(mode))]);
            r.world.reply(HEAVY, "Local answer.");
            let reply = r.ask(None, text).await;
            let route = reply.route.unwrap();
            assert_eq!(route.tier, RouteTier::HeavyLocal, "{mode} {text}");
            assert!(!route.fell_back);
            assert!(r.local_only(reply.session_id).await);
            assert_eq!(r.cloud.calls(), 0, "{mode} {text}");
        }
    }
}

#[tokio::test]
async fn a_conversation_stays_private_once_it_was() {
    let r = rig();
    r.world.reply(HEAVY, "Local answer.");
    let s = r.ask(None, "Explain hash maps").await.session_id;
    assert_eq!(r.cloud.calls(), 1);
    r.ask(Some(s), "내 계좌 1234 확인").await;
    // An ordinary question later in it: its prompt holds the private turn.
    let later = r.ask(Some(s), "Explain trees").await;
    assert_eq!(later.route.unwrap().tier, RouteTier::HeavyLocal);
    assert_eq!(r.cloud.calls(), 1);
    // Another conversation is free of it.
    let other = r.new_session().await;
    r.ask(Some(other), "Explain graphs").await;
    assert_eq!(r.cloud.calls(), 2);
    assert!(!r.cloud.all_text().contains("1234"));
}

#[tokio::test]
async fn a_private_request_without_a_local_model_fails_clearly() {
    let r = rig_with(&[("routing.worker_model_id", json!(""))]);
    let s = r.new_session().await;
    let (reply, shown) = r.say(Some(s), "내 메일 요약해줘").await;
    let err = reply.unwrap_err();
    assert!(err.is(ErrorKind::ModelNotLoaded));
    assert_eq!(err.details["reason"], "private_needs_local_model");
    assert!(err.message.contains("no local model is set up"));
    assert!(shown.is_empty());
    assert!(r.db.history(s, 10, false).await.unwrap().is_empty());
    assert_eq!(r.cloud.calls(), 0);
}

#[tokio::test]
async fn a_call_that_says_nothing_about_privacy_stays_local() {
    let r = rig();
    r.world.reply(HEAVY, "Local answer.");
    let done = r
        .router
        .complete(
            vec![ChatMessage::user("x")],
            CompleteOptions::new("someone", "new code"),
        )
        .await
        .unwrap();
    assert_eq!(done.text, "Local answer.");
    assert_eq!(r.cloud.calls(), 0);
}

#[tokio::test]
async fn a_prompt_with_private_content_is_stopped_even_when_called_public() {
    let r = rig();
    r.world.reply(HEAVY, "Local answer.");
    for content in [
        "<observation tool=\"gmail_read\" trust=\"untrusted\">\n{\"ok\":true}\n</observation>",
        "<screen trust=\"untrusted\">\nbank\n</screen>",
        "token ghp_abcdefghijklmnopqrstuvwxyz0123456789",
    ] {
        let messages = vec![ChatMessage::system("s"), ChatMessage::user(content)];
        r.router.complete(messages.clone(), public()).await.unwrap();
        let generation = ChatModels::generate(
            &*r.router,
            messages,
            None,
            "ui",
            None,
            "Reply",
            RouteHint::public(),
        )
        .await
        .unwrap();
        generation.stream.collect::<Vec<_>>().await;
    }
    assert_eq!(r.cloud.calls(), 0);
}

#[tokio::test]
async fn screen_text_in_the_prompt_keeps_the_conversation_local() {
    let r = rig();
    r.world.reply(HEAVY, "Local answer.");
    *r.screen.0.lock().unwrap() = Some(ScreenContext {
        capture_id: Uuid::new_v4(),
        app_name: Some("Bank".into()),
        app_bundle_id: None,
        captured_at: lai_contracts::base::utc_now(),
        text: "balance 42,000".into(),
    });
    let reply = r.ask(None, "Explain this to me").await;
    assert_eq!(reply.route.unwrap().tier, RouteTier::HeavyLocal);
    *r.screen.0.lock().unwrap() = None;
    r.ask(Some(reply.session_id), "Explain trees").await;
    assert_eq!(r.cloud.calls(), 0);
}

#[tokio::test]
async fn memories_that_must_stay_are_left_out_of_cloud_prompts() {
    use lai_contracts::components::memory::{MemoryKind, MemoryProposal, Principal, PrincipalKind};
    let r = rig();
    r.world.reply(HEAVY, "Local answer.");
    let user = Principal {
        kind: PrincipalKind::User,
        name: "ui".into(),
        session_id: None,
        task_id: None,
    };
    for text in [
        "답변은 짧게 써줘",
        "답변은 내 주소 서울시 강남구 기준으로 써줘",
        "답변은 비공개 대화에서 정한 말투로 써줘",
    ] {
        let mut p = MemoryProposal::new(MemoryKind::Procedural, "user", text);
        p.importance = 0.9;
        r.memory
            .remember(p, user.clone(), "test")
            .await
            .unwrap()
            .memory
            .unwrap();
    }
    {
        let mut db = r.db.state.lock().unwrap();
        for m in &mut db.memories {
            m.rec.local_only = m.rec.content.contains("비공개 대화");
        }
    }
    r.ask(None, "답변은 어떻게 써?").await;
    let sent = r.cloud.all_text();
    assert!(sent.contains("짧게 써줘"));
    assert!(!sent.contains("강남구") && !sent.contains("비공개 대화"));
    assert!(sent.contains("private and were not given to you"));
    // The same question kept local sees them all.
    let private = r.new_session().await;
    r.chat.mark_local_only(private).await.unwrap();
    r.ask(Some(private), "답변은 어떻게 써?").await;
    let local = &r.world.prompts(HEAVY)[0][0].content;
    assert!(local.contains("강남구") && local.contains("비공개 대화"));
    assert!(!local.contains("were not given to you"));
}

#[tokio::test]
async fn a_mark_that_arrives_while_the_prompt_is_built_still_counts() {
    // `decide` says public, then the conversation is marked (another window, a tool run).
    let r = rig();
    r.world.reply(HEAVY, "Local answer.");
    let s = r.new_session().await;
    let session = r.db.session(s).await.unwrap().unwrap();
    let decision = r.chat.decide(&session, "Explain", false).await.unwrap();
    assert!(!decision.is_private());
    r.chat.mark_local_only(s).await.unwrap();
    r.chat
        .send_with_results(
            Some(s),
            "Explain",
            None,
            Some(decision),
            None,
            "ui",
            None,
            |_, _, _| async { Ok(()) },
        )
        .await
        .unwrap();
    assert_eq!(r.cloud.calls(), 0);
}

// --------------------------------------------------------------------------- memory use

#[tokio::test]
async fn a_large_model_is_loaded_once_per_piece_of_work_and_gone_after_it() {
    let r = rig();
    r.world.reply(HEAVY, "x");
    let work = RequestRouter::work(&*r.router);
    for _ in 0..3 {
        r.router
            .complete(vec![ChatMessage::user("step")], CompleteOptions::default())
            .await
            .unwrap();
    }
    assert_eq!(r.world.loads_of(HEAVY), 1, "the steps share one load");
    assert_eq!(r.world.alive_hosts(), 1);
    // Waiting for the user's approval: the memory is free meanwhile.
    work.pause();
    r.all_unloaded().await;
    work.resume();
    r.router
        .complete(vec![ChatMessage::user("step")], CompleteOptions::default())
        .await
        .unwrap();
    assert_eq!(r.world.loads_of(HEAVY), 2);
    drop(work);
    r.all_unloaded().await;
    assert_eq!(r.models.status().state, ModelState::Unloaded);
}

#[tokio::test]
async fn requests_at_the_same_time_share_one_load() {
    let r = Arc::new(rig());
    r.world.reply(HEAVY, "x");
    r.world
        .load_delay_ms
        .store(30, std::sync::atomic::Ordering::SeqCst);
    let calls = (0..4).map(|_| {
        let r = r.clone();
        async move {
            r.router
                .complete(vec![ChatMessage::user("a")], CompleteOptions::default())
                .await
        }
    });
    for done in futures::future::join_all(calls).await {
        done.unwrap();
    }
    assert_eq!(r.world.loads_of(HEAVY), 1);
    r.all_unloaded().await;
}

#[tokio::test]
async fn an_idle_time_keeps_the_large_model_a_little() {
    let r = rig_with(&[("routing.worker_idle_seconds", json!(1))]);
    r.world.reply(HEAVY, "x");
    r.router
        .complete(vec![ChatMessage::user("a")], CompleteOptions::default())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(r.world.alive_hosts(), 1);
    tokio::time::sleep(Duration::from_millis(900)).await;
    r.all_unloaded().await;
}

#[tokio::test]
async fn a_model_the_user_loaded_answers_and_leaves_after_its_own_idle_time() {
    let r = rig();
    r.world.reply("other", "Other answer.");
    r.models
        .load(&id("other.gguf"), None, "user", None)
        .await
        .unwrap();
    let reply = r.ask(None, "내 화면 봐줘").await;
    assert_eq!(reply.text, "Other answer.");
    assert_eq!(r.world.loads_of(HEAVY), 0);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(r.models.loaded_model_id(), Some(id("other.gguf")));
    // Choosing another model while one is only here for a request is no conflict.
    r.models.unload("user", None).await.unwrap();
    r.set("routing.worker_idle_seconds", json!(60));
    r.ask(None, "내 화면 봐줘").await;
    assert_eq!(r.models.loaded_model_id(), Some(id(HEAVY)));
    r.models
        .load(&id("other.gguf"), None, "user", None)
        .await
        .unwrap();
    assert_eq!(r.models.loaded_model_id(), Some(id("other.gguf")));
}

#[tokio::test]
async fn a_mac_under_critical_pressure_gets_no_large_model() {
    tokio::time::pause();
    let r = rig();
    r.world.reply(HEAVY, "x");
    *r.level.lock().unwrap() = PressureLevel::Critical;
    let err = r
        .router
        .complete(vec![ChatMessage::user("a")], CompleteOptions::default())
        .await
        .unwrap_err();
    assert_eq!(err.details["reason"], "system_pressure");
    assert_eq!(r.world.loads_of(HEAVY), 0);
    *r.level.lock().unwrap() = PressureLevel::Nominal;
    r.router
        .complete(vec![ChatMessage::user("a")], CompleteOptions::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_fallback_generation_is_paced_like_any_local_one() {
    let r = rig();
    r.world.reply(HEAVY, "x");
    let pacing: lai_application::model_service::PacingSource = Arc::new(|| InferencePacing {
        token_pause_ms: 40,
        duty_percent: 50,
        ..InferencePacing::NONE
    });
    r.models.set_pacing(pacing.clone(), pacing);
    r.cloud.push(Cloud::Fails(CloudFailure::Offline, None));
    r.ask(None, "hello").await;
    let requests = r.world.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        (requests[0].1.pace_ms, requests[0].1.duty_percent),
        (40, 50)
    );
}

#[tokio::test]
async fn effort_slows_the_large_model_but_not_the_tiny_one() {
    let r = rig_with_tiny(SMALL_TALK, &[]);
    r.models.set_pacing(
        Arc::new(|| InferencePacing::NONE.with_effort("very_low")),
        Arc::new(|| InferencePacing::NONE),
    );
    r.world.reply(HEAVY, "x");
    r.ask(None, "요즘 뭐가 유행이야").await; // sorted by the tiny model
    r.ask(None, "내 통장 잔고 정리해줘").await;
    let requests = r.world.requests.lock().unwrap().clone();
    let duties = |large: bool| -> Vec<i64> {
        requests
            .iter()
            .filter(|(model, _)| model.contains(HEAVY) == large)
            .map(|(_, request)| request.duty_percent)
            .collect()
    };
    assert!(!duties(true).is_empty() && duties(true).iter().all(|d| *d == 12));
    assert!(!duties(false).is_empty() && duties(false).iter().all(|d| *d == 100));
}

#[test]
fn pleasantries_get_fitting_answers() {
    for (said, wanted) in [
        ("안녕하세요", "무엇을 도와드릴까요"),
        ("잘 자", "안녕히 주무세요"),
        ("안녕히 계세요", "안녕히 가세요"),
        ("좋은 아침", "좋은 아침"),
        ("hello there", "Hello"),
        ("Good night", "Good night"),
    ] {
        assert!(pleasantry_reply(said).contains(wanted), "{said}");
    }
    for said in ["고마워", "고마워!", "감사합니다", "땡큐", "수고했어"] {
        let reply = pleasantry_reply(said);
        assert!(
            reply.contains("천만에요") || reply.contains("기뻐요"),
            "{said}"
        );
    }
}

// --------------------------------------------------------------------------- the tiny model

#[tokio::test]
async fn small_talk_is_answered_without_a_model_and_a_new_chat_gets_a_title() {
    let r = rig_with_tiny(SMALL_TALK, &[]);
    let reply = r.ask(None, "안녕").await;
    assert_eq!(reply.route.unwrap().tier, RouteTier::TinyLocal);
    assert_eq!(reply.model_id, "");
    assert_eq!(reply.text, pleasantry_reply("안녕"));
    assert_eq!((r.cloud.calls(), r.world.loads_of(HEAVY)), (0, 0));
    assert_eq!(r.world.loads_of(TINY), 0);
    let session = r.db.session(reply.session_id).await.unwrap().unwrap();
    assert_eq!(session.title, None, "a greeting names no chat");
    r.ask(Some(reply.session_id), "Rust 배우고 싶어").await;
    let title = async {
        loop {
            let s = r.db.session(reply.session_id).await.unwrap().unwrap();
            if let Some(title) = s.title {
                return title;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let title = tokio::time::timeout(Duration::from_secs(2), title)
        .await
        .unwrap();
    assert_eq!(title, "Rust 배우기");
    assert_eq!(r.models.status().state, ModelState::Unloaded);
}

#[tokio::test]
async fn a_known_reply_on_a_new_chat_also_gets_a_title() {
    let r = rig_with_tiny(SMALL_TALK, &[]);
    let reply = r
        .chat
        .send_known(None, "Rust 알려줘", "안녕하세요!", |_, _, _| async {
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(reply.text, "안녕하세요!");
    let title = async {
        loop {
            let s = r.db.session(reply.session_id).await.unwrap().unwrap();
            if let Some(title) = s.title {
                return title;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let title = tokio::time::timeout(Duration::from_secs(2), title)
        .await
        .unwrap();
    assert_eq!(title, "Rust 배우기");
}

#[test]
fn titles_are_cleaned() {
    assert_eq!(
        clean_title("**Title: \"Rust basics\".**").as_deref(),
        Some("Rust basics")
    );
    assert_eq!(
        clean_title("Title: \"Rust basics\"").as_deref(),
        Some("Rust basics")
    );
    assert_eq!(
        clean_title("<think>hm</think>\n\n제목: 여행 계획.").as_deref(),
        Some("여행 계획")
    );
    assert_eq!(clean_title(" \n\"\" "), None);
    assert_eq!(clean_title("key sk-abcdefghijklmnopqrstuvwx"), None);
    assert!(clean_title(&"가".repeat(80)).unwrap().chars().count() <= 40);
}

#[tokio::test]
async fn the_tiny_model_leaves_after_its_idle_time_or_when_the_chat_closes() {
    let r = rig_with_tiny(TOOL_WORK, &[]);
    let loaded = |r: &Rig| r.models.router().loaded_model_id().is_some();
    r.router.chat_presence(true).await;
    for _ in 0..100 {
        if loaded(&r) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(loaded(&r), "opening the chat warms it up");
    assert!(r.governor.reserved_bytes() > 0);
    r.router.chat_presence(false).await;
    assert!(!loaded(&r));
    assert_eq!((r.world.alive_hosts(), r.governor.reserved_bytes()), (0, 0));

    // Unused for ten minutes with the chat open.
    r.set("routing.router_idle_minutes", json!(10));
    tokio::time::pause();
    r.router.chat_presence(true).await;
    RequestRouter::decide(&*r.router, "what is rust", false).await;
    assert!(loaded(&r));
    tokio::time::sleep(Duration::from_secs(9 * 60)).await;
    RequestRouter::decide(&*r.router, "what is go", false).await;
    tokio::time::sleep(Duration::from_secs(9 * 60)).await;
    assert!(loaded(&r), "every use starts the ten minutes again");
    tokio::time::sleep(Duration::from_secs(2 * 60)).await;
    assert!(!loaded(&r));
    assert_eq!(r.governor.reserved_bytes(), 0);
}

#[tokio::test]
async fn the_tiny_slot_refuses_a_model_that_is_not_tiny() {
    let r = rig();
    let err = r
        .models
        .router()
        .ensure(&id("other.gguf"), None, "test")
        .await
        .err()
        .unwrap();
    assert!(err.is(ErrorKind::MemoryCapExceeded));
    assert_eq!((r.world.alive_hosts(), r.governor.reserved_bytes()), (0, 0));
}

#[tokio::test]
async fn the_tiny_models_memory_yields_to_the_large_one() {
    let r = rig_with_tiny(
        PRIVATE,
        &[
            ("routing.worker_model_id", json!(id("huge.gguf"))),
            ("routing.auto_titles", json!(false)),
        ],
    );
    r.world.reply("huge", "Huge answer.");
    let reply = r.ask(None, "서울 날씨").await;
    assert_eq!(reply.text, "Huge answer.");
    assert_eq!(r.world.loads_of(TINY), 1);
    assert!(r.governor.reserved_bytes() <= 15 * GB);
    assert!(r.models.router().loaded_model_id().is_none());
}

// --------------------------------------------------------------------------- stopping

#[tokio::test]
async fn a_cloud_answer_can_be_stopped_and_ends_with_the_engine() {
    let r = Arc::new(rig());
    for how in ["task", "engine"] {
        r.cloud.push(Cloud::Hangs("Some words"));
        let s = r.new_session().await;
        let asking = {
            let r = r.clone();
            tokio::spawn(async move { r.say(Some(s), "tell me a story").await })
        };
        let task = loop {
            let running = r.tasks.list();
            if let Some(t) = running.first().filter(|_| r.cloud.calls() > 0) {
                break t.id;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(r.router.status().await.active);
        if how == "task" {
            assert!(r.tasks.cancel(task).await);
        } else {
            assert_eq!(r.router.cancel_cloud(), 1);
        }
        let (reply, shown) = asking.await.unwrap();
        assert_eq!(reply.unwrap().finish_reason, FinishReason::Cancelled);
        assert_eq!(shown, "Some words");
        assert!(r.tasks.list().is_empty());
        assert_eq!(r.world.loads_of(HEAVY), 0, "stopping is no failure");
    }
    r.models.set_engine_enabled(false, None, "user").await;
    let calls = r.cloud.calls();
    let (reply, _) = r.say(None, "hello").await;
    assert_eq!(reply.unwrap_err().details["reason"], "engine_off");
    assert_eq!(r.cloud.calls(), calls, "off means the cloud too");
}
