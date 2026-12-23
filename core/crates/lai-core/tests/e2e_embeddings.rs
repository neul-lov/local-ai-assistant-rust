//! Phase 8.5 through the real core: the embedding worker (a real engine *process* in embedding
//! mode, the fake engine computing the vectors) found under `models/embeddings/`, memory writes
//! embedded on the way in, Korean hybrid search over the real socket, the worker's evictable lease
//! giving way to a chat model that needs the budget, `memory.reindex_embeddings` catching up, and
//! the `memory.embeddings_*` settings.

mod common;

use std::time::Duration;

use serde_json::{json, Value};

use common::*;
use lai_infra_ipc::IpcClient;

const MB: i64 = 1_000_000;

const MEMORIES: &[&str] = &[
    "사용자는 주말마다 바닷가에서 서핑을 즐긴다",
    "사용자는 매운 음식을 전혀 못 먹는다",
    "사용자의 반려견 이름은 콩이다",
    "사용자는 아침마다 아메리카노를 마신다",
];

fn embedding_spec() -> Value {
    json!({
        "embedding_dim": 64,
        "concepts": [
            ["바닷가", "해변", "바다"], ["서핑", "파도타기"], ["매운", "맵", "얼큰"],
            ["강아지", "반려견", "멍멍이"], ["커피", "아메리카노", "카페"]
        ]
    })
}

async fn embeddings(client: &IpcClient) -> Value {
    ok(client, "memory.embeddings_status", json!({})).await["status"].clone()
}

async fn remember(client: &IpcClient, content: &str) -> Value {
    ok(
        client,
        "memory.remember",
        json!({"proposal": {"kind": "semantic", "subject": "user", "content": content}}),
    )
    .await["memory"]
        .clone()
}

async fn top_hit(client: &IpcClient, text: &str) -> Value {
    ok(
        client,
        "memory.search",
        json!({"query": {"text": text, "limit": 3}}),
    )
    .await["hits"][0]
        .clone()
}

