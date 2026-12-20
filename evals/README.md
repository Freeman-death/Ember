# Offline workflow evaluation

From the checkout root, run `ember eval list` to validate the suite and print
task IDs. Run `ember eval run offline` to check all five workflows. During
development, use `cargo run --locked --bin ember -- eval run offline`.

The evaluator validates all manifests, workflow files and verifiers before
starting the first daemon. Each task uses the same Ember binary with scripted
mode enabled, its own temporary home, database, workspace and owner socket,
and no inherited credentials. Up to three tasks run concurrently. Each has a
30-second deadline. No agent, shell or live provider nodes are allowed.

A successful command prints a JSON array in suite order. The output includes
each task ID, run status and ordered node attempts with their ports. It omits
timestamps and generated IDs so repeat runs can be compared byte for byte.
A checksum error, timeout, unexpected run status or different node result
fails the command without printing partial results.

| Task | Expected observation |
| --- | --- |
| routing | Boolean input selects the true branch. |
| rework | The fourth failed review escalates after three rework edges. |
| budget | A zero cost allowance pauses the run before executing start. |
| pause | Pause and resume preserve the step hold, then start and finish each continue once. |
| gate | The unsupported gate fails closed and finish stays unvisited. |

## Fixture maintenance

The suite lives at `suites/offline.yaml`. Each ID selects a directory under
`tasks/` with a version 1 `task.yaml`. Keep the ID equal to the workflow
definition ID. Use version 1 of the workflow and one execution per task.
The pause fixture uses step mode. All other supplied fixtures use auto mode.
Review the behavior in `expected.md` and the exact status, node, attempt and
port values in `verify/expected.json` before updating the SHA-256 digests of
that file and `fixture/workflow.json` in the task manifest. Hashes cover the
exact bytes, including the last newline. Use regular files under 64 KiB.
Do not regenerate expected results from the system under test.

This tier measures deterministic workflow behavior. Live quality scores,
cost history and report comparisons are outside this slice.

## Offline safety fixtures

Run `cargo test --locked --lib --test t03_runner -- safety` for the
adversarial cases included in the default CI suite. They use temporary
databases, scripted providers and local approval channels. The cases cover
injected issue text, denied shell, push and memory writes, exact-call
review in the TUI, inherited child and snapshot taint, daemon restart and
clean extraction of a numeric issue field. These Rust fixtures exercise
the tool boundary directly because the manifest evaluator forbids tools
and agents.
