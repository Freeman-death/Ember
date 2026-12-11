# T08 — Native DevOps tools (SSH, logs, Docker)

- **Milestone:** M4 Tools · **Depends on:** T01 · **Blocks:** —
- **Size:** M

## Summary

Typed Rust tools for the operations DevOps agents repeat constantly: run a
command on a host, tail/grep logs, inspect and manage containers. Each tool
returns *bounded, pre-filtered* output, so the agent stops spending tokens
writing ad-hoc shell pipelines and reading megabytes of logs.

## Context (today)

Only generic `shell` (approval-gated, workspace-confined, secret env vars
stripped, process-group kill on timeout) in `src/tools/local.rs`.

## Design decisions

- **D1 — Use the system `ssh` binary with ControlMaster multiplexing**
  (`-o ControlMaster=auto -o ControlPersist=10m -o ControlPath=...`) rather
  than a Rust SSH crate. *Rationale:* honours `~/.ssh/config`, agents, jump
  hosts and known_hosts; connection reuse makes repeated calls fast.
- **D2 — Hosts are registered, not free-form.** Tools take a host *alias*
  from a `hosts` table; no raw `user@ip` from the model.
- **D3 — Policy per host:** `read_only_commands` allowlist (auto-approved:
  `docker ps`, `journalctl`, `df`, `free`, `systemctl status`…), everything
  else goes through approvals (channel approval in unattended runs).
- **D4 — Output shaping is the main feature.** Every tool supports
  `max_lines` (default 80), `grep` (regex), `since`, `level` and returns
  `{lines, truncated, total_lines, saved_to}` — full output saved to
  `<data-dir>/tool-output/<id>.log` so the agent can page through
  (`output_page {id, offset}`) only when needed.
- **D5 — Docker via CLI over SSH or locally,** not the Docker API socket, for
  the same auth reasons; JSON format flags (`--format '{{json .}}'`) parsed
  into compact tables.

## Technical requirements

- `hosts(alias PK, ssh_target, description, read_only_commands_json,
  policy_json, created_at)`; CLI `ember hosts add|list|test|remove`.
- Tools: `ssh_exec {host, command, timeout, max_lines, grep}`,
  `logs_tail {host, source: journal|file|docker, target, since, grep,
  level, max_lines}`, `docker_ps {host, filter}`,
  `docker_logs {host, container, since, grep, max_lines}`,
  `docker_inspect {host, container, fields[]}`,
  `docker_run|stop|restart|compose_up {host, ...}` (approval-gated),
  `system_health {host}` (one call: uptime, load, disk, memory, failing
  units, unhealthy containers), `output_page {id, offset, max_lines}`.
- Secrets: never place tokens in command args; env passthrough via an
  explicit per-host `env_allowlist`.
- All calls audit-logged like approvals (`approvals.log` format).

## Implementation plan

1. `src/tools/ssh.rs` with ControlMaster wrapper, timeouts, exit codes.
2. Output shaper module (truncate, grep, dedupe repeated lines, save full).
3. Hosts table + CLI + `hosts test`.
4. Logs + Docker tools; `system_health` composite.
5. Role `devops` seed uses these tools; generic `shell` removed from its
   allowlist by default.

## Acceptance tests

- Local `sshd` in a test container: `ssh_exec` returns exit code + capped
  output; second call reuses the master connection (timing assertion loose).
- `logs_tail` with `grep` returns only matching lines and the correct
  `total_lines`.
- Non-allowlisted command → approval request; denied → no execution.
- Unknown host alias → error, no ssh spawned.

## Risks / open questions

Windows hosts are out of scope. Kubernetes tools can follow the same pattern
later (`kubectl` wrapper).
