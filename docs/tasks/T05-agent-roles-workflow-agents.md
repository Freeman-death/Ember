# T05 — Agent roles table and workflow agents

- **Milestone:** M2 Agents · **Depends on:** T03 · **Blocks:** T06, T07, T14
- **Size:** L

## Summary

Define agents as data: a **role** (architect, engineer, QA, reviewer, devops,
marketer…) has its own system prompt, model, tool allowlist, permissions,
budgets and evolve flag. An `agent` node in a workflow starts a **workflow
agent**: a fresh root thread running that role, which must finish by calling
a structured `complete_node` tool. This is distinct from in-thread subagents
(T06).

## Context (today)

- One global `SYSTEM_PROMPT` in `src/agent.rs`; one model selection in
  `settings.json`; tools are all-or-read-only (`all_tools` / `worker_tools`
  in `src/tools/`).
- `thread_scopes.role` exists but only distinguishes root vs worker.

## Scope

Roles schema + versioning, role resolution per thread (prompt, model, tools),
workflow agent lifecycle, structured completion, the "main agent" as a role.

## Design decisions

- **D1 — Roles are versioned rows.** Editing a role creates version N+1.
  Node runs record the role version used (T03 `node_runs.role_version`).
  Step mode "edit prompt and rerun" = create a new role version or a one-off
  `prompt_override` on the attempt (you choose; both are stored).
- **D2 — Workflow agent = new root thread, fresh context.** It does not see
  the main conversation. Its input is a rendered *brief*: node config
  `brief_template` + referenced outputs (paths to plan docs, issue text, test
  log tail). *Rationale:* context isolation, cost control, reproducibility.
- **D3 — Completion is a tool call, not prose.** Each workflow agent gets
  `complete_node { port, summary, outputs }` validated against the node's
  `output_schema` (JSON Schema). Ending the turn without calling it →
  runner sends one reminder message; second time → node `failed` with
  reason `no_completion`. *Rationale:* the workflow needs machine-readable
  results (e.g. the architect's task list for `foreach`).
- **D4 — Per-thread model resolution.** Extend `DynamicModelSource` to look up
  the thread's role → model (fallback chain: attempt override → role →
  global default). Infinity already resolves the model per round, so this is
  a lookup change, not a runtime change.
- **D5 — Tool allowlists per role, enforced twice.** Config-time (tool list
  given to the thread) and run-time gate in tool `execute` (as P1 already does
  for workers). Permissions: `fs: {read: globs, write: globs}`,
  `shell: none|allowlist|any`, `network: none|hosts`, `git_push: bool`,
  `approvals: ask|auto|deny` per tool class.
- **D6 — Approvals in unattended runs.** A workflow agent cannot prompt a TTY.
  Tool calls needing approval become `gate`-like approval requests delivered
  through channels (T12); the agent thread waits as persisted state
  (`sleep_until_event_or_input` pattern). Land [T20](T20-agent-safety.md)
  slices 1–2 with T05. Keep unattended auto-approval disabled until T20
  is complete. Only then may roles pre-authorize tool classes inside their
  worktree (`approvals.auto_in_worktree = true`), subject to T20 checks.
- **D7 — The main agent is a role too** (`main`): talks to you, can start runs
  (`run_start`), summarise plans, answer status; it never executes workflow
  nodes itself.

## Technical requirements

### Schema (migration 0005)

```sql
CREATE TABLE agent_roles (
  role TEXT NOT NULL, version INTEGER NOT NULL,
  status TEXT NOT NULL DEFAULT 'active',   -- active|archived
  description TEXT NOT NULL DEFAULT '',
  system_prompt TEXT NOT NULL,
  model TEXT NOT NULL, fallback_model TEXT,
  subagent_model TEXT,                      -- T06
  tools_json TEXT NOT NULL,                 -- allowlist of tool names
  permissions_json TEXT NOT NULL,
  budgets_json TEXT NOT NULL,               -- rounds, tokens, tool_calls, wall_clock, cost
  skills_json TEXT NOT NULL DEFAULT '[]',   -- skills pre-activated for this role
  evolve INTEGER NOT NULL DEFAULT 0,        -- T14
  created_at INTEGER NOT NULL,
  PRIMARY KEY (role, version)
);
ALTER TABLE thread_scopes ADD COLUMN agent_role TEXT;
ALTER TABLE thread_scopes ADD COLUMN agent_role_version INTEGER;
ALTER TABLE thread_scopes ADD COLUMN run_id TEXT;
ALTER TABLE thread_scopes ADD COLUMN node_key TEXT;
```

### Agent node config

```yaml
kind: agent
role: engineer
brief_template: |
  Implement task {{item.title}}. Spec: {{nodes.architect.output.tpr_path}}.
  If an issue is attached, fix it: {{nodes.qa.output.issue_url}}
output_schema: { type: object, required: [summary], properties: {...} }
ports: [ok, fail, blocked]
workspace: worktree            # T07
timeout_secs: 3600
```

### Seed roles

`main`, `architect` (writes MVP/PRD/TPR docs under `docs/plans/<run>/`, emits
task list), `engineer`, `qa` (writes/runs tests, files issues), `reviewer`,
`devops`. Prompts live in `assets/roles/*.md` and are imported on first run.

### CLI

`ember roles list|show|edit|import|export|diff <role> <v1> <v2>`.

## Implementation plan

1. Schema, model types, import of seed roles.
2. Role-aware prompt assembly (`assemble_prompt` takes role) and model
   resolution (D4).
3. Tool registry by name; per-role tool list + runtime permission gate.
4. `complete_node` tool + output schema validation (`jsonschema` crate).
5. `agent` node executor: create thread (via Infinity `launch` with
   fresh context), send brief, map completion → `node.completed` event.
6. Approval requests via events (stub channel until T12: CLI prompt from the
   daemon status).
7. Main-agent tools: `run_start`, `run_status`, `run_command`.

## Acceptance tests

- Two roles with different models: usage rows show the right model per
  thread.
- A role without `write` cannot write, even if the model calls the tool.
- Architect output with invalid schema → reminder, then `failed`.
- `foreach` over the architect's task list starts one engineer per task.
- Changing a role's prompt mid-run does not affect running node attempts;
  `rerun` picks the new version.

## Risks / open questions

- Infinity built-in tools (`spawn_thread` etc.) are injected for every thread;
  per role you may need `without_builtin_tools()` or filtering.
- Cost of fresh-context agents: briefs must reference files, not inline them.
