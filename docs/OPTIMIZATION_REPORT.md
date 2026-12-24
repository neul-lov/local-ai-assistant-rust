# Resource and speed optimization

Goal: the fewest resources, and speed that does not cost any. Where memory, CPU or battery and speed pull
against each other, resources win. Features, approvals, the privacy rules, defaults and the database format
are unchanged, and there is no new dependency.

Measured on Linux (x86_64, 4 CPUs) with a cloud stand-in on 127.0.0.1 and the fake engine, old build
`b056883` against this branch, both with `cargo build --release`:

```bash
python3 scripts/bench_core.py --core OLD/lai-core --core NEW/lai-core --idle 60
```

**Not verified yet (needs the Mac):** everything in the last section.

## Numbers

| | Before | After |
|---|---|---|
| `lai-core` binary | 44.6 MB | 26.1 MB |
| Core memory at rest (PSS; 38 MB database) | 29.4 MB | 21.5 MB |
| Core memory after 20 turns and two long replies | 41.0 MB | 34.9 MB |
| Wakeups per minute at rest | 92 | 22 |
| CPU per minute at rest | 8.5 ms | 4.9 ms |
| Pressure helper asked per minute at rest | 12 | 2 |
| Messages to the app for a 2,000-piece reply in 4 s | 2,000 | 105 |
| Core CPU per streamed piece at that speed | 81 us | 45 us |
| First answer's first piece (chat window open 0.5 s) | 56 ms | 40 ms |
| Core CPU per chat turn | 3.5 ms | 3.0 ms |
| List of 50 conversations | 3.3 ms | 2.0 ms |
| Agent instructions, sent with every step | 24,040 characters | 15,320 characters |
| Nearest of 3,000 memory vectors (1,024 numbers each) | 16.7 ms | 6.1 ms |

Single-millisecond rows (turn, lists) move by up to a millisecond between runs. Start time (about 0.14 s with
the 38 MB database) and the time of one ordinary turn after the first did not change noticeably. The vector row
is `cargo test --release -p lai-infra-db --test stores -- --ignored --nocapture nearest_speed`.

## What changed

* **Release build** (`core/Cargo.toml`): whole-program optimization, no symbols. A release build takes some
  minutes longer (5 min 45 s here from nothing). Panics still unwind; backtraces of a release build have no names.
* **At rest** the core has almost no reason to wake up:
  * The Resource Governor takes one sample every 30 s instead of 5 s while the machine is calm, no model or
    browser is up, no task runs and nobody watches the dashboard. Work that begins takes a sample at once, and
    the first sign of pressure brings the full rate back. A `[governor] sample_interval_ms` still sets the rate.
  * The browser housekeeping, the sweeper of waiting account links, the screen loop (while capture is off) and
    the check for unfinished summaries sleep until there is something for them.
  * At most 4 worker threads.
* **Streamed replies**: the first piece goes out at once, later ones at most every 40 ms, together. A local
  model slower than 25 tokens a second is sent token by token as before. The text is the same.
* **Agent instructions**: tools are described without what only programs use (titles, "or null", "no other
  keys", timeouts). Every name, description, type, limit, default and choice stays. A cloud provider's token
  limits last longer; a local model has a third less to read in the instructions.
* **Memory search**: vectors are compared inside the database instead of being copied out. The embedding model
  is not loaded when no memory has a vector, and once, not several times, for the same question.
* **Database**: compiled statements are kept (64); the conversation list is one query instead of one per
  conversation; the memory used by the startup check is given back.
* **Message checking** (`lai-infra-ipc`): each checker holds only the definitions it uses.
* **Routing rules** are compiled when the chat window opens, not while the first message waits.
* **MLX** (`PromptCache` in `lai_engines/engines.py`): the state of the last prompt is kept for 60 s, and the
  next prompt is read only from where it differs. A follow-up turn or an agent's next step does not compute its
  whole history again. llama.cpp already did this. It is off with a repetition penalty and for models whose
  state cannot go back. Tested with a stand-in for `mlx_lm` only.
* **Mac app**: the dashboard is refreshed every 30 s instead of 5 s when only the menu bar icon shows. Timers
  have a tolerance, so that macOS can group them. Not compiled here.

## What behaves differently

* A menu that was closed for a while can show dashboard numbers up to 30 s old for the moment before its first
  refresh. Approvals and notifications do not wait for this.
* When nothing runs, the governor notices a Mac under load up to 30 s later. Nothing is there to be throttled then.
* Cancelling a fast reply can leave the last 40 ms of text off the screen; the saved conversation has it.
* An MLX worker keeps the memory of the last prompt for up to 60 s after a reply. The model's memory estimate
  already counts it.

## Tried and left out

* Skipping the database check at start: the largest part of the start time, but it is what finds a damaged file.
* Hiding tools that cannot work right now (computer control off, no linked account): some 4,000 characters less
  per step (estimate), but the agent could no longer tell the user what to turn on.
* Putting remembered facts after the conversation so that more of the prompt can be reused: answers may change.
* `panic = "abort"`: a smaller binary, but one failing request would end the core.

## To check on the Mac

```bash
scripts/verify.sh --real --app
python3 scripts/bench_core.py
```

* The Swift package builds and its tests pass (part of `verify.sh`).
* With an MLX model: a second question in the same conversation starts sooner than the first, and its answer
  still fits the conversation.
* Activity Monitor, Energy tab, with only the menu bar icon: fewer idle wakeups than before.
