# Ember — Usage accounting (tokens + API calls)

Status: **implemented** on branch `ember-usage-persistence` (builder card
above). Capture deviations from the idealised same-transaction sketch are
recorded under "Capture points" below.

## Problem

Ember does not record provider token usage. `messages.message_json` holds
only `kind`/`content`; the provider layer discards the `usage` object
returned by OpenRouter. Consequences, observed in Hostwatch
(`ember-agent` card, fed by `scripts/hostwatch_push.py`):

- Token counter reads **0** although tokens are spent on every call.
- `api_calls` had to be proxied from stored message kinds
  (`assistant` + `tool_call` completed responses) because no per-call
  rows exist. Async `jobs` are tool executions, not model calls, and
  must not be conflated with API calls.

Hostwatch's other agents (Hermes profiles) report exact tokens because
Hermes records per-session/per-model usage in its `state.db`. Ember must
do the equivalent in its own store.

## Provider findings (builder records exact fields here)

From inspection of `src/provider/openrouter.rs` / `src/provider/mod.rs`
(builder, this branch):

- Ember's OpenRouter adapter is **streaming-only** — there is no
  non-streaming completion path to parse. The request body hard-codes
  `"stream": true` with `"stream_options": {"include_usage": true}`
  (`openrouter.rs`, `request_to_openai_body`), so usage arrives on the
  final streamed chunk. No request change was needed.
- The SSE parser previously read exactly `usage.prompt_tokens`,
  `usage.completion_tokens`, `usage.total_tokens`, and
  `usage.prompt_tokens_details.cached_tokens` into the upstream
  `Usage` struct, then discarded them for root threads (workers kept
  only `total_tokens` in `thread_scopes`).
- New `parse_usage_chunk` additionally reads, when present:
  `prompt_tokens_details.cache_write_tokens` (falling back to
  `cache_creation_tokens`), `completion_tokens_details.reasoning_tokens`,
  and `usage.cost` (falling back to `usage.total_cost`). Any field the
  provider does not report stays absent → stored NULL.
- The upstream `Usage`/`FinalResponse` types (infinity-provider-protocol
  0.2.0) have no slots for cache-write/reasoning/cost and only
  non-optional token fields, so the OpenRouter stream pushes the full
  parsed record (every field `Option`) into a provider-held
  `UsageExtraSink` before yielding `Final`; `CountingProvider` drains the
  entry for the call's model and queues the combined row. A matched sink
  entry is authoritative for ALL token fields — fields the provider did
  not report stay `None` → SQL NULL (the upstream `Usage` zeros are
  placeholders only). Only when no entry matches (provider reported usage
  solely via upstream `Usage`) are those values used. The sink is bounded
  (64 entries) and checkpointed per call: `CountingProvider` snapshots the
  push sequence at call start and only entries pushed during that call may
  pair with it; undrained leftovers from earlier calls are purged, never
  stolen by a later same-model call. Limitation: truly concurrent calls
  to the same model may still cross-pair fresh extras (global sums stay
  exact).
- If a stream never sends a usable `usage` object, the message is
  stored with **no** usage row (verified by fixture test).

## Schema (additive, migration-safe)

New table, created with `CREATE TABLE IF NOT EXISTS` in the existing
store init path (`src/store/mod.rs`), keyed to the message it belongs to:

```sql
CREATE TABLE IF NOT EXISTS message_usage (
    thread_id        TEXT NOT NULL,
    ord              INTEGER NOT NULL,
    model            TEXT,
    input_tokens     INTEGER,
    output_tokens    INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    reasoning_tokens INTEGER,
    cost_usd         REAL,
    created_at       REAL NOT NULL,
    PRIMARY KEY (thread_id, ord)
);
```

Rules:

- `created_at` = epoch seconds at persist time (messages have no timestamps;
  daily buckets need one).
- Any usage field the provider did not report stays **NULL**. Never
  estimate, never backfill historical rows. Aggregates `COALESCE(...,0)`.
- Existing DBs open unchanged; pre-feature messages simply have no rows.
- Persist in the **same transaction** as the assistant/tool_call message
  insert. A usage-write failure must not lose the message: if the
  transaction approach is impossible in some path, log-and-continue and
  record that decision here.

## Store API

- `record_usage(thread_id, ord, model, usage)` — called by the provider/
  agent boundary exactly once per completed model call.
