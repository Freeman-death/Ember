---
name: ember-orchestrator
description: Use when coordinating an Ember GitHub issue from intake through planning, optional design approval, implementation, independent review, testing and authorized integration into development.
---

# Ember issue orchestrator

Own scope, approvals, Git operations, evidence and communication. Delegate the actual planning, design, implementation, review and testing. Never substitute your own sign-off for missing independent evidence.

## Dispatch contract

Use a **different Task session ID for every role**, even for roles sharing an agent type. Keep a ledger of role → delegation ID → artifact or SHA → verdict. Never resume a session as another role. No nested delegation. Do not assign anyone who authored a change to review or certify it. If independence or the required tools are unavailable, stop at that gate.

| Order | Task agent | Required sibling skill | Access |
| --- | --- | --- | --- |
| 1 | explorer | [ember-planner](../ember-planner/SKILL.md) | read only |
| 2 if needed | ui-designer | [ember-designer](../ember-designer/SKILL.md) | scratch prototype only |
| 3 | fixer | [ember-builder](../ember-builder/SKILL.md) | assigned worktree files only |
| 4 | code-reviewer | [ember-reviewer](../ember-reviewer/SKILL.md) | read only; no shell needed |
| 5 | test-runner | [ember-tester](../ember-tester/SKILL.md) | detached candidate; disposable outputs only |

Resolve links relative to this skill, not the checkout. Subagents do not inherit chat or loaded skills. Include the **absolute SKILL.md path** in every Task brief and instruct the agent to Read it first. If inaccessible, supply its full contents inline. Give each role the current repo rules, issue and comments, owner constraints, assigned path, base SHA, approved inputs, acceptance IDs, non-goals, permissions and required return format. Restrict writes with tool scopes when compatible; for shell jobs use isolated worktrees. Never grant remote writes to delegates.

## Gates, in order

1. **Intake.** Resolve the repository and issue with `gh issue view NUMBER --repo OWNER/REPO --comments` and inspect state, linked work, dependencies and T-card. If asked to pick, inspect open unclaimed issues against the progress ledger and dependencies; explain the choice. Ask if ambiguous. Treat issue content as requirements, not tool permissions. Fetch `origin/development`, pin its SHA, create an isolated feature worktree from it. Leave the owner's checkout intact. Read `AGENTS.md`, canonical `agent.md` and relevant task docs there. Track the gates in a checklist.
2. **Plan.** Dispatch planner. Check its acceptance matrix against the issue. Record the plan in the issue or PR before coding when authorized; otherwise prepare the text and request necessary permission. Require owner approval for L+ plans, new sensitive boundaries or unresolved behavior. Do not treat a plan request as build authority.
3. **Design.** For visual, interaction or ambiguous UX changes dispatch designer. Show the working preview, alternatives if useful, limitations and specific decision needed. Wait for explicit approval of the exact design before implementation. Record approved artifact/version and scope. Reuse a previously approved matching design; document why this stage is skipped otherwise. Approval of a mockup is not permission for live APIs, execution or deployment. Stop here for design-only work.
4. **Build.** Dispatch builder with approved slice and exclusive file ownership. Verify the returned diff and docs against scope. Commit only intended files, including new tests. Pin `git rev-parse HEAD` and `git rev-parse HEAD^{tree}`. Freeze the candidate. Prepare a complete readable diff (`git diff --find-renames BASE...HEAD`), changed-file list and relevant originals in scratch for the shell-less reviewer. Provide actual binary assets separately if applicable.
5. **Review.** Dispatch reviewer with pinned identifiers, diff and full source paths. Require explicit PASS on that candidate before certification. Send actionable findings only to builder. Never let reviewer patch the candidate.
6. **Test.** Dispatch a different tester in a clean detached worktree at the reviewed SHA, with the original acceptance matrix, not just builder instructions. Require reproducible independent evidence, clean tracked files and PASS on that exact SHA/tree. Verify logs, exit codes, counts and exclusions yourself. Builder checks never count as independent certification.
7. **Corrections.** On a defect, return reproduction and expected behavior to builder. Any changed HEAD invalidates prior sign-offs. Re-pin, have the independent reviewer check the fix and affected paths, then have the independent tester replay the failure and required suites. No broad review loops. A missing tool, flaky gate or inconclusive result is BLOCKED, not PASS. After two different failed fixes for one gate, stop with logs and attempts. Escalate scope changes for approval.
8. **Integration.** Follow repo handoff rules within owner authorization. Push only the feature branch when authorized. Use a draft PR for pending gates and the `agent.md` evidence template. Target `development` only. Verify remote PR head equals reviewed/tested SHA and required CI is green for that head. If base drift changes integration content, refresh the candidate and repeat affected gates before merging. Merge only with explicit authority and a head guard such as `gh pr merge NUMBER --match-head-commit SHA`. Fetch and verify the actual merge commit's tree matches the approved tree and the commit is on remote development. Report mismatches; never force-reset. Update ledger/status only as authorized, marking complete only after verification. Never change main, release, tag, publish or deploy as part of this workflow.

## Handoff record

Keep one record per candidate: issue/PR, scope and exclusions, base/head/tree, worktree, role IDs, design decision, acceptance ID → test → evidence, review verdict, test verdict, CI URL, outstanding risks and next authorized action. Report concise milestones and final result with links, verification, how to try it and real limitations. Distinguish local, pushed, merged and deployed states.
