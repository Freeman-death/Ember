# T13 — Telegram two-way adapter

- **Milestone:** M3 Channels · **Depends on:** T12 · **Blocks:** —
- **Size:** S–M

## Summary

Full Telegram support: receive messages and button presses, send progress,
plan summaries with Confirm/Change buttons, approval requests, results, and a
live-updating status message per run.

## Context (today)

`POST /v1/telegram/webhook` exists with secret-header auth and dedup by
`update_id` (`src/ingress.rs:336`), but holds no bot token and never sends.

## Design decisions

- **D1 — Both webhook and long polling.** Webhook when the daemon has public
  HTTPS ingress (VPS); long polling (`getUpdates` with `offset`) for local
  machines. Offset persisted in `daemon_state` so restarts don't replay.
- **D2 — Bot API via `reqwest`, no Telegram SDK.** Small surface:
  `sendMessage`, `editMessageText`, `answerCallbackQuery`, `sendDocument`.
- **D3 — Inline keyboards for actions** (`callback_data` = action id from T12,
  ≤ 64 bytes).
- **D4 — Long content as files.** Plans (MVP/PRD/TPR) over the message limit
  are sent as a short summary + `.md` documents.
- **D5 — Rate limits:** per-chat send queue (≈1 msg/s), global ≈25 msg/s;
  429 `retry_after` honoured via outbox retry.
- **D6 — Allowlisted chat ids only** (T12 identities). `/start` from an
  unknown chat prints its chat id to the daemon log for registration, nothing
  else.

## Technical requirements

- Config: `EMBER_TELEGRAM_BOT_TOKEN`, `EMBER_TELEGRAM_WEBHOOK_SECRET`
  (≥ 16 chars, existing), `EMBER_TELEGRAM_MODE=webhook|polling`.
- CLI: `ember channels telegram setup` (setWebhook or start polling, verify
  with `getMe`), `ember channels link telegram <chat_id>`.
- MarkdownV2 escaping helper; fallback to plain text on parse errors.
- Message templates: plan review ("3 docs, 7 tasks, est. cost $X —
  [Confirm] [Request changes]"), node result, approval, run finished,
  error with [Retry] [Pause] [Open logs].

## Implementation plan

1. Client + polling loop + offset persistence.
2. Webhook path switched from "record only" to "enqueue inbound event".
3. Renderer for T12 message kinds + keyboards + edit-in-place.
4. Setup/link CLI + docs.

## Acceptance tests

- Mock Bot API: an approval button press resolves the gate exactly once
  (double press → "already decided").
- Polling restart does not re-deliver processed updates.
- 429 response delays and retries without losing the message.
- Plan over 4096 chars delivered as summary + document.
