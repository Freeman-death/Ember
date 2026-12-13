# T02 — Workflow definitions as database tables

- **Milestone:** M1 Core · **Depends on:** T01 · **Blocks:** T03, T04, T16
- **Size:** M

## Summary

Replace hardcoded stage templates with workflow *graphs* stored in SQLite:
nodes, edges and versioned definitions. Any workflow (coding, marketing,
security, ops) is data. The future editor (T16) and the runner (T03) read and
write the same tables.

## Context (today)

- `src/workflow.rs:64` `stage_template(kind)` hardcodes `app` and `service`
  as linear lists; `TEMPLATE_VERSION = 1`.
- `workflow_runs` / `workflow_stages` assume linear stages
  (`current_stage TEXT`).

## Scope

Definition schema, versioning, validation, import/export (YAML/JSON), CLI,
seed definitions for the two old templates.

## Out of scope

Execution (T03), node behaviours (T03/T04), editor UI (T16).

## Design decisions

- **D1 — Graph, not list.** Nodes + directed edges with *ports*. A node's
  result picks an outgoing port (`ok`, `fail`, or custom like `approved`,
  `rejected`). Edges connect `(from_node, port) → to_node`.
- **D2 — Immutable published versions.** A definition has drafts and
  published versions. Runs pin `(def_id, version)`. Editing a published
  workflow creates a new draft version. *Rationale:* a running workflow never
  changes under you; T16 can edit safely.
- **D3 — Node config is JSON validated by kind.** Columns stay generic;
  each node kind has a Rust struct with `serde` + validation. Unknown kinds are
  rejected at publish time, not at run time.
- **D4 — Cycles allowed only with a guard.** Rework loops (QA fail → engineer)
  are real cycles. Every edge that closes a cycle must have
  `max_traversals` (default from `EMBER_WORKFLOW_MAX_REWORK_ATTEMPTS`, 3) and
  an `on_exhausted` target (default: an `escalate` end). Validation enforces
  this.
- **D5 — Data passing by reference.** Nodes publish outputs as JSON
  (`node_runs.output_json`, T03). Node configs reference them with a minimal
  template syntax `{{nodes.<key>.output.<path>}}`, `{{run.input.<path>}}`.
  No scripting language. *Rationale:* predictable, renderable in the editor.
- **D6 — Files are the interchange format.** `ember workflow import x.yaml` /
  `export` so definitions can live in git and be reviewed; DB stays the
  source of truth at run time.

## Technical requirements

### Schema (migrations 0005 and 0006)

