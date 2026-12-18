# Phase 3 report: Agent Core, persistent long-term memory, context lifecycle

Phase 3 is built on Phases 1–2 (commits a98c519, 59da388, 63d4ae8). SQLite is the single source of truth. The model
never writes to the database or to files: it returns text, and the core validates that text and decides what is
stored, through `MemoryManager` only.

## What exists now

### Agent Core (`application/agent.py`, `application/tools.py`)

| Piece | What it does |
|---|---|
| Loop | Plan → execute → observe → evaluate, repeated until a final answer or a limit. **Plan**: the model replies with one JSON decision, constrained by a JSON-schema grammar on llama.cpp whose `tool` enum lists only the task's allowed tools. `parse_decision` validates it again on its own (up to 2 retries, then `INVALID_DECISION`). **Evaluate** is deterministic: max steps, tool-call budget, 3 failed steps in a row, 2 identical calls. |
| Persistence | Write-ahead: each step row (`agent_steps`) is written before the step runs, and finished exactly once (a trigger enforces this). Tool results are archived as immutable events. |
| Cancel | `agent.cancel` or the dashboard task cancels the running step. The open step is marked failed and the task `cancelled`. |
| Recovery and resume | At startup, `started` steps become `unknown_outcome` and running tasks become `interrupted`. `agent.resume` rebuilds the conversation from the stored steps and tells the model which outcomes are unknown, so nothing with side effects is silently re-run. |
| Tool registry | One central registry with an explicit allowlist. The 7 built-ins are `memory_search`, `memory_remember`, `conversation_search`, `working_memory_set`, `working_memory_get`, `current_time` and `calculator` (an AST evaluator, not `eval`). There is **no shell, code, file-system or network tool**. Arguments go through strict Pydantic models: no coercion, no extra keys, bounded sizes. Every call has a timeout (capped by `agent.tool_timeout_seconds`) and typed error codes: `UNKNOWN_TOOL`, `TOOL_NOT_ALLOWED`, `INVALID_ARGUMENTS`, `TIMEOUT`, `RATE_LIMITED`, `CHAIN_BLOCKED`, `PERMISSION_DENIED`, `TOOL_FAILED`, `REPEATED_CALL`. A tool cannot call another tool. Once a task has read untrusted content, any tool with side effects needs the user's approval in the dashboard. |
| Episodes | A completed task leaves an episodic memory grounded in the system's own record of the task. The model's answer is never part of it. |

### Long-term memory (`application/memory_manager.py`, `infrastructure/db/memory_store.py`, migration 0004)

* **Kinds:** semantic, episodic, procedural, relational and working.
* **Each memory carries:** subject/predicate/object, content, status, verification, sensitivity, confidence,
  importance, version, tags, validity and access statistics.
* **Related tables:**
  * `memory_versions`: immutable history.
  * `memory_sources`: provenance, i.e. archive event and exact excerpt.
  * `memory_links`: relationships.
  * `memory_tags`.
* **Raw archive:** `archive_events` holds messages, tool results, task events, snapshots and documents.
  * Rows are immutable (a trigger forbids updates).
  * Rows can be deleted only while an erasure request is executing.
  * Markdown and JSONL are used only for `memory.export`.
* **Verification comes from provenance, never from wording.**
  * `user_stated` and `user_confirmed` need the user's own words, matched verbatim, in an event of the same
    session or task.
  * Model output (including consolidation summaries, archived with `MODEL` trust) gives at most `model_inferred`.
  * Documents and tool content give `untrusted_source`.
  * Instruction-like text is flagged and stored only as data.
* **Writes:**
  * Secrets are refused.
  * Sensitive memories are hidden from the agent unless `memory.agent_can_read_sensitive` is on.
  * Duplicates merge: sources and confidence are added.
  * A new value for the same attribute from an equal or stronger source becomes a new version.
  * A weaker conflicting value is stored as `conflicting`, linked with `contradicts`.
* **Search:**
  * FTS5 over Korean-aware derived terms: syllable bigrams with particles removed (`contracts/text_search.py`).
  * Ranked by 0.6 × BM25 relevance + 0.15 × importance + 0.15 × confidence + 0.1 × recency (90-day decay).
    Unverified memories rank lower.
  * `memory_embeddings` and the `EmbeddingProvider` / `Reranker` protocols are the extension point for Korean
    embeddings, vector and hybrid retrieval, and reranking.
* **Control:**
  * Every change goes through `MemoryManager` with a principal (user, agent or system), is checked, and is audited.
  * `memory.delete` (memory, session, event or task) and `memory.clear` run as erasure requests.
  * Deletion propagates: a deleted event takes the memories that depend only on it.
  * Retention runs the same way but keeps long-term memories, with excerpts only.
  * Backup and recovery are the Phase 1 verified online backups.

### Context Lifecycle Manager (`application/context_manager.py`, `application/consolidation.py`)

