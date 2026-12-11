# T04 — Port P2 gates/evidence

Status: **not started** (card placeholder; scope recorded here for T00b A3
so the workflow-runner work does not lose the requirement). Nothing in this
card is implemented by T00.

## Goal

Port the P2 gate/evidence model (test evidence, independent review,
revision-bound approval, bounded rework, staging-only promotion) from the
in-repo workflow engine into the general workflow runner.

## Technical requirements

* A run's artifacts stay immutable per revision: evidence and approvals
  bind the exact revision hash, and a changed tree invalidates them.
* Test/review evidence is accepted only in the stages P2 defines, and no
  evidence is accepted after a terminal state.
* Every test command is bounded: timeouts kill the whole process group and
  record failed evidence rather than blocking the run.
* Workflow command nodes take a per-workflow `env_allow` list, merged with
  the global `EMBER_SHELL_ENV_ALLOW` allowlist, and the union is what the
  command inherits (see `SECURITY.md`, "Child-process environment
  allowlist").

## Definition of done

Unspecified until the card is picked up; T01–T17 sequencing applies.
