# T16 — Visual workflow editor (n8n-style)

- **Milestone:** M6 Editor · **Depends on:** T02, T03 (T12 for live view) · **Blocks:** —
- **Size:** L

## Summary

A browser-based editor served by the daemon: drag nodes, connect ports,
configure agent roles and briefs, validate and publish — writing directly to
the T02 tables. The same canvas shows live runs: node colours by status,
click a node to see its output/logs, and step-mode controls (Continue,
Rerun with edited prompt, Skip).

## Design decisions

- **D1 — Web UI, not TUI.** Graph editing needs a pointer and canvas; the TUI
  keeps a read-only `run graph` view (T03).
- **D2 — Served by the daemon, embedded in the binary.** Frontend built with
  Vite + React + React Flow (MIT), output embedded via `rust-embed`; served on
  `127.0.0.1` only by default. *Rationale:* single binary, no extra service.
- **D3 — Thin JSON API over the same functions the CLI uses** (no separate
  business logic): `/api/defs`, `/api/defs/:id/versions/:v` (GET/PUT draft),
  `/validate`, `/publish`, `/api/roles`, `/api/runs`, `/api/runs/:id`,
  `/api/runs/:id/commands`, SSE `/api/runs/:id/events` for live updates.
- **D4 — Auth:** local session token printed by `ember editor` (opens the
  browser with it); behind the VPS ingress it requires the ingress bearer
  token + an owner identity. No anonymous access ever.
- **D5 — Drafts autosave; publish is explicit** (T02 versioning). Validation
  errors are shown on the offending node/edge.
- **D6 — Node forms are generated from per-kind JSON Schemas** exported by
  the Rust structs (`schemars`), so adding a node kind in Rust automatically
  gives it an editor form.

## Technical requirements

- Rust: `axum` (or reuse the T01 HTTP stack), `schemars`, `rust-embed`.
- Frontend: `web/` workspace; build artefact committed or built in
  `scripts/ci.sh`; no runtime CDN.
- Canvas features v1: add/delete/move nodes, connect ports, edge guard config
  (max traversals, on_exhausted), node config side panel, role picker with
  "open role" editor (prompt, model, tools, evolve), validate, publish,
  import/export YAML, run-from-editor (choose mode auto/step), live run
  overlay, node attempt history and diff of prompts between attempts.
- Positions stored in `workflow_nodes.pos_x/pos_y`.

## Implementation plan

1. API layer + schemas export.
2. Read-only viewer of definitions and live runs (fast win for debugging).
3. Editing + validation + publish.
4. Role editor.
5. Step-mode controls and prompt-edit-and-rerun from the canvas.

## Acceptance tests

- Create the `feature-dev` workflow entirely in the UI, export YAML, and it
  equals the seeded one semantically.
- Live run: node colours update within 1 s of events.
- Invalid graph cannot be published; the error highlights the node.
- API rejects requests without a session token.

## Risks / open questions

Frontend adds a JS toolchain to a Rust repo; keep it isolated in `web/` and
optional behind a cargo feature `editor`.
