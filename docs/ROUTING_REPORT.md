# Hybrid model routing: cloud first, private work on this Mac

Every model call goes through one router (`lai-application/src/routing.rs`). By default the answer
comes from a free cloud model, so nothing large sits in this Mac's memory. A local model takes over
when the cloud cannot answer, and is the only one that ever sees private work.

Verified on Linux (x86_64) with a cloud stand-in on 127.0.0.1 and the fake engine; no test calls a real
provider or needs a key. **Not verified yet (needs the Mac or a real key):** see the last section.

## Which model answers

| Mode (`routing.mode`) | Not private | Private |
|---|---|---|
| `hybrid` (default) | cloud; short small talk by the tiny model when it says so | local |
| `cloud_first` | cloud | local |
| `local_only` | local | local |

* The cloud is skipped, and the large local model answers, when the Mac is offline, the provider answers
  429 or 5xx, refuses the key or the request, takes longer than `routing.cloud_timeout_seconds` for its next
  piece, or breaks off. The provider is then left alone for a while (`retry-after`, else 20 to 600 s).
* A request the tiny model calls `heavy_coding` or `heavy_local` still goes to the cloud when it is not
  private: this Mac's memory comes first.
* Nobody can answer (no local model, or critical memory pressure for 10 s): a clear error, never the cloud
  for something private.

## Privacy

What is private is decided in code, before any cloud call; the tiny model can only add to it.

1. `privacy::private_reason` looks at the request: the screen, accounts, sign-ins, passwords, keys, mail,
   calendar, or "keep this local". The words are broad on purpose.
2. **A call says where it may go** (`CompleteOptions.route`). One that says nothing is private.
3. **`local_only` marks** on conversations, agent tasks and memories (migration 0011). They are set once and
   never taken back, and database triggers carry them along: task → its conversation → memories taken from it.
   The mark is written before a model or a private tool sees the content.
4. An agent task becomes local-only before it calls a private tool (`privacy::PRIVATE_TOOLS`: the screen, app
   control, Gmail, Calendar, signed-in browsing, shortcuts) or when a search finds something from a
   local-only conversation. It stays so after a crash and resume.
5. Last gate: `privacy::prompt_reason` reads the finished prompt right before the one place that starts a
   cloud call and refuses screen sections, private tool results and credentials.

Memories marked sensitive or local-only are left out of prompts for the cloud. **Existing conversations,
tasks and memories are all marked local-only by the migration**: they were written when nothing left the Mac.

* A conversation held in `local_only` mode is marked local-only by its first turn, like a private one, so
  switching to `hybrid` or `cloud_first` later never sends what was said in that mode to the cloud.
* A web search from a conversation or task that stays on this Mac asks first and shows the search words
  ("always allow" covers later ones). In other chats `web.search_enabled` is the consent.
* The tiny model is not asked for its opinion when `privacy::private_reason` already keeps the request on this
  Mac; the rules alone decide it.
* A request the tiny model could not sort (timeout or failure, `not_sorted`) stays on this Mac for that turn
  only: the conversation is not marked local-only, and the message is sorted again before a later turn may
  reach the cloud.
* A general how-to about a sensitive subject ("월급 실수령액 계산하는 법", "병원 진료 예약 양식") is not
  private; the same words about the user or someone close to them are.

## Memory on this Mac

`ModelService` is now a pool of two `ModelSlot`s, both under `ModelMemoryGovernor`:

| | tiny (`router`) | large (`worker`) |
|---|---|---|
| For | sorting requests (JSON), chat titles, small talk | private, offline and over-limit work |
| Size | weights + context at most 1.2 GB (the engine process at most 2 GiB) | the usual budget, 15 GB at most |
| Loaded | when a chat opens or a request needs it | when a request needs it |
| Unloaded | chat closed (`chat.presence`), or `routing.router_idle_minutes` (10) | after the last call of the work, or `routing.worker_idle_seconds` (0) |

* One chat turn or agent task holds the large model across its calls (one load), and lets go of it while an
  approval waits for the user.
* A model loaded by hand from the menu leaves after `routing.loaded_idle_minutes` (10; 0 keeps it).
* The tiny model's lease gives way when the large one needs the room. The Resource Governor's pacing applies
  to both.

## Handing over in the middle

The same messages go to the local model, so no conversation state is lost. A streamed answer that breaks off
is continued, not repeated (`Stitch` removes an overlap). A whole answer (an agent's next step) that breaks
off is thrown away and asked for again before any tool runs, so no tool runs twice.

## Cloud adapter (`lai-infra-cloud`)

`CloudLanguageModel` speaks OpenAI-compatible chat completions (streaming, JSON schema, tool calls). When a
provider refuses a JSON schema it steps down: schema, plain JSON, a function call, then no constraint.
https only (http for a server on this Mac), no redirects. Presets, as documented by the providers on
2026-12-22; the model is a setting because free offers change:

| Provider | Model when none is set | Tokens per request |
|---|---|---|
| Groq | `openai/gpt-oss-120b` | 8,000 (the free plan's limit a minute) |
| OpenRouter | `openrouter/free` (50 free requests a day without credits) | 32,000 |
| Gemini | `gemini-3.8-flash` | 128,000 |
| Custom | – | 32,000 |

The key is saved by `routing.set_key` in the Keychain only, one entry per provider (a custom one per
address). It is in no setting, database, log or error; `routing.cloud_connected` only names the providers
that have one, so that the Keychain is not asked for users without a cloud.

## Differences from the request, and why

* **Agent steps keep the app's own JSON format** instead of the provider's tool calls. A task can then move
  between the cloud and a local model at any step. The adapter supports native tool calls and uses them when a
  provider takes nothing else.
* **Groq's free plan is small** (8,000 tokens a minute), so long chats are summarized earlier there, or go to
  the local model.
* **Qwen2.5-1.5B Q4 weighs about 1.0 GB** (Q4_K_M). With its context it fits the 1.2 GB limit, but the engine
  process adds its own memory on top. Qwen3.5-0.8B Q4 (about 0.5 GB) is the better tiny model.
* Without a tiny model the fixed rules sort requests, and chats get no title.
* The free plan of Gemini may use what is sent to improve Google's products; the settings say so.

## IPC, settings, app

* `routing.status`, `routing.set_key`, `chat.presence`, `chat.set_local_only`; `route` in `chat.reply`,
  `routing` in `dashboard.snapshot_result`, `local_only` in `chat.send`, `agent.run` and chat sessions.
* Settings `routing.*` (see [REFERENCE.md](REFERENCE.md)), in the app under Settings › Model.
* The chat shows who answers (cloud, small local, large local, with the reason when the cloud did not) and a
  lock that keeps a chat on this Mac.

## Tests

`lai-application/tests/test_routing.rs` (router JSON, forced local routing, offline and 429, on-demand load and
unload, idle limits), `lai-core/tests/e2e_routing.rs` (the same through the real core, the key's whereabouts, an
agent task that turns private midway), `lai-infra-cloud/tests`, `lai-agent/tests/test_agent_core.rs` (privacy),
`lai-infra-db/tests` (marks and triggers).

## To check on the Mac

1. `scripts/verify.sh` (compiles the Swift app; `RoutingEndToEndTests` are new).
2. Settings › Model: choose a provider, save a key, send a message. The chat shows "Cloud · model".
3. Wi-Fi off, send again: the large local model loads, answers and leaves (Activity Monitor).
4. "지금 화면 요약해줘": answered locally, and the lock shows.
5. The tiny model's real memory with Qwen3.5-0.8B Q4, and that it leaves when the chat closes.
