# Workflow definitions

Workflow definitions are versioned graphs stored in Ember's database. The
existing stage-based `ember workflow` commands remain available.

```sh
ember workflow defs list
ember workflow defs import pilot.yaml
ember workflow defs show pilot 2
ember workflow defs validate pilot 2
ember workflow defs publish pilot 2
ember workflow defs export pilot 2 --format yaml > pilot.yaml
ember workflow defs archive pilot 2
```

`list` reports the ID, version, status, and checksum of each stored version.
`show` returns a JSON object with the status, checksum, and canonical JSON
definition in `document`. `export` writes only the definition to standard output and defaults
to canonical JSON. `import` reads a file or standard input (`-`). It uses YAML
for `.yaml` and `.yml` files and JSON otherwise. Pass `--format json` or
`--format yaml` after the input argument to set the format explicitly.

A document supplies the definition ID, name, description, positive version,
settings, nodes, and edges. The input schema is optional. The same version
number is retained when importing, and new versions start as drafts. Publishing
validates the stored graph and records its checksum. Archiving preserves the
published graph and checksum. Agent role names are rejected until Ember has a
role catalog.

When a daemon is listening on the configured control socket, definition
commands use its database. Run the CLI and daemon with the same data directory
and socket configuration. The CLI reads the import file locally and sends its
contents. Imports are limited to 48 KiB, and daemon requests must also fit the
64 KiB control frame after encoding. Commands can use the local database when
the daemon is stopped. Offline commands take the instance lock before opening
the database.

The [T02 card](tasks/T02-workflow-definitions-tables.md) describes node
configurations, edge fields, validation rules, and canonical JSON.


## Legacy definitions

On a fresh database or upgrade, Ember adds `legacy-app` and
`legacy-service` as published version 1 definitions with canonical
checksums. An existing definition with either ID keeps its name,
description, and versions.

The app graph follows `design → build → test → review → approve →
staging_deploy`. The service graph follows `brief → build → test →
review → approve → private_preview`. Each stage is an approval gate.
Approval proceeds to the next stage or the success terminal, and
rejection leads to the failure terminal. These definitions describe
the stage order for the graph runner. The existing stage-based commands
still use the legacy templates.
