# Phase 8.5 report: Korean embeddings and hybrid retrieval

Phase 8.5 is Rust-only, like Phases 5 to 8. No new crate was added. It turns on the extension point
that Phase 3 left in place (`EmbeddingProvider`, the `memory_embeddings` table, RRF hybrid search):
a local GGUF embedding model in its own engine worker, held as an **evictable lease** inside the 15 GB
model budget that always gives way to the chat/generation model, a **resumable, cancellable batch
reindex**, the `memory.embeddings_status` / `memory.reindex_embeddings` IPCs, the
`memory.embeddings_enabled` / `memory.embedding_model_id` settings, and Settings → Memory → "Semantic
search (embeddings)" in the app.

## Pieces

| Piece | Where | Role |
|---|---|---|
| Engine worker | `core/engines` `engines.py` (`LlamaCppEmbedder`), `worker.py`, `fake.py` | `load` with `"mode": "embedding"` opens the GGUF with `embedding=True` and the model's own pooling; op `embed` → event `embedded` (vectors) / `embed_failed`. The fake engine embeds by concept table (`concepts`), with `embedding_dim`, `embed_delay`, `fail_embed` for tests |
| Host | `lai-contracts` `model_runtime.rs`, `lai-infra-models` `host.rs` | `EngineLoadSpec.embedding`, `EngineInfo.dimensions` / `pooling`, `EngineHost::embed` (L2-normalised on the Rust side) |
| Contracts | `lai-contracts` `components/embeddings.rs` (new), `components/memory.rs`, `settings.rs`, `ipc.rs`, `ipc_payloads.rs` | `EmbeddingModelInfo`, `EmbeddingWorkerState` / `Status`, `EmbeddingReindexJob`, `EmbeddingsStatus`, `EmbeddingIndexStore` trait; `EmbeddingProvider::embed_query` / `active`; the two settings; the two IPCs |
| Model discovery | `lai-infra-models` `embeddings.rs` (new), `discovery.rs` | scan `<base>/models/embeddings/*.gguf` (GGUF header: architecture, dimension, context, pooling); id = lower-case file stem; `memory.embedding_model_id` matches it exactly or as a prefix ending at `-`, `_` or `.`. The chat scan skips that folder and any GGUF with a pooling type or an encoder architecture |
| Budget | `lai-application` `memory.rs` | `ModelMemoryGovernor::reserve_evictable` (never evicts anyone, refused when it does not fit) and eviction of evictable holders, oldest first, by a non-evictable `reserve` **only when that makes it fit**; measured worker RSS joins `measured_model_bytes` |
| Embedding service | `lai-application` `embedding.rs` (new) | `EmbeddingService`: resolves the model, reserves the lease, starts / stops the worker, embeds queries and documents (Qwen3-Embedding queries get its retrieval instruction), samples the worker's RSS, unloads after 5 idle minutes, at CRITICAL pressure, when switched off or evicted |
| Reindexer | `lai-application` `embedding_reindex.rs` (new), `lai-infra-db` `memory_store.rs`, migration `0009_embedding_reindex.sql` | `EmbeddingReindexer`: batches of 16 searchable memories (candidate / active / disputed) in id order; skips a memory whose vector matches its content SHA-256, model and dimension (unless `force`); cursor and counts persisted after each batch; resume after a restart; cancel; pause while a chat generation runs, at CONSTRAINED / CRITICAL or while the worker is evicted; purges other models' vectors on a model change. `catch_up` runs at start and on settings changes |
| Memory manager | `lai-application` `memory_manager.rs` | writes embed the content when the worker can run (failure → saved without a vector, the reindex picks it up); search is RRF(K=60) of FTS5 and cosine, FTS-only when no vector path is available |
| IPC handlers | `lai-agent` `embedding_handlers.rs` (new) | `memory.embeddings_status`, `memory.reindex_embeddings` (`start` / `cancel`, `force`) → `memory.embeddings_status_result` |
| Wiring | `lai-core` `app.rs` | creates `models/embeddings/`; builds the service (its own engine host factory, governor pressure, settings) and the reindexer (`ModelService::generating`); settings listener on the two keys; `MemoryManager::with_embedder`; shutdown cancels the job and unloads the worker before the lifecycle stops |
| App | `apps/macos` `Phase85Protocol.swift` (new), `AppState+Phase85.swift` (new), `SettingsView.swift` | wire types; Settings → Memory: on/off toggle, model picker (installed models), worker state and lease, indexed / stale counts with progress, job row, "Embed missing", "Re-embed all", "Cancel"; polls every 2 s while visible |

