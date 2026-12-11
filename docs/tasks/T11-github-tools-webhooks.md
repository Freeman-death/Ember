# T11 — GitHub tools and webhooks

- **Milestone:** M4 Tools · **Depends on:** T03, T07 · **Blocks:** —
- **Size:** M

## Summary

Native GitHub integration so the QA → engineer loop works through real
issues and PRs: QA files an issue with the failing test log, the engineer
node is triggered with that issue, fixes, pushes, and links the commit;
webhooks (issue closed, PR merged, review submitted) become workflow events.

## Context (today)

No GitHub code. The repo uses `gh` only in release scripts. Ingress has a
generic authenticated callback route (`src/ingress.rs`), merged into the
daemon by T01.

## Design decisions

- **D1 — REST API via `reqwest` with a fine-grained token,** not the `gh`
  CLI. *Rationale:* daemon on a VPS may not have `gh`; typed responses;
  precise rate-limit handling. Token stored like the OpenRouter key
  (`EMBER_GITHUB_TOKEN` / env file), never logged.
- **D2 — Idempotent issue creation.** Each issue body contains a hidden
  marker `<!-- ember:run=<id> node=<key> attempt=<n> -->`; before creating,
  search open issues with label `ember` for that marker. Retries never
  duplicate issues.
- **D3 — Logs go as attachments-by-reference.** Issue body includes the
  failing test names, the last 50 log lines and a path/artifact link; full
  log stays in Ember (or is uploaded as a gist if `upload_logs = true`).
- **D4 — Webhooks are events.** `POST /v1/github/webhook` verified with
  `X-Hub-Signature-256` HMAC; mapped to `webhook.github.<event>` with dedup
  key `X-GitHub-Delivery`. Workflow `gate` nodes can wait on them
  (e.g. "PR approved by a human").
- **D5 — Polling fallback** for local setups without public ingress:
  `github.poll_interval` checks watched PRs/issues.

## Technical requirements

- Tools: `gh_issue_create {repo, title, body, labels[]}`,
  `gh_issue_get {repo, number}` (body + last N comments, capped),
  `gh_issue_comment`, `gh_issue_close {reason}`,
  `gh_pr_create {repo, head, base, title, body, draft}`,
  `gh_pr_status {repo, number}` (mergeable, checks, reviews summary),
  `gh_pr_merge {method}` (approval-gated), `gh_checks_logs {repo, ref}`
  (failed job log tail only).
- `github_repos(repo_id, owner, name, webhook_secret_ref, default_labels)`.
- Rate limiting: respect `X-RateLimit-Remaining`; back off via event retry.
- Permission `github: {issues: rw, prs: rw, merge: false}` per role.

## Implementation plan

1. Client module + auth + rate limit handling.
2. Issue/PR tools with marker-based idempotency.
3. Webhook route + signature verification + event mapping.
4. Seed `feature-dev` workflow update: `qa.fail → gh_issue_create (command
   node) → engineer (brief includes issue) → qa`.
5. Polling fallback.

## Acceptance tests

- Mock GitHub server (`wiremock`-style local HTTP): retrying issue creation
  three times yields one issue.
- Invalid webhook signature → 401, no event.
- Duplicate delivery id → one event.
- End-to-end with mocks: QA fail → issue → engineer receives issue text →
  QA pass → issue closed with commit reference.