async fn snapshot(client: &IpcClient) -> Value {
    ok(client, "resources.snapshot", json!({})).await["snapshot"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn embeddings_end_to_end_with_eviction_and_reindex() {
    let tmp = short_tmp();
    let settings = make_settings(
        tmp.path(),
        json!({"models": {"auto_restart_on_crash": true}}),
    );
    let models = settings.models_dir();
    std::fs::create_dir_all(models.join("embeddings")).unwrap();
    let embedder = models.join("embeddings/Qwen3-Embedding-0.6B-test.gguf");
    tiny::build_gguf_embedding(&embedder);
    write_spec(&embedder, embedding_spec());
    gguf_model(&models.join("tiny.gguf"), json!({"reply": "hello"}));
    let app = start(settings).await;
    let client = connect(&app, "pytest").await;

    // The embedding model is found (and is not offered as a chat model).
    let status = embeddings(&client).await;
    assert_eq!(status["enabled"], true);
    assert_eq!(status["model_id"], "qwen3-embedding-0.6b");
    assert_eq!(status["model"]["id"], "qwen3-embedding-0.6b-test");
    assert_eq!(status["model"]["dimensions"], 64);
    assert_eq!(status["worker"]["state"], "idle");
    let listing = ok(&client, "model.list", json!({})).await;
    assert!(
        listing["models"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| !m.to_string().contains("embeddings")),
        "{listing}"
    );

    // Writes are embedded on the way in by a separate worker process holding a lease.
    for text in MEMORIES {
        remember(&client, text).await;
    }
    let status = embeddings(&client).await;
    assert_eq!(status["worker"]["state"], "ready", "{status}");
    assert_eq!(
        (&status["eligible"], &status["indexed"], &status["stale"]),
        (&json!(4), &json!(4), &json!(0))
    );
    eprintln!("embedding worker (fake engine): {}", status["worker"]);
    let pid = status["worker"]["pid"].as_i64().unwrap();
    assert!(pid_alive(pid));
    let lease = status["worker"]["lease_bytes"].as_i64().unwrap();
    assert!(lease > 0);
    let snap = snapshot(&client).await;
    assert!(snap["leases"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l["owner"].as_str().unwrap().starts_with("embedding:")));

    // Korean paraphrases with no shared FTS term are found through the vector path.
    let hit = top_hit(&client, "해변 파도타기 취미").await;
    assert_eq!(hit["memory"]["content"], MEMORIES[0], "{hit}");
    assert_ne!(hit["method"], "fts");
    let hit = top_hit(&client, "멍멍이는 뭐라고 불러?").await;
    assert_eq!(hit["memory"]["content"], MEMORIES[2], "{hit}");
    let hit = top_hit(&client, "반려견 콩").await;
    assert_eq!(hit["method"], "hybrid");

    // A chat model that needs almost the whole (lowered) budget evicts the worker.
    let budget = 3 * GB;
    ok(
        &client,
        "settings.update",
        json!({"values": {"resources.model_memory_budget_bytes": budget}}),
    )
    .await;
    let padded = models.join("padded.gguf");
    sparse_gguf(&padded, 2 * GB as u64, json!({"reply": "hi"}));
    let listing = ok(&client, "model.list", json!({})).await;
    let model = model_by_name(&listing, "padded.gguf");
    let estimate = ok(
        &client,
        "model.estimate",
        json!({"model_id": model["id"], "params": small_params()}),
    )
    .await["estimate"]["total_bytes"]
        .as_i64()
        .unwrap();
    let overhead = estimate - 2 * GB;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&padded)
        .unwrap()
        .set_len((budget - 100 * MB - overhead) as u64)
        .unwrap();
    let (_, chat) = load(&client, "padded.gguf", None).await;
    let need = chat["estimate"]["total_bytes"].as_i64().unwrap();
    assert!(
        need > budget - lease && need <= budget,
        "need {need}, lease {lease}"
    );
    let status = embeddings(&client).await;
    assert_eq!(status["worker"]["state"], "evicted", "{status}");
    assert_eq!(status["worker"]["evictions"], 1);
    assert_eq!(status["worker"]["lease_bytes"], 0);
    wait_for(|| async { !pid_alive(pid) }).await;
    let snap = snapshot(&client).await;
    assert!(snap["reserved_bytes"].as_i64().unwrap() <= budget);
    assert!(snap["budget_bytes"].as_i64().unwrap() <= 15 * GB);

    // While the chat model holds the budget, a new memory is saved without a vector.
    remember(&client, "사용자는 지하철로 출근한다").await;
    let status = embeddings(&client).await;
    assert_eq!(status["stale"], 1);
    assert_eq!(status["worker"]["state"], "evicted");
    let hit = top_hit(&client, "지하철").await; // FTS5 still finds it
    assert_eq!(hit["memory"]["content"], "사용자는 지하철로 출근한다");

    // The chat model unloads; the reindex catches up.
    ok(&client, "model.unload", json!({})).await;
    let started = ok(
        &client,
        "memory.reindex_embeddings",
        json!({"action": "start"}),
    )
    .await["status"]
        .clone();
    assert!(started["job"].is_object(), "{started}");
    wait_for(|| async {
        let s = embeddings(&client).await;
        s["stale"] == 0 && s["job"]["status"] == "completed"
    })
    .await;
    let status = embeddings(&client).await;
    assert_eq!(status["indexed"], 5);
    assert_eq!(status["job"]["done"], 1);

    // Cancel with nothing running is a no-op; `force` re-embeds everything.
    ok(
        &client,
        "memory.reindex_embeddings",
        json!({"action": "cancel"}),
    )
    .await;
    ok(
        &client,
        "memory.reindex_embeddings",
        json!({"action": "start", "force": true}),
    )
    .await;
    wait_for(|| async {
        let s = embeddings(&client).await;
        s["job"]["status"] == "completed" && s["job"]["force"] == true
    })
    .await;
    assert_eq!(embeddings(&client).await["job"]["done"], 5);

    // Switching embeddings off stops the worker and frees its lease; search stays FTS-only.
    ok(
        &client,
        "settings.update",
        json!({"values": {"memory.embeddings_enabled": false}}),
    )
    .await;
    assert_eq!(embeddings(&client).await["worker"]["state"], "disabled");
    // The worker stops in the background: its lease goes away.
    wait_for(|| async {
        !snapshot(&client).await["leases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["owner"].as_str().unwrap().starts_with("embedding:"))
    })
    .await;
    assert_eq!(embeddings(&client).await["worker"]["lease_bytes"], 0);
    let hit = top_hit(&client, "서핑").await;
    assert_eq!(hit["method"], "fts");
    let err = remote(
        rpc(
            &client,
            "memory.reindex_embeddings",
            json!({"action": "start"}),
        )
        .await,
    );
    assert_eq!(code(&err), "CONFLICT");

    // An unknown model id leaves the worker unavailable.
    ok(
        &client,
        "settings.update",
        json!({"values": {"memory.embeddings_enabled": true, "memory.embedding_model_id": "bge-m3"}}),
    )
    .await;
    wait_for(|| async { embeddings(&client).await["worker"]["state"] == "unavailable" }).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_reindex_resumes_after_a_core_restart() {
    let tmp = short_tmp();
    let settings = make_settings(tmp.path(), json!({}));
    let models = settings.models_dir();
    std::fs::create_dir_all(models.join("embeddings")).unwrap();
    let embedder = models.join("embeddings/qwen3-embedding-0.6b-test.gguf");
    tiny::build_gguf_embedding(&embedder);
    // Slow embedding so the first core stops mid-job.
    let mut spec = embedding_spec();
    spec["embed_delay"] = json!(0.25);
    write_spec(&embedder, spec);

    // Memories written while embeddings are off: none has a vector.
    let app = start(settings.clone()).await;
    let client = connect(&app, "pytest").await;
    ok(
        &client,
        "settings.update",
        json!({"values": {"memory.embeddings_enabled": false}}),
    )
    .await;
    for i in 0..40 {
        remember(
            &client,
            &format!("{} (메모 {i})", MEMORIES[i % MEMORIES.len()]),
        )
        .await;
    }
    assert_eq!(embeddings(&client).await["stale"], 40);
    ok(
        &client,
        "settings.update",
        json!({"values": {"memory.embeddings_enabled": true}}),
    )
    .await;
    // Turning embeddings on starts the catch-up job by itself.
    wait_for(|| async {
        embeddings(&client).await["job"]["done"]
            .as_i64()
            .is_some_and(|d| d >= 16)
    })
    .await;
    client.close().await;
    app.stop().await.unwrap();

    let app = start(settings).await;
    let client = connect(&app, "pytest").await;
    wait_for(|| async {
        let s = embeddings(&client).await;
        s["job"]["status"] == "completed"
    })
    .await;
    let status = embeddings(&client).await;
    assert_eq!(status["indexed"], 40);
    assert_eq!(status["stale"], 0);
    assert_eq!(status["job"]["done"], 40, "the same job finished: {status}");
    client.close().await;
    app.stop().await.unwrap();
}
