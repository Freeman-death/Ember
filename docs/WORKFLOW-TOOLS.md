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

All workflow briefs are treated as potentially tainted, including retries
and results propagated through fan-out. File tool responses are delimited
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
