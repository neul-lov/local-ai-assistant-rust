//! Phase 8.5 with a real GGUF embedding model (e.g. Qwen3-Embedding-0.6B-Q8_0) in the real
//! llama.cpp engine worker: Korean recall of paraphrased queries, FTS5 alone against hybrid
//! (FTS5 + vector, RRF), the worker's measured memory, and — with the chat model present — the
//! worker's eviction when the 9B chat model loads, all under the 15 GB cap. The model files are only
//! read (linked into a temporary data folder).
//!
//!     LAI_REAL_EMBEDDINGS=1 cargo test -p lai-core --test real_embeddings -- --ignored --nocapture
//!
//! Needs `<home>/Library/Application Support/LocalAIAssistant/models/embeddings/*.gguf`, the real
//! engines (`LAI_ENGINE_PYTHON` → the project's venv) and no `LAI_ENGINES_FAKE`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use lai_contracts::ipc::ClientMessage;
use lai_core::app::CoreApplication;
use lai_infra_ipc::client::expect;
use lai_infra_ipc::{read_token_file, ConnectOptions, IpcClient};
use lai_infrastructure::load_settings_with_env;

const GB: i64 = 1_000_000_000;

/// (memory, paraphrased query sharing as few words as possible with it).
const CASES: &[(&str, &str)] = &[
    (
        "사용자는 주말마다 바닷가에서 서핑을 즐긴다",
        "해변에서 파도 타는 취미",
    ),
    (
        "사용자는 매운 음식을 전혀 못 먹는다",
        "얼큰한 요리 괜찮을까?",
    ),
    ("사용자의 반려견 이름은 콩이다", "키우는 강아지 이름이 뭐지"),
    ("사용자는 아침마다 아메리카노를 마신다", "모닝 커피 취향"),
    ("사용자는 지하철로 출근한다", "회사 갈 때 타는 교통수단"),
    ("사용자는 주말에 한강에서 자전거를 탄다", "휴일 라이딩 장소"),
    ("사용자의 생일은 3월 14일이다", "태어난 날짜"),
    (
        "사용자는 파이썬과 러스트로 프로그램을 개발한다",
        "주로 쓰는 코딩 언어",
    ),
    ("사용자는 고양이 알레르기가 있다", "냥이 털에 민감한 체질"),
    ("사용자는 매일 밤 11시에 잠자리에 든다", "취침 시간"),
    ("사용자의 딸은 초등학교 2학년이다", "아이 학년"),
    ("사용자는 서울 마포구에 산다", "거주 지역"),
    (
        "사용자는 재즈 피아노 연주를 배우고 있다",
        "요즘 익히는 악기",
    ),
    ("사용자는 우유를 마시면 배탈이 난다", "유당 불내증"),
    (
        "사용자는 매주 수요일에 요가 수업을 듣는다",
        "주중 운동 일정",
    ),
    ("사용자는 운전면허가 없다", "차를 몰 수 있나"),
    ("사용자는 겨울보다 여름을 좋아한다", "선호하는 계절"),
    ("사용자의 회사는 판교에 있다", "직장 위치"),
    ("사용자는 매달 독서 모임에 참여한다", "책 읽는 동호회 활동"),
    ("사용자는 비행기 타는 것을 무서워한다", "항공 여행 공포"),
];

fn home_models() -> PathBuf {
    lai_platform::home_dir().join("Library/Application Support/LocalAIAssistant/models")
}

async fn start(tmp: &Path) -> Arc<CoreApplication> {
    let base = tmp.join("b");
    std::fs::create_dir_all(base.join("models/embeddings")).unwrap();
    // The real models, read-only links: each embedding GGUF and (if present) the chat model.
    for entry in std::fs::read_dir(home_models().join("embeddings")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "gguf") {
            std::os::unix::fs::symlink(
                &path,
                base.join("models/embeddings")
                    .join(path.file_name().unwrap()),
            )
            .unwrap();
        }
    }
    let chat = home_models().join("Qwen3.5-9B-Q5_K_M.gguf");
    if chat.exists() {
        std::os::unix::fs::symlink(&chat, base.join("models/Qwen3.5-9B-Q5_K_M.gguf")).unwrap();
    }
    let settings = load_settings_with_env(
        None,
        json!({"base_dir": base.display().to_string(),
               "logging": {"stderr": false, "file": false},
               "governor": {"source": "none"}}),
        &BTreeMap::new(),
    )
    .unwrap();
    let app = Arc::new(CoreApplication::new(settings, None, None).unwrap());
    app.start().await.unwrap();
    app
}

