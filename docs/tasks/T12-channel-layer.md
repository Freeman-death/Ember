# T12 — Channel layer (outbox, inbound commands, identities)

- **Milestone:** M3 Channels · **Depends on:** T01, T03 · **Blocks:** T13
- **Size:** M

## Summary

One abstraction for talking to you, whatever app you're in: TUI, Telegram,
later WhatsApp/Slack/email. Workflows say "notify the owner" or "ask for
approval"; the channel layer delivers it reliably and turns your replies into
commands or chat messages for the main agent.

## Context (today)

The TUI is already a pure presentation layer fed by `UiEvent`s
(`src/tui/events.rs`). Ingress records Telegram updates but nothing reads
them; there is no outbound path.

## Design decisions

- **D1 — Outbox pattern.** Every outgoing message is a row first
  (`outbox`), delivered by a worker with retries and a dedup key. Crash-safe,
  auditable, same philosophy as the job ledger.
- **D2 — Semantic messages, adapter-specific rendering.** Workflows emit
  typed notifications (`progress`, `plan_review`, `approval_request`,
  `node_result`, `run_finished`, `error`, `question`); each adapter renders
  them (buttons on Telegram, overlay in TUI, plain text elsewhere).
- **D3 — Actions carry signed tokens.** Buttons/links include an action id
  bound to `(run_id, node_key, attempt, revision)`; a stale action (revision
  changed, already decided) is rejected with a friendly message. Mirrors P2's
  stale-approval rule.
- **D4 — Identity mapping.** Inbound messages are accepted only from
  registered identities (`channel_identities`); unknown senders are dropped
  and logged. Single-owner by default, roles (`owner`, `viewer`) ready for
  later.
- **D5 — Verbosity policy per run** (`quiet`: only questions/approvals/finish;
  `normal`: + node results; `verbose`: + progress). Progress messages are
  *edited in place* where the channel supports it (one live status message
  per run instead of spam).
- **D6 — One command grammar for all channels:** `/runs`, `/status [run]`,
  `/pause [run|all]`, `/resume`, `/continue [run]`, `/rerun <node>`,
  `/approve`, `/reject [reason]`, `/mode step|auto`, `/cancel`, `/evolve
  on|off`, `/new` (new chat with main agent). Free text → main agent thread
  for that identity.

## Technical requirements

```sql
CREATE TABLE channel_identities (
  channel TEXT NOT NULL, external_id TEXT NOT NULL,
  user_id TEXT NOT NULL, role TEXT NOT NULL DEFAULT 'owner',
  main_thread_id TEXT, created_at INTEGER NOT NULL,
  PRIMARY KEY (channel, external_id));
CREATE TABLE outbox (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  channel TEXT NOT NULL, recipient TEXT NOT NULL,
  kind TEXT NOT NULL, payload_json TEXT NOT NULL,
  dedup_key TEXT NOT NULL UNIQUE,
  run_id TEXT, live_message_ref TEXT,      -- for edit-in-place
  status TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
  last_error TEXT, created_at INTEGER NOT NULL, sent_at INTEGER);
CREATE TABLE channel_actions (
  action_id TEXT PRIMARY KEY, run_id TEXT, node_key TEXT, attempt INTEGER,
  revision_hash TEXT, kind TEXT NOT NULL, expires_at INTEGER,
  used_at INTEGER, used_by TEXT);
```

```rust
#[async_trait]
pub trait ChannelAdapter: Send + Sync {
    fn name(&self) -> &'static str;
    fn caps(&self) -> ChannelCaps;               // buttons, edit, markdown, max_len
    async fn send(&self, msg: &RenderedMessage) -> Result<SentRef>;
    async fn edit(&self, r: &SentRef, msg: &RenderedMessage) -> Result<()>;
}
```

Inbound: adapters normalize to `InboundMessage {channel, external_id, text,
action_id?}` → enqueue `user.message` / `user.command` events (T01).

## Implementation plan

1. Tables + outbox worker (retry/backoff, dead-letter → TUI/log).
2. Notification types + workflow `notify` executor + automatic notifications
   from runner transitions (based on verbosity).
3. Action tokens + gate integration (approval via channel).
4. Command parser + routing; free text to the identity's main thread.
5. TUI adapter (attached via control socket) as the reference adapter.

## Acceptance tests

- Outbox survives restart; a message is sent once even if the adapter
  crashes after sending (dedup key + adapter idempotency where supported).
- Stale approval button (revision changed) is rejected.
- Unknown sender ignored.
- `/pause` from any channel pauses the run (T01 semantics).