* **Window:** the active window is `min(memory.context_token_budget, the loaded model's context length)`. The
  budget defaults to 100K and can never go above 100K.
* **Measurement:** every prompt is measured with **the loaded model's own tokenizer**, through the engine worker,
  including the chat template. The `context.status` breakdown covers system, summary, handoff, retrieved memories,
  tool schemas, history, the new input and the generation reserve.
* **Thresholds:** rollover is prepared at **70–75 %** (70–75K of 100K), as a background run. Urgent consolidation
  happens at **85–90 %** (85–90K), before the reply. The exact points move earlier within those ranges for
  conversations that grow fast. The core never waits for 100K.
* **Consolidation** is one resumable state machine per run (`consolidation_runs`), under a per-session lock:
  1. `raw_preserved`
  2. `task_snapshotted`: open agent tasks, recorded as a `SYSTEM` event.
  3. `extracted`: in batches that fit the model. Each batch is saved, so a crash re-asks nothing already done.
     Candidates may cite only events of their own batch.
  4. `validated`: `MemoryManager.check`.
  5. `committed`: memories, summary and handoff written in one transaction.
  6. `context_verified`: the replacement context (summary + handoff + kept messages) is built and measured, and
     must be smaller than the current context and fit, **before** anything is retired.
  7. `completed`: old messages are retired, the generation is closed, and the next one opens.
* **Each stage is idempotent and the run is resumable:**
  * The recovery loop and the startup step continue open runs.
  * After 3 failed attempts a run is abandoned, and the old context stays live.
  * Summaries of an unfinished generation are never used.
  * Automatic triggers back off for 10 minutes after a failure. A manual request always runs.
* **If extraction fails:**
  * the summary falls back to a deterministic one;
  * if even consolidation cannot shrink the context (a tiny model window), only that one prompt leaves out the
    oldest live messages;
  * nothing is deleted, and those messages are consolidated later.
* **Four separate layers:** raw history (`archive_events`, and the full transcript the UI shows), compact summaries
  (`context_summaries`), handoff summaries (`handoff_summaries`) and long-term memories (`memories`). Each one is
  fenced as data in the system prompt.

### IPC (protocol v1)

* **New requests (15):**
  * Agent: `agent.run`, `agent.resume`, `agent.cancel`, `agent.list`, `agent.get`.
  * Memory: `memory.remember`, `memory.search`, `memory.get`, `memory.update`, `memory.verify`, `memory.retract`,
    `memory.delete`, `memory.export`.
  * Context: `context.status`, `context.consolidate`.
* **New responses (10)** and the streamed event `agent.step`.
* **Examples:** 82 example messages in total. Python and Swift both decode every one.
* **Swift:** typed mirrors are in `Phase3Protocol.swift`.
* **Settings:**
  * memory: `memory.auto_consolidate`, `memory.retrieval_max_items`, `memory.agent_can_read_sensitive`;
  * agent: `agent.max_steps`, `agent.max_tool_calls`, `agent.tool_timeout_seconds`;
  * the context budget range is now 4K–100K;
  * they appear in the Memory settings tab.

## Test results (run 2026-12-18 on this Mac: M5, 24 GiB, macOS 27.2)

**Python:** `cd core && ../.venv/bin/python -m pytest -q`
```
247 passed, 1 skipped in 24.24s        (the skipped test is the opt-in real-model run below)
```
`mypy --strict` reports `Success: no issues found in 119 source files`.

I ran the whole suite 11 times in a row. One run, the one right after the Swift e2e suite, had 1 failure that I
could not reproduce in the next 10 runs, and the output did not name the test. Treat one test as possibly
timing-sensitive under load.