async fn connect(app: &CoreApplication) -> IpcClient {
    let token = read_token_file(&app.settings.token_path()).unwrap();
    let options = ConnectOptions {
        client_name: "chat".into(),
        ..ConnectOptions::default()
    };
    IpcClient::connect(&app.settings.socket_path(), &token, options)
        .await
        .unwrap()
}

async fn rpc(client: &IpcClient, message_type: &str, payload: Value) -> Value {
    let message: ClientMessage =
        serde_json::from_value(json!({"type": message_type, "payload": payload})).unwrap();
    let request = IpcClient::build(message, Some(600_000));
    let expected = lai_contracts::ipc::response_type_for_request(message_type).unwrap();
    let reply = expect(
        client.request(&request, None, None).await.unwrap(),
        expected,
    )
    .unwrap_or_else(|e| panic!("{message_type}: {e}"));
    serde_json::to_value(&reply).unwrap()["payload"].clone()
}

async fn embeddings(client: &IpcClient) -> Value {
    rpc(client, "memory.embeddings_status", json!({})).await["status"].clone()
}

/// (recall@1, recall@3) over CASES.
async fn recall(client: &IpcClient, label: &str) -> (f64, f64) {
    let (mut at1, mut at3) = (0, 0);
    for (memory, query) in CASES {
        let hits = rpc(
            client,
            "memory.search",
            json!({"query": {"text": query, "limit": 3}}),
        )
        .await["hits"]
            .clone();
        let contents: Vec<&str> = hits
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["memory"]["content"].as_str().unwrap())
            .collect();
        if contents.first() == Some(memory) {
            at1 += 1;
        }
        if contents.contains(memory) {
            at3 += 1;
        }
        println!("[{label}] {query} → {:?}", contents.first());
    }
    let n = CASES.len() as f64;
    (at1 as f64 / n, at3 as f64 / n)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a real embedding model; LAI_REAL_EMBEDDINGS=1"]