Migration 0005 adds versioned workflow definitions, nodes, and edges.
Migration 0006 rebuilds the edges table for both T02 preview schemas.
See [the preview database upgrade steps](../../src/migrations/README.md#upgrading-a-t02-preview-database-pr-39-issue-41)
for the supported checksums and backup-first recovery instructions.

```sql
CREATE TABLE workflow_defs (
  def_id      TEXT PRIMARY KEY,      -- slug, e.g. "feature-dev"
  name        TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  created_at  INTEGER NOT NULL
);
CREATE TABLE workflow_def_versions (
  def_id      TEXT NOT NULL,
  version     INTEGER NOT NULL,
  status      TEXT NOT NULL,          -- draft|published|archived
  input_schema_json TEXT,             -- JSON Schema for run inputs
  settings_json TEXT NOT NULL DEFAULT '{}', -- default mode, notify policy, budgets
  created_at  INTEGER NOT NULL,
  published_at INTEGER,
  checksum    TEXT,                   -- hash of canonical graph, set on publish
  PRIMARY KEY (def_id, version)
);
CREATE TABLE workflow_nodes (
  def_id TEXT NOT NULL, version INTEGER NOT NULL,
  node_key TEXT NOT NULL,             -- stable id, e.g. "architect"
  kind TEXT NOT NULL,
  label TEXT NOT NULL DEFAULT '',
  config_json TEXT NOT NULL DEFAULT '{}',
  break_before INTEGER NOT NULL DEFAULT 0,  -- step-mode breakpoint (T03)
  pos_x REAL, pos_y REAL,             -- editor layout (T16)
  PRIMARY KEY (def_id, version, node_key)
);
CREATE TABLE workflow_edges (
  def_id TEXT NOT NULL, version INTEGER NOT NULL,
  edge_id TEXT NOT NULL,
  from_node TEXT NOT NULL, from_port TEXT NOT NULL DEFAULT 'ok',
  to_node TEXT NOT NULL,
  max_traversals INTEGER,             -- required on cycle-closing edges
  on_exhausted TEXT,                  -- node_key to go to when exhausted
  PRIMARY KEY (def_id, version, edge_id)
);
```

### Node kinds (v1)

| kind | purpose | ports |
|---|---|---|
| `start` | entry; validates run input | `ok` |
| `agent` | run a workflow agent with a role (T05) | `ok`, `fail`, custom |
| `command` | run a shell/native tool command, record evidence (T04) | `ok`, `fail` |
| `gate` | wait for human approval / confirmation (channels T12) | `approved`, `rejected` |
| `condition` | branch on an expression over outputs (`==`, `!=`, `in`, `exists`) | `true`, `false` |
| `split` | fan out to N branches in parallel | each edge |
| `foreach` | fan out over a list in outputs (e.g. tasks from a plan) | `item`, `done` |
| `join` | wait for `all` / `any` / `n` inbound branches | `ok`, `fail` |
| `notify` | send a message through channels (T12) | `ok` |
| `end` | terminal: `succeeded`, `failed` or `escalated` | — |

### Node configuration (v1)

Each node uses a JSON object in `config_json`. The typed definition model
rejects missing required fields, unknown fields, and incorrect field types
with an error identifying the node. Optional fields are marked below.

| kind | config fields |
|---|---|
| `start`, `split` | empty object |
| `agent` | role name `role`, optional `brief_template`, `output_schema`, positive `timeout_secs` and custom port list `ports` |
| `command` | command text `command` |
| `gate` | approval message `prompt` |
| `condition` | object `expression` with `op` and template reference `left`. Operators `==` and `!=` take a JSON `right` value, `in` takes a `right` array, and `exists` takes only `left` |
| `foreach` | list template reference `items` |
| `join` | object `wait_for` with `mode` of `all`, `any` or `n`. Mode `n` requires a positive integer `count` |
| `notify` | message template `message` |
| `end` | `outcome` of `succeeded`, `failed` or `escalated` |

### Canonical JSON and checksum

Canonical definitions encode the definition ID, name, description, version,
input schema when present, settings, nodes, and edges in compact UTF-8 JSON
with one trailing LF. An omitted input schema field represents an absent
schema. Each node's `kind` and `config` are sibling fields. Lifecycle
metadata (timestamps, status, and the stored checksum) is excluded.

Object keys are sorted recursively by their string ordering. The node and
edge arrays are sorted by node key and edge ID respectively. All other
arrays preserve their order. Duplicate node keys, duplicate edge IDs,
a mismatched definition ID, and non-finite editor coordinates are errors.
Workflow definition JSON reads preserve floating-point round-trip
precision and reject duplicate JSON object keys. Zero editor coordinates
encode as `0.0` so a SQLite REAL readback preserves the canonical bytes.
The checksum is lowercase hexadecimal SHA-256 of the canonical bytes,
including the trailing LF.

### Validation rules

A definition has exactly one `start`, at least one terminal `end`, unique
node keys and edge IDs, and known endpoints. Every node must be reachable
from `start` through ordinary or exhaustion routes.

Port names are case-sensitive. Nodes with named ports must provide a route
for each built-in or declared custom port, or a single fallback edge whose
`from_port` is `default`. An explicit route takes precedence over the
fallback. A fallback is invalid when every port already has an explicit
route. `split` uses all outgoing edges as branches and requires at least
one nonblank branch port. It has no fallback. `join` needs at least two
ordinary inbound branches and its `n` cannot exceed their count. Multiple
edges from a single predecessor count as one branch unless that
predecessor is a `split`.

A guarded edge supplies a positive `max_traversals` and a known
`on_exhausted` node. To prove the graph has no unbounded cycle, the
validator removes guarded ordinary routes and checks the remaining graph,
including every exhaustion route, for cycles. The validator uses the
limits supplied by the definition and does not read the environment.

Text templates may interpolate `{{run.input.<path>}}` and
`{{nodes.<key>.output.<path>}}`. Path segments use letters, digits,
underscores or hyphens. A condition's left operand and a foreach list
require a single reference. Node output sources must be strict
predecessors on ordinary and exhaustion routes after dropping the
guarded ordinary routes that participate in cycles. Condition right
operands and output schemas are literal JSON. Foreach `item` scope belongs
to the executor and agent cards (T03/T05). Agent roles are resolved through
the caller's role catalog at publication.

### Version lifecycle

Creation writes the definition and draft version 1 together. An edit
replaces the content of a draft in place. Editing a published version
creates a draft one greater than the definition's highest version and
leaves the published version unchanged. Editorial fields in a workflow
definition's graph are part of the version. The shared definition ID,
name, and description are set at creation because they contribute to
each version's checksum.

Draft writes check that node configurations can be read back without
changing their content. Graphs may remain incomplete while in draft.

Publication validates the stored draft against a preloaded set of
available roles, computes its canonical checksum, and records that
checksum with the publication time. Archiving changes a published
version's status while preserving those values and its content.
Archived versions cannot be edited or published. Each operation uses
one SQLite write transaction, so failed writes leave the prior state
intact and concurrent editors get distinct new version numbers.

### Legacy seeds (migration 0008)

Migration 0008 adds `legacy-app` and `legacy-service` as published
version 1 definitions with canonical checksums. Their approval routes
follow the exact stage keys and order from `stage_template()`. Each
rejection routes to a failed end. Existing definitions with either ID
are preserved, regardless of their versions. See
[Workflow definitions](../WORKFLOWS.md#legacy-definitions).

### CLI

`ember workflow defs list|show|import|export|validate|publish|archive`.

## Implementation plan

1. Migration + `src/workflow/def.rs` model types, kind enum, config structs.
2. Canonical serialization + checksum (sorted keys) for publish.
3. Validator (graph algorithms: reachability, Tarjan SCC for cycle detection).
4. YAML/JSON import/export (`serde-saphyr` for the YAML adapter).
5. Seed: convert `app` and `service` to definitions (`feature-dev` is a new
   richer seed: start → architect → gate(plan confirm) → foreach(tasks) →
   engineer → qa → join → review → gate(release) → end).
6. CLI + docs (`docs/WORKFLOWS.md` with the YAML format).
7. Keep `stage_template()` operational until T04 removes it.

## Acceptance tests

- Import → export round-trip is byte-stable.
- Publishing an invalid graph (unreachable node, unguarded cycle, missing
  role) fails with a precise message naming the node/edge.
- Editing a published version creates version N+1 draft; v N is unchanged.
- Seed `app` definition validates and matches the old stage order.

## Risks / open questions

- Template syntax must stay tiny; resist adding expressions until a real
  workflow needs them.
- `foreach` over a model-produced list needs a schema for that list (T05:
  structured outputs).