| Requirement | Tests |
|---|---|
| Long-term recall | `test_long_term_memory.py`: 26 tests (FTS ranking, recall into context, access stats). `test_consolidation_end_to_end`: facts extracted from a conversation are stored as `user_stated`, each citing the user's archived message verbatim. Also the real-model run. |
| Multi-session continuity | `test_multi_session_continuity_and_korean_retrieval`: memories from session A are recalled into session B's prompt, both by a fresh service and after a restart. A's summary and handoff do not leak into B. |
| Task recovery | `test_crash_mid_tool_is_recovered_and_resumed`: the step becomes `unknown_outcome`, the task `interrupted`; resume finishes it, and the model is told the outcome is unknown. `test_interrupted_agent_task_survives_restart`: a real core is stopped mid-task and a new core reports the task through IPC. `test_cancel_stops_a_running_task`. |
| Korean FTS5 retrieval | Particles and bigram tests in `test_long_term_memory.py`. Recall by "고양이" ("cat") and "아메리카노" in the continuity test. |
| Duplicates and conflicts | `test_duplicates_and_conflicts_across_runs`: a repeated fact merges, and a newer statement of the same attribute becomes version 2, with the old value kept in the history. Also the conflict and version tests in `test_long_term_memory.py`. |
| Source attribution | Every stored memory's sources point to archive events. The tests check that the trust is `user` and that the excerpt is verbatim. `memory.get` returns the versions and the sources. |
| Contamination prevention | `test_model_claims_do_not_become_verified_facts`: the extractor cites the assistant's own message, misquotes the user, and cites an event outside its batch; nothing is verified. `test_injected_instructions_stay_data`: an injected document taints the task, the write is refused without approval, and nothing about "admin rights" is stored. Untrusted-document tests are in `test_long_term_memory.py`. |
| Restart recovery | `test_crash_at_any_stage_resumes_idempotently` × 7 stages: after the crash, the live context is unchanged and no summary is visible. A restarted service finishes the run without asking the model again for extraction it already saved. Memories are not duplicated and event uids are unique. Also `test_summaries_of_unfinished_generations_stay_hidden` and `test_run_fails_permanently_after_three_attempts`. |
| Tool registry | `test_registry_validates_arguments_itself` (wrong type, extra key `shell`, path-like timezone), `test_registry_allowlist_and_no_dangerous_tools`, `test_calculator_is_not_eval`, `test_no_tool_chaining_timeouts_and_call_caps`, `test_side_effects_after_untrusted_content_need_approval`. |
| Thresholds | `test_thresholds_are_adaptive_and_inside_the_ranges` (and the 100K ceiling), `test_levels_follow_the_measured_prompt` (OK, then prepare, then urgent, then over). |
| IPC, export, erasure | `test_memory_api_over_ipc` (a strict payload refused by the server, export file modes 0700/0600), `test_chat_agent_context_and_erasure` (tiny real GGUF: chat, `context.status`, a streamed `agent.run`, and `memory.clear`, after which every Phase 3 table is empty), `test_small_context_chat_keeps_answering`. |

**How the model is exercised.** The agent and extraction tests use a **scripted language model**
(`tests/fixtures/scripted_lm.py`), so every branch is deterministic and the assertions check what the core did
with the model's output. Its token counter is a stand-in. Real tokenizers and engines are exercised by:
* the tiny real GGUF / MLX models, in `test_phase3_core.py`, `test_model_runtime.py` and the Swift e2e tests;
* Qwen, in the run below.

**Swift:** `cd apps/macos && swift test`
```
Test run with 35 tests in 4 suites passed after 1.115 seconds.   (LAICoreClientTests: 82 examples, Phase 3 payloads)
Test run with 14 tests in 3 suites passed after 8.233 seconds.   (LAIAssistantKitTests: app ↔ real core and engines)
```

## Real model run (Qwen3.5-9B Q5_K_M, llama.cpp, Metal)

`LAI_REAL_MODEL=1 ../.venv/bin/python -m pytest -s tests/integration/test_phase3_real_model.py` (opt-in; it only
reads the model file):

```
1 passed in 89.35s
```
| Step | Result |
|---|---|
| Load (`model.list` via a read-only search path, 16K context) | 2.8 s |
| Session A: 4 turns, the first being "제 고양이 이름은 나비예요. 그리고 저는 매일 아침 아메리카노를 마셔요." ("My cat's name is Nabi, and I drink an Americano every morning."), with the budget lowered to 4K so the turns cross the thresholds | prompt 588 → 1040 → 1492 tokens, measured with Qwen's tokenizer; status 1698 / 4000 (prepare 2800, urgent 3400) |
| `context.consolidate` | completed in 56.7 s. Generation 1 → 2, 6 messages retired, **1698 → 806 tokens**. 2 memories created, 4 candidates rejected by the core. |
| Memory | "사용자의 고양이는 나비입니다." ("The user's cat is Nabi.") is `user_stated`. Its source is the user's own message (trust `user`, verbatim excerpt). |
| Agent: "123 곱하기 456을 계산기로 계산해서 결과만 알려줘" ("calculate 123 × 456 with the calculator and give only the result") | `succeeded` in 13.1 s with 1 tool call (`calculator`). Answer: "123 곱하기 456의 결과는 56088입니다." ("123 × 456 is 56088.") |
| Core restart, new session: "제 고양이 이름이 뭐였죠?" ("What was my cat's name?") | "고양이 이름은 **나비**입니다." ("The cat's name is **Nabi**.") The memory was recalled from SQLite into a different session after the restart. |

## Changes to earlier behavior

* `chat.history` returns the whole transcript. Retired messages stay visible; only the model's context changes.
* `memory.clear` and the retention pruning now run as erasure requests, so they also remove archive events,
  memories, summaries and agent tasks.
* An invalid stored setting falls back to its default instead of failing the snapshot.

## Not in this phase

* There is no agent UI in the app yet. The IPC and Swift types exist. The dashboard lists running agent tasks (which
  can be cancelled) and consolidation runs.
* Korean embedding and vector retrieval: only the schema and protocols exist. No model is downloaded.
