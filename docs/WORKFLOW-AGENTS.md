# Workflow agents

Use `ember roles list` to see active versions. Inspect a historical role with
`ember roles show engineer 1`. To edit a role, export its current record, change
the intended fields, and submit the record with its original version.

```sh
ember roles export engineer > engineer.json
ember roles edit engineer engineer.json
ember roles diff engineer 1 2
```

An edit archives the previous revision. A stale edit fails. To add a new role
use `ember roles import FILE` with a new name, active status and version 1.
The tools, permissions, budgets and skills fields ending in `_json` hold JSON
strings. See [workflow capabilities](WORKFLOW-TOOLS.md) before granting access.

The main conversation can request `run_start`, `run_status` and `run_command`.
The latter supports pause, resume, continue and cancel. Mutations require
the existing bound approval path. The daemon owns all workflow execution.
Published agent nodes require an active specialist. Each attempt pins its
role and runs in a fresh root without the main conversation. A rerun resolves
the current version unless the operator supplies `--role-version`.
Use `ember run rerun ID NODE --model MODEL` to override the role model for one
attempt. Explicit unknown models fail. An unset model uses the global selection.

An agent must call `complete_node` with a port, summary and outputs. Invalid
arguments produce a tool error. Ending a turn without a valid result prompts
one reminder. A second such turn fails the attempt. An interrupted in-flight
attempt fails on recovery so that a write cannot be replayed automatically.

## Review a pending file operation

Run `ember run approvals` against the owner socket. Inspect the thread, run,
tool and exact arguments before using `ember run decide REQUEST_ID allow` or
`ember run decide REQUEST_ID deny`. Decisions apply once to the displayed call.
Requests time out after five minutes or the attempt deadline, whichever comes
first. A cancelled attempt loses access. No workflow tool prompts a terminal.
The database stores the arguments for audit, including file contents.
Keep the data directory private. Calls whose approval summary exceeds 4096
bytes are denied.

The daemon admits up to four agent attempts concurrently. Briefs are limited
to 64 KiB. The default timeout is 3600 seconds and the role's wall_clock
budget can shorten it. The deadline includes queue time.