## IPC, schemas, settings

* `memory.embeddings_status` (`{}`) → `memory.embeddings_status_result` `{status}`: `enabled`,
  `model_id` (setting), `model` (resolved model or null), `available_models`, `worker` (`state`:
  `disabled` / `unavailable` / `idle` / `loading` / `ready` / `evicted` / `failed`, `pid`,
  `model_id`, `lease_bytes`, `resident_bytes`, `evictions`, `last_error`), `eligible`, `indexed`, `stale`, `job`.
* `memory.reindex_embeddings` (`{action: "start" | "cancel", force: false}`) → the same result.
  `start` with embeddings off or no model → `CONFLICT` with the reason; a running job is returned
  as is.
* Settings: `memory.embeddings_enabled` (bool, default `true`), `memory.embedding_model_id`
  (string, default `qwen3-embedding-0.6b`). Changing either refreshes the model list and starts
  catch-up (switching off unloads the worker; search falls back to FTS5).
* `schemas/ipc/v1`: both message schemas and three new examples. Migration `0009` (schema version 9).
* Model folder: `~/Library/Application Support/LocalAIAssistant/models/embeddings/` (created at start).

## Verification

Run on macOS (Apple Silicon, 24 GiB).

### Real model (Qwen3-Embedding-0.6B-Q8_0, llama.cpp 0.3.38, Metal)

`LAI_REAL_EMBEDDINGS=1 cargo test -p lai-core --test real_embeddings -- --ignored --nocapture`
(`lai-core/tests/real_embeddings.rs`, real core over its socket, real engine worker, the real
Qwen3.5-9B-Q5_K_M chat model): **passed in 10 s**.

* Model: `Qwen3-Embedding-0.6B-Q8_0.gguf` from `Qwen/Qwen3-Embedding-0.6B-GGUF`, 639 150 592 bytes,
  SHA-256 `06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439` (matches the repository's
  LFS hash). Resolved as id `qwen3-embedding-0.6b-q8_0`, dimension 1024, pooling `last`.
* **Korean recall**, 20 memories, 20 paraphrased queries that share almost no words with the memory
  (e.g. "사용자는 주말마다 바닷가에서 서핑을 즐긴다" ← "해변에서 파도 타는 취미"):

  | Search | recall@1 | recall@3 |
  |---|---|---|
  | FTS5 only (embeddings off) | 0.05 | 0.05 |
  | Hybrid FTS5 + vector, RRF | **0.85** | **1.00** |
  | Hybrid, with the 9B chat model loaded at 32k context | 0.85 | 1.00 |
  | Worker evicted by the chat model at 98k context (FTS5 fallback) | 0.05 | 0.05 |
  | After the chat model unloads (worker reloads on demand) | 0.85 | 1.00 |

* Reindex of the 20 memories after switching embeddings on: about 1.0–1.3 s, including the model load.
* **Worker memory**: RSS 1.23 GB (1 227 866 112 bytes) while ready; lease 1.34 GB (1 343 793 664 bytes:
  weights + 2048-token KV + activations + 384 MiB overhead), so the lease stays above the measured RSS.
* **Budget, chat at 32k** (estimate 10.26 GB): chat + worker = 11.60 GB reserved ≤ 15 GB, so the
  worker stays; measured model RSS 9.0 GB.