- Aggregates (SQL sums, no corpus scans in Rust):
  - per-thread totals,
  - global totals,
  - per-model totals (model, calls, input, output, cache_read, cost),
  - per-day buckets (by `created_at`): distinct threads, calls, tokens.

## Capture points

- Non-streaming completion: parse `usage` from the response body.
  (Not applicable today — Ember has no non-streaming path; see Provider
  findings. A future non-streaming provider should reuse
  `parse_usage_chunk` on its response body.)
- Streaming completion: parse `usage` from the final chunk
  (`stream_options.include_usage`); if a provider streams without ever
  sending usage, store the message with **no** usage row.
- Workers/subagents: rows land against the child thread (their own
  `thread_id`), matching how messages already attribute.

Same-transaction mechanics (decision recorded per spec): at
`StreamChunk::Final` time the assistant message has not been flushed yet
(upstream buffers the turn and appends it afterwards via
`append_messages`), so the usage row's `ord` does not exist yet.
`CountingProvider` therefore queues the captured usage in an in-memory
per-thread FIFO on `Db` (`queue_pending_usage`, bounded at 64 entries per
thread — overflow drops the oldest with a warning); `append_messages`
peeks at the FIFO head (it does not pop) and `INSERT OR IGNORE`s the
`message_usage` row inside the **same transaction** as the
assistant/tool_call message insert. Entries are consumed from the queue
only after that transaction commits, so a failed append leaves them
queued and a retry pairs the same entries with the same messages. A
non-conflict usage-insert error is logged and skipped — the message
still commits (usage is best-effort accounting; messages are the record)
— and that entry is dropped so later pairings stay aligned. Queueing
cannot fail the stream. A completion that appends no message leaves its
entry queued for the next assistant row (totals unaffected); a process
exit in that window loses the entry together with the unflushed message.

## Hostwatch pusher (`scripts/hostwatch_push.py`)

- `tokens{input,output,cache_read,cache_write,reasoning}` ← global sums.
- `models[]` ← per-model sums (`sessions` = distinct threads per model,
  `api_calls` = usage rows, `cost` when reported). NULL-model rows are
  grouped under `''` so per-model sums reconcile with the globals.
- `api_calls` ← count of `message_usage` rows (exact). Transition rule:
  while the table is empty/absent, keep the message-kind proxy
  (`assistant` + `tool_call`); once rows exist, report rows only.
  Document the discontinuity in the pusher docstring.
- `tool_calls` stays the async `jobs` count (different concept).
- Only aggregates leave the machine; no content/args/results are read.

## Exit evidence

| # | Criterion | Evidence |
|---|---|---|
| T-U1 | Provider fixture with full usage (incl. cache/reasoning) → row persisted verbatim | Rust test, fixture response |
| T-U2 | Provider response without usage → message stored, no usage row, aggregates unaffected | Rust test |
| T-U3 | Pre-feature DB fixture opens; old rows intact; aggregates count only new rows | Rust migration test |
| T-U4 | Per-thread / per-model / per-day aggregates exact on fixture data | Rust tests |
| T-U5 | Streaming final-chunk usage captured; absent-usage stream stores message only | Rust tests over a loopback chunked-HTTP SSE server (real reqwest response path, payloads split mid-line), incl. end-to-end persisted row |
| T-U6 | Pusher `collect()` against fixture DB shows non-zero tokens + models populated, `api_calls` = usage rows | Recorded python run on the build card |

Gate: `./scripts/ci.sh` PASS (Docker fmt + clippy + tests). No live
provider calls in tests — fixtures only.

## Non-goals

- Estimating tokens from text length anywhere (store, pusher, docs).
- Backfilling usage for messages stored before this feature.
- Pricing tables or invented cost (store `cost_usd` only if the provider
  reports it; otherwise NULL → Hostwatch displays 0).
- Changing Hostwatch itself; Ember reports through the existing
  `/api/agents/report` ingest (`ember-agent` id).
- A CLI usage display (can follow later from the same aggregate API).

## References

- Hostwatch ingest contract: `deploy/collect-local.py` in
  hostwatch-projects (Mac Hermes pusher — same report schema).
- Current interim pusher: `scripts/hostwatch_push.py` (this repo).
- Provider layer: `src/provider/mod.rs`; store: `src/store/`;
  message kinds: `messages.kind ∈ {user, assistant, tool_call, tool_result}`.
