# Ember web client — offline design preview

Open `index.html` directly in a modern browser. On macOS, from the repository
root, run `open web/preview/index.html`. No build, daemon, or server is needed.
The single file is a snapshot of the reviewed prototype, not a live client.
The [T16 editor](../../docs/tasks/T16-visual-workflow-editor.md) remains separate.

- Select **Review request** to inspect the sample run. Denying stops the
  simulation. Approving advances only that simulated decision.
- Select **New workflow** to build a draft. Description matching uses local
  keywords and templates, not a provider. Select a step to edit it, then
  **Simulate** to try automatic or step-by-step progression.
- In **Connections**, switch between two independent sets of sample data.
  The loopback address and SSH forwarding command are illustrations only.
  Do not enter credentials or run the illustrated command to use the preview.
- In **Settings**, change per-workspace preferences, model and run defaults,
  or simulated approval policy. Reloading resets all edits, runs and snapshots.

The page does not authenticate, start SSH, invoke tools, contact GitHub, or
read or write Ember's database. Publish saves an in-memory snapshot only.
Export explicitly downloads a prototype JSON file, which can contain prompts
and other entered text. Use sample data only. The import/export format and
validation rules are **not** the production workflow schema or safety gates.

## Browser smoke test

Run `python3 web/preview/check.py` from the repository root. Requires Python 3
and a recent Chrome or Chromium. Set `CHROME` to the browser executable if it
is not automatically found. The test appends `check.js` to a temporary copy,
uses a fresh browser profile and checks simulated connection isolation, run
controls, approvals and invalid drafts. It does not modify the preview.