* **Budget, chat at 98k** (estimate 14.56 GB, does not fit beside the 1.34 GB lease): loading the chat
  model **evicted the worker** (process gone, lease 0, `evictions: 1`, `last_error` "evicted: the
  chat model needs the memory"); reserved 14.56 GB ≤ 15 GB, measured 9.95 GB. While the chat model
  held the budget the worker did not squeeze back in (search answered from FTS5); after the unload
  the next search reloaded it. No out-of-memory and no reservation over the cap at any point.

### Automated tests

* `LAI_TEST_PYTHON=/opt/homebrew/bin/python3.12 cargo test --workspace --no-fail-fast`:
  **673 passed, 0 failed, 4 ignored** (71 test binaries; Phase 8 was 648 / 3 / 68). The new
  ignored one is `real_embeddings` above. New and changed Phase 8.5 tests:
  * `lai-application --test test_embeddings` (19), the real `SqliteMemoryStore` with a scripted engine:
    Korean paraphrase recall (FTS 0/7 → hybrid 7/7, method `hybrid`), the Qwen3 query instruction,
    FTS fallback without a model; the evictable lease and its eviction by a chat reservation, no
    eviction when the chat model would not fit anyway, the worker never reserving past the budget,
    eviction when the measured total passes the budget, unload at CRITICAL pressure and when switched
    off; idempotent reindex and `force`, stale after an edit, **resume after a restart**, **cancel**,
    pause for a running generation and for CONSTRAINED pressure, a failing engine fails the job, a
    model change re-embeds at the new dimension and purges the old vectors, deletion cascade, the
    budget holding through a load / evict / reload cycle.
  * `lai-core --test e2e_embeddings` (2), the real core over its socket with the fake engine in a real
    worker process: status, writes embedded, Korean recall, eviction by a chat model at a 3 GB budget,
    a memory written while the chat model holds the budget is stale and is picked up after the unload,
    cancel and `force`, switching off (lease released, FTS search, reindex → `CONFLICT`), an unknown
    model id → `unavailable`; and a reindex interrupted by a core stop that **resumes after the
    restart** from its persisted cursor.
  * `lai-infra-models --test host_worker`: llama.cpp embedding mode with a tiny real GGUF (random
    weights, `pooling_type` set); `embeddings.rs` unit tests (scan, id resolution).
  * `lai-infra-db`: migration 0009 (schema version 9, checksum, contiguous files); the store's
    coverage / stale / purge queries run through the real `SqliteMemoryStore` in `test_embeddings`.
  * `lai-contracts`: IPC type counts (69 client, 62 server), settings registry (44).
* `cargo clippy --workspace --all-targets`: exit 0, **0 errors**; 820 warning lines (Phase 8: 789),
  the same `result_large_err` lint on new `LaiResult` functions and per-target summary lines.
* `cargo run -p lai-core -- export-schemas --check`: `ok: 134 files match, 131 examples validate`.
* `swift build`: OK. `swift test`: **105 passed** (36 + 40 + 29): the new
  `Phase85EndToEndTests.embeddingsStatusSettingsAndReindex` (live release core: status with no
  model, reindex refused with the reason, cancel, both settings switch the worker state) and the
  wire-example round trips for the three new examples.

### Not verified

* The Settings → Memory section compiles and its calls are covered by the Swift end-to-end test; it
  was not clicked through in the running app.
* bge-m3 and other embedding models were not tried (only Qwen3-Embedding-0.6B-Q8_0); the scan and
  id rules are model-agnostic, the query instruction is Qwen3-only.
* Recall was measured on 20 hand-written Korean pairs, not a public benchmark.
* MLX has no embedding path; the worker is llama.cpp only.

### Behaviour to be aware of

* Embeddings are **on by default**: with a matching GGUF in `models/embeddings/` the core indexes
  existing memories at start (paused while a reply is being generated or the Mac is under pressure).
  Without a model nothing changes (FTS5 only).
* The worker gives way to the chat model only when it has to: with the 9B model at the default 8k
  context, and up to at least 32k, both fit (11.6 GB at 32k). At very large chat contexts it is evicted and search is FTS5-only until the chat
  model unloads.
* A model change re-embeds every memory and deletes the old model's vectors.