async fn korean_recall_with_a_real_embedding_model() {
    if std::env::var("LAI_REAL_EMBEDDINGS").as_deref() != Ok("1") {
        return;
    }
    let tmp = tempfile::Builder::new()
        .prefix("lai-")
        .tempdir_in("/tmp")
        .unwrap();
    let app = start(tmp.path()).await;
    let client = connect(&app).await;
    let status = embeddings(&client).await;
    println!("model: {}", status["model"]);
    assert!(
        status["model"].is_object(),
        "no embedding model found: {status}"
    );

    // FTS5 only: the memories written while embeddings are off.
    rpc(
        &client,
        "settings.update",
        json!({"values": {"memory.embeddings_enabled": false}}),
    )
    .await;
    for (memory, _) in CASES {
        rpc(
            &client,
            "memory.remember",
            json!({"proposal": {"kind": "semantic", "subject": "user", "content": memory}}),
        )
        .await;
    }
    let fts = recall(&client, "fts").await;

    // Hybrid: switching on starts the reindex by itself.
    let started = Instant::now();
    rpc(
        &client,
        "settings.update",
        json!({"values": {"memory.embeddings_enabled": true}}),
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        let s = embeddings(&client).await;
        if s["stale"] == 0 && s["job"]["status"] == "completed" {
            break;
        }
        assert!(Instant::now() < deadline, "reindex did not finish: {s}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    println!(
        "reindex of {} memories: {:?}",
        CASES.len(),
        started.elapsed()
    );
    let hybrid = recall(&client, "hybrid").await;
    tokio::time::sleep(Duration::from_secs(1)).await; // one more RSS sample
    let status = embeddings(&client).await;
    println!("worker: {}", status["worker"]);
    println!(
        "recall@1 / recall@3 — FTS5 only: {:.2} / {:.2}; hybrid: {:.2} / {:.2}",
        fts.0, fts.1, hybrid.0, hybrid.1
    );
    assert!(hybrid.1 >= 0.8, "hybrid recall@3 {}", hybrid.1);
    assert!(hybrid.1 > fts.1);

    // With the chat model present: loading it evicts the worker; the cap holds.
    let listing = rpc(&client, "model.list", json!({})).await;
    if let Some(chat) = listing["models"].as_array().unwrap().iter().find(|m| {
        m["path"]
            .as_str()
            .is_some_and(|p| p.ends_with("Qwen3.5-9B-Q5_K_M.gguf"))
    }) {
        let budget = 15 * GB;
        let params = json!({"temperature": 0.2, "top_p": 0.9, "top_k": 40,
                            "context_length": 32768, "max_tokens": 64});
        let estimate = rpc(
            &client,
            "model.estimate",
            json!({"model_id": chat["id"], "params": params}),
        )
        .await["estimate"]["total_bytes"]
            .as_i64()
            .unwrap();
        let lease = status["worker"]["lease_bytes"].as_i64().unwrap();
        println!("chat estimate {estimate}, embedding lease {lease}");
        rpc(
            &client,
            "model.load",
            json!({"model_id": chat["id"], "params": params}),
        )
        .await;
        let after = embeddings(&client).await;
        let snapshot = rpc(&client, "resources.snapshot", json!({})).await["snapshot"].clone();
        println!(
            "after chat load: worker {}, snapshot reserved {} measured {}",
            after["worker"], snapshot["reserved_bytes"], snapshot["measured_model_bytes"]
        );
        assert!(snapshot["reserved_bytes"].as_i64().unwrap() <= budget);
        if estimate + lease > budget {
            assert_eq!(after["worker"]["state"], "evicted");
        }
        // Search still answers while the chat model is loaded (vectors when the worker fits).
        let (at1, at3) = recall(&client, "with-chat").await;
        println!("with the chat model loaded: recall@1 {at1:.2}, recall@3 {at3:.2}");
        rpc(&client, "model.unload", json!({})).await;

        // A chat context large enough that chat + worker no longer fit but chat alone does: the
        // chat load must evict the worker, never exceed the cap, and search falls back to FTS5.
        let mut big = None;
        for ctx in [
            49152, 65536, 81920, 98304, 114688, 131072, 163840, 196608, 262144,
        ] {
            let p = json!({"temperature": 0.2, "top_p": 0.9, "top_k": 40,
                           "context_length": ctx, "max_tokens": 64});
            let e = rpc(
                &client,
                "model.estimate",
                json!({"model_id": chat["id"], "params": p}),
            )
            .await["estimate"]["total_bytes"]
                .as_i64()
                .unwrap();
            println!("chat estimate at context {ctx}: {e}");
            if e + lease > budget && e <= budget {
                big = Some((p, e));
                break;
            }
        }
        // Make sure the worker is resident first.
        recall(&client, "reload").await;
        assert_eq!(embeddings(&client).await["worker"]["state"], "ready");
        if let Some((p, e)) = big {
            println!(
                "loading the chat model at {} ({e} bytes)",
                p["context_length"]
            );
            rpc(
                &client,
                "model.load",
                json!({"model_id": chat["id"], "params": p}),
            )
            .await;
            let after = embeddings(&client).await;
            let snapshot = rpc(&client, "resources.snapshot", json!({})).await["snapshot"].clone();
            println!(
                "after big chat load: worker {}, reserved {} measured {}",
                after["worker"], snapshot["reserved_bytes"], snapshot["measured_model_bytes"]
            );
            assert_eq!(after["worker"]["state"], "evicted");
            assert!(after["worker"]["pid"].is_null());
            assert!(snapshot["reserved_bytes"].as_i64().unwrap() <= budget);
            let (at1, at3) = recall(&client, "evicted").await;
            println!("worker evicted (FTS5 fallback): recall@1 {at1:.2}, recall@3 {at3:.2}");
            let still = embeddings(&client).await;
            assert_eq!(
                still["worker"]["state"], "evicted",
                "the worker must not squeeze back in"
            );
            rpc(&client, "model.unload", json!({})).await;
            let (at1, at3) = recall(&client, "after-unload").await;
            println!("after the chat model unloads: recall@1 {at1:.2}, recall@3 {at3:.2}");
            assert_eq!(embeddings(&client).await["worker"]["state"], "ready");
        }
    }
    client.close().await;
    app.stop().await.unwrap();
}
