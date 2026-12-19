# Ember v0.3.0 release register

Development and [#133](https://github.com/Freeman-death/Ember/pull/133) advanced from 25a6d16 to ffa41db. The [verification report](../releases/v0.3.0-review.md) distinguishes results on that tree from open release conditions. [#136](https://github.com/Freeman-death/Ember/issues/136) and [#31](https://github.com/Freeman-death/Ember/issues/31) remain open. Blocker flags describe the original audit scope.

Issue | Title | Severity | Priority | Blocks | PR | Head | Verification | Dependency and acceptance condition
---|---|---|---|---|---|---|---|---
[#137](https://github.com/Freeman-death/Ember/issues/137)|Require a recorded approval before an explicitly allowed mutation proceeds|Medium|P0|Yes|[#169](https://github.com/Freeman-death/Ember/pull/169), [#185](https://github.com/Freeman-death/Ember/pull/185)|5bea1e1f91, ec850b7173|Merged, diagnostics and consumption tested|Recorded policy · Every mutating approval must be accounted for. When recording fails, stop before the action and communicate a sanitized failure.
[#138](https://github.com/Freeman-death/Ember/issues/138)|Diagnose missing TurnFinished after a live daemon profile switch under stress|High|P0|Yes|[#170](https://github.com/Freeman-death/Ember/pull/170)|36d9dd6b3c|Collector merged, cause unresolved|None · A profile switch must preserve the conversation, refresh context and deliver one terminal outcome for each accepted turn.
[#142](https://github.com/Freeman-death/Ember/issues/142)|Keep offline coverage output outside the evaluator fixture|Medium|P0|Yes|[#135](https://github.com/Freeman-death/Ember/pull/135)|452fe81e46|Merged and exercised on ffa41db|Review of #135 · The rejected evaluation leaves the fixture empty under normal and instrumented execution.
[#146](https://github.com/Freeman-death/Ember/issues/146)|Establish a reproducible storage benchmark baseline before optimization|Medium|P0|Yes|—|25a6d16|Under investigation|Controlled measurement environment and reviewed harness · Ten fresh samples after discarded warmup for every metric, with coefficient of variation at most 10% and a repeatable baseline on both filesystems.
[#139](https://github.com/Freeman-death/Ember/issues/139)|Start the daemon drain budget when shutdown is requested|Medium|P1|Yes|[#173](https://github.com/Freeman-death/Ember/pull/173)|532f3c8bd7|Late signals passed, 8/8 unwanted startup claims|None · Give an in-flight handler the configured interval measured from the first shutdown request. Stop new claims immediately.
[#140](https://github.com/Freeman-death/Ember/issues/140)|Surface failed dispatcher transitions separately from superseded claims|Medium|P1|Yes|[#183](https://github.com/Freeman-death/Ember/pull/183), [#189](https://github.com/Freeman-death/Ember/pull/189)|95ee01e394, 2ca159dd49|Merged and exercised on ffa41db|None · A storage failure must be observable and distinguishable from a stale update. Document consistent retry or termination policy for both loops.
[#141](https://github.com/Freeman-death/Ember/issues/141)|Distinguish a dropped engine shutdown reply from an acknowledgement|Medium|P1|No|[#172](https://github.com/Freeman-death/Ember/pull/172)|64c8f53478|Merged and exercised on ffa41db|None · Only a delivered response counts as acknowledged. Closed channels, send failures and timeouts should be distinguishable for operators.
[#143](https://github.com/Freeman-death/Ember/issues/143)|Define ownership of event completion after lease expiry and reclaim|Medium|P1|Yes|[#189](https://github.com/Freeman-death/Ember/pull/189)|2ca159dd49|Merged and exercised on ffa41db|Recorded policy · Define which actor may acknowledge each kind of redelivery and show that every side effect is idempotent or fenced.
[#144](https://github.com/Freeman-death/Ember/issues/144)|Exercise crash windows between durable intent, effect and completion|Medium|P1|Yes|[#180](https://github.com/Freeman-death/Ember/pull/180), [#186](https://github.com/Freeman-death/Ember/pull/186)|33ebf1455e, 4bf17a3eb5|Rollback tests merged, crash matrix incomplete|Coordinate with the event ownership review · Recovery must distinguish unstarted, interrupted and completed work and never replay an ambiguous non-idempotent operation.
[#148](https://github.com/Freeman-death/Ember/issues/148)|Define event retention without reopening deduplication windows|Medium|P1|No|—|25a6d16|Under investigation|Owner retention and upstream redelivery policy · Operators need a documented capacity and retention policy that preserves replay safety.
[#153](https://github.com/Freeman-death/Ember/issues/153)|Cover control frames, workflow imports, ingress and approval inputs in the fuzz workspace|Medium|P1|Yes|[#187](https://github.com/Freeman-death/Ember/pull/187)|4ee13a8f99|Replay merged, instrumentation pending|#145 for locked builds · Provide bounded, deterministic offline corpus replay for JSON/YAML workflow import, control protocol, ingress headers and bodies, approval binding and workspace confinement.
[#154](https://github.com/Freeman-death/Ember/issues/154)|Add deterministic workflow, event-store and budget properties to the regression suite|Medium|P1|No|[#179](https://github.com/Freeman-death/Ember/pull/179)|2b5c222ee5|Partial generator coverage merged|None · Test invariants over reproducible generated inputs and reopen points in addition to existing examples.
[#157](https://github.com/Freeman-death/Ember/issues/157)|Verify coverage exit status independently of the quality scorecard|Medium|P1|Yes|[#168](https://github.com/Freeman-death/Ember/pull/168)|bb32bedf8a|Merged and exercised on ffa41db|None · Release verification distinguishes failed, unavailable and successful coverage without changing the informational scorecard.
[#158](https://github.com/Freeman-death/Ember/issues/158)|Bound one-shot CLI completion under sustained SQLite writer contention|High|P1|Yes|[#178](https://github.com/Freeman-death/Ember/pull/178)|4733c11fac|Idle fixture bounded, pending work unproven|None · Document and enforce an end-to-end wait budget. Either complete after release or report an actionable sanitized error in bounded time.
[#159](https://github.com/Freeman-death/Ember/issues/159)|Exercise storage exhaustion and read-only recovery in isolated regression tests|Medium|P1|Yes|[#181](https://github.com/Freeman-death/Ember/pull/181)|582d5e81c8|Merged and exercised on ffa41db|None · Regression coverage should establish that a failed write never appears acknowledged or destroys prior committed data.
[#163](https://github.com/Freeman-death/Ember/issues/163)|Pin approval hash compatibility with independent test vectors|Medium|P1|No|[#182](https://github.com/Freeman-death/Ember/pull/182)|be3ee4cc09|Merged and exercised on ffa41db|None · Detect any unreviewed change in the byte representation of recorded decisions.
[#166](https://github.com/Freeman-death/Ember/issues/166)|Report engine cleanup failures independently of shutdown acknowledgement|Medium|P1|Yes|[#174](https://github.com/Freeman-death/Ember/pull/174), [#175](https://github.com/Freeman-death/Ember/pull/175)|da9c5036fa, 824689fbeb|Merged and exercised on ffa41db|Coordinate result type with #141 · Report thread completion, failure and panic independently of the reply. Operators need to know if cleanup failed before restart.
[#167](https://github.com/Freeman-death/Ember/issues/167)|Define and verify an end-to-end engine shutdown deadline|Medium|P1|No|[#175](https://github.com/Freeman-death/Ember/pull/175), [#188](https://github.com/Freeman-death/Ember/pull/188)|824689fbeb, 3fcdfb9d8d|Merged and exercised on ffa41db|Recorded policy · Define the maximum safe end-to-end wait separately from reply timing and expose which phase is delayed.
[#145](https://github.com/Freeman-death/Ember/issues/145)|Make the isolated fuzz workspace reproducible with its checked-in lockfile|Low|P2|No|[#177](https://github.com/Freeman-death/Ember/pull/177)|ce03df4c3f|Merged and exercised on ffa41db|None · A clean audit checkout resolves the pinned fuzz dependency graph without editing tracked files.
[#147](https://github.com/Freeman-death/Ember/issues/147)|Measure and bound webhook history scans and key ordering cost|Medium|P2|No|—|25a6d16|Under investigation|#146 and owner approval of any migration · The key limit should constrain work where feasible. Preserve exact counts and oldest-first keys.
[#149](https://github.com/Freeman-death/Ember/issues/149)|Quantify status aggregation cost as completed events accumulate|Low|P2|No|—|25a6d16|Under investigation|#146 before optimization · Status remains exact and responsive under realistic history and concurrent reads.
[#150](https://github.com/Freeman-death/Ember/issues/150)|Measure SQLite lock wait and synchronous work on daemon async threads|Medium|P2|No|—|25a6d16|Under investigation|#146 before optimizing · Measure whether one reader or busy database delays unrelated engine work or cancellation.
[#151](https://github.com/Freeman-death/Ember/issues/151)|Reduce workflow node registration drift across validation, execution and storage|Medium|P2|No|—|25a6d16|Under investigation|None · Make node registration easy to audit and keep distinct trust boundaries explicit.
[#155](https://github.com/Freeman-death/Ember/issues/155)|Establish repeatable daemon resource and backlog checks under sustained load|Low|P2|No|—|25a6d16|Under investigation|None · Separate expected persisted history from unbounded resource growth and report drift over a two-hour or longer run.
[#156](https://github.com/Freeman-death/Ember/issues/156)|Complete the offline benchmark matrix and validate comparison guardrails|Medium|P2|No|—|25a6d16|Under investigation|#146 before timing claims · Quick and full modes should enumerate their actual coverage and reject incomplete comparisons. Full mode should run the required matrix within the time budget on a qualified host.
[#164](https://github.com/Freeman-death/Ember/issues/164)|Avoid repeated ready shutdown notifications while draining an active tick|Medium|P2|No|—|25a6d16|Under investigation|#139 timing and #146 before optimization · The first shutdown request should initiate drain once. A waiting handler should not cause continuous polling.
[#165](https://github.com/Freeman-death/Ember/issues/165)|Identify idle CPU consumption in the foreground daemon|Medium|P2|No|—|25a6d16|Under investigation|#146 before optimization · Explain idle wakeups and bound background work independently from dispatch and drain.
[#100](https://github.com/Freeman-death/Ember/issues/100)|T12: channel layer (durable outbox, signed actions and inbound identities)|Low|P3|No|—|25a6d16|Under investigation|T12 design · Roadmap card T12 (M3 Channels, size M). Implement one reliable messaging/approval/command abstraction for TUI, Telegram and later adapters; workflows emit semantic messages rather than channel-specific text.
[#152](https://github.com/Freeman-death/Ember/issues/152)|Keep provider registration consistent across model listing and execution|Low|P3|No|—|25a6d16|Under investigation|None · A second provider should be registered through a documented shared seam, preserving intentionally different offline behavior.

## Related build isolation

[PR #176](https://github.com/Freeman-death/Ember/pull/176) addresses #171.
Each feature configuration uses its own target. Default, security and
ingress CLI digests stayed constant across their test phases at ffa41db.

## Milestone history

- OPEN #166 Report engine cleanup failures independently of shutdown acknowledgement
- OPEN #159 Exercise storage exhaustion and read-only recovery in isolated regression tests
- OPEN #158 Bound one-shot CLI completion under sustained SQLite writer contention
- OPEN #157 Verify coverage exit status independently of the quality scorecard
- OPEN #153 Cover control frames, workflow imports, ingress and approval inputs in the fuzz workspace
- OPEN #146 Establish a reproducible storage benchmark baseline before optimization
- OPEN #144 Exercise crash windows between durable intent, effect and completion
- OPEN #143 Define ownership of event completion after lease expiry and reclaim
- OPEN #142 Keep offline coverage output outside the evaluator fixture
- OPEN #140 Surface failed dispatcher transitions separately from superseded claims
- OPEN #139 Start the daemon drain budget when shutdown is requested
- OPEN #138 Diagnose missing TurnFinished after a live daemon profile switch under stress
- OPEN #137 Require a recorded approval before an explicitly allowed mutation proceeds
- OPEN #136 Pre-release audit — Findings and remediation tracker
- OPEN #31 v0.3.0 release gate: daemon core + workflow foundations
- CLOSED #30 T05: agent roles table and workflow agents (complete_node lifecycle)
- CLOSED #29 T04: port P2 gates, evidence and rework into workflow nodes
- CLOSED #28 T03: workflow runner (auto + step mode, split/foreach/join, traversal guards)
- CLOSED #27 T02: workflow definitions as database tables (graphs, versions, validation)
- CLOSED #26 T01 slice 7: ingress merge (daemon HTTP listener enqueues webhook events)
- CLOSED #25 T01 slice 6: TUI client mode (session driving behind the socket)
- CLOSED #24 T01 slice 5: control socket + CLI commands (status/pause/resume/events)
- CLOSED #23 T01 slice 4: daemon process (runtime split, instance lock, graceful shutdown)
