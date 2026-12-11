# T07 — Git worktree isolation per workflow agent

- **Milestone:** M2 Agents · **Depends on:** T05 · **Blocks:** T11
- **Size:** M

## Summary

Each workflow agent that changes code works in its own git worktree on its
own branch, so parallel engineers never step on each other, every attempt is
reviewable as a diff, and "the revision" is simply a commit SHA.

## Context (today)

Workspace is one directory (`EMBER_WORKSPACE`, default cwd), confined
symlink-aware in `src/tools/local.rs`. P2 snapshots copy directories.

## Design decisions

- **D1 — Use the `git` CLI via `std::process::Command`, not libgit2.**
  *Rationale:* worktree support and auth (SSH agent, credential helpers) just
  work; no C dependency; easy to debug by running the same command by hand.
- **D2 — Layout:** `<data-dir>/worktrees/<repo-id>/<run>/<node>-<branch>-a<attempt>`,
  branch `ember/<run-short>/<node>[-<item>]`. Base = run input `base_ref`
  (default `main`) or the previous node's output branch.
- **D3 — Workspace root = worktree** for that thread and its subagents
  (T06 scope rule applies).
- **D4 — Commit policy:** the agent commits through a `git_commit` tool
  (message required, author `Ember <role>`); `complete_node` fails if the
  worktree is dirty. Output: `{branch, commit, worktree}`.
- **D5 — Integration is a node, not magic.** A `merge` step (command node or
  GitHub PR via T11) brings branches together; conflicts route the `fail`
  port with the conflict list → back to an engineer.
- **D6 — Retention:** worktrees removed when the run ends (keep on failure for
  `N` days, `EMBER_WORKTREE_KEEP_DAYS`, default 7); branches kept until merged.

## Technical requirements

- `repos(repo_id, path, remote_url, default_branch)` table; run input
  references `repo_id`.
- `worktrees(run_id, node_key, branch_id, attempt, path, branch, base_ref,
  head_commit, status, created_at, removed_at)`.
- Native tools: `git_status`, `git_diff {stat|path}`, `git_commit`,
  `git_log {n}`, `git_push` (permission `git_push`). Outputs size-capped.
- Concurrency: `git worktree add` serialized per repo (mutex), since git
  locks `.git/worktrees`.
- Restart reconciliation: `git worktree prune` + table sync on daemon start.

## Implementation plan

1. Repo registry + `src/git.rs` wrapper with typed errors.
2. Worktree lifecycle in the agent executor (create before thread start,
   record, cleanup policy).
3. Git tools with permission checks.
4. Revision = commit SHA in T04 evidence binding.
5. Merge command template + conflict reporting.

## Acceptance tests

- Two parallel engineers edit the same file in different worktrees; both
  complete; merge node reports conflict and routes `fail`.
- Dirty worktree blocks `complete_node`.
- New commit after QA pass makes the release approval stale (T04).
- Crash mid-run → worktrees table matches `git worktree list` after restart.

## Risks / open questions

Large repos: worktrees are cheap, but `node_modules`/build caches are not —
allow per-repo `setup_command` and shared cache dirs.
