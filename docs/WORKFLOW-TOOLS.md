# Workflow role capabilities

Workflow agents start with Infinity built-ins disabled. A seeded specialist
can report a result through `complete_node` even with an empty tool list.
Completion requires a nonempty summary, an object matching the node's output
schema and a port of `ok`, `fail` or a configured additional port. Ember uses
the jsonschema crate to validate nested outputs and disables its network and
file resolvers so definitions cannot use remote or local files for validation.
Use self-contained schemas without reference keywords and regular expressions
supported by the linear-time regex engine. Schemas are limited to 32 KiB and
512 JSON values. Outputs are limited to 64 KiB and 4096 values. Both have a
maximum depth of 32. Summaries are limited to 4096 bytes.

To grant workspace reads and owner-reviewed edits, set the following role
fields. The values below are shown before encoding each field as JSON.

```json
{
  "tools_json": ["read", "list", "search", "write", "edit"],
  "permissions_json": {
    "fs": {"read": ["docs/**", "README.md"], "write": ["docs/**"]},
    "approvals": {"write_local": "ask"}
  },
  "budgets_json": {"tool_calls": 20}
}
```

Use exact relative file names or a directory ending in `/**`. For list and
search, supply the permitted directory as the path. Whole-workspace grants
(`**` or `**/*`) include hidden files. Ember uses cap-fs-ext to open each
component without following symlinks from the pinned workspace directory.
It rejects multiply linked files. Other glob syntax grants nothing.
Edit also requires read access. The optional tool call budget includes
completion attempts, including rejected outputs.

All workflow writes require owner review, including retries and results
propagated through fan-out. File tool responses are delimited
as untrusted input. Shell, child creation, external actions and persistent
memory changes are unavailable to workflow roles. Writes and edits require
an exact-call approval from the owner. No unattended grants are supported.
This conservative policy does not infer clean provenance from model output.

## Tool classification

The catalog in `src/safety/registry.rs` generates tool identifiers, names
and metadata together. Each entry declares its capability class and
`produces_untrusted`. The class set is `read_local`, `write_local`,
`network`, `exec`, `external_action`, `secret_bearing` and `memory_write`.
An entry can produce untrusted data even when it reads a local file.
Classification grants no permission and does not enable unattended approval.

The registry accepts only tools implementing `Classified` with a catalog
identifier. It converts these to the agent core's tool list. A mismatched tool name is withheld. Workflow
wrappers inherit the wrapped identifier. Completion and thread coordination
are local protocol writes. When upgrading the agent core, compare its
injected built-ins with the six concrete constructors exercised by
`upstream_builtin_names_match_the_catalog`.

## Context trust

Ember records message provenance as `owner`, `workflow`, `local_tool` or
`external_untrusted` in the same transaction as each message. A read from a
local file can introduce hostile issue text. Tool results follow their
registered producer flag. Unknown results, child reports and older tool
histories with no provenance are treated as untrusted. OpenRouter receives
tool output in delimiters. These are a prompt hint only.

Taint persists across restarts and flows to children, including fresh
children. A separate workflow attempt can start clean when its template
uses only trusted literals and deterministically extracted numbers,
booleans, nulls or arrays of those values. Interpolated strings and
nonempty objects are untrusted. Reviewer threads also inherit the
snapshot's trust for its generation. Missing brief or snapshot provenance
fails closed.

In tainted contexts, shell and delayed execution, network access,
external actions, secret-bearing tools and durable memory writes need a
human decision for each exact call. The prompt includes the reason,
arguments, caller and call ID. An unattended or disconnected transport
denies the request, even under an allow policy. Explicit deny stays in
force. Shell commands are all considered network-capable. This control
does not add an operating-system network sandbox or grant additional tools
to workflow roles.
