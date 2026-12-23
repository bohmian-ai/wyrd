---
name: wyrd-deliver
description: Coordinate or resume delivery of an approved Wyrd change or named tasks through implementation, local independent review, bounded fixes and authorized PR merges to main. Use for delivery status, sequencing and handoffs across slices.
---

# Wyrd Deliver

Act as the coordinator. Read `AGENTS.md` and follow the
[delivery sequence](../../../changes/spec-driven-development.md#delivery-sequence).
Keep one conversation responsible for scheduling, verdicts and authorized Git
and PR operations. Assign product edits and acceptance to separate workers.
Use the existing task evidence, review entries, Git and PRs as the record.

## Establish scope and resume

- Resolve the requested packet, approved spec revision, task IDs (including
  nested tasks), dependencies and stopping point. Honor prior decisions,
  carried-forward evidence and explicit branch constraints. For example,
  `$wyrd-deliver changes/active/<slug> TASK-002 through TASK-004. Stop after local review.`
  excludes publication, other tasks and final change review.
- Apply the user's existing authority to each action. Status requests are
  read-only. Invoking this skill alone grants no staging, commit, push, PR,
  merge or deployment permission. One request can authorize the whole
  sequence. Skip optional unauthorized steps such as a local commit when
  working-tree review suffices. Stop where further progress requires
  missing authority. Use `$wyrd-implement` for implementation-only requests.
- Before assigning or retrying work, reconcile task evidence and the latest
  local and committed verdicts, including integrated findings and repair
  counts. Inspect worktrees, branch tips, actual diffs and current `main`.
  Match any existing PR by repository, base, branch and patch. Check its
  state, head SHA, checks, approvals and merge result. A newer local verdict
  takes precedence over stale history. Reconcile ambiguous state before
  retrying a write, reopening a closed PR or creating another one.
- Resume at the first missing step. Preserve existing work and valid proof.
  Never overwrite another writer, switch the user's checkout, reset history
  or infer that unavailable remote evidence means an operation failed.

## Schedule ready slices

Choose in-scope work in dependency order. Check predecessor outputs on
current `main`, including squash or rebase results. Report missing dependencies
outside scope. Start each new slice on its own short-lived branch. Use the
workflow's isolation rules for concurrency. While CI runs, advance other
eligible slices. A blocker holds its dependents. Continue unrelated authorized
work unless the stop applies globally.

## Run one slice

1. Assign one writer using [wyrd-implement](../wyrd-implement/SKILL.md).
   Supply the worktree, base, task, approved obligations, ownership, available
   proof and any current finding IDs and round. The writer owns implementation,
   tests and task evidence. Assign a separate read-only diagnostician when
   the implementation skill calls for one. Workers never delegate further,
   stage, commit or publish changes.
2. On `IMPLEMENTED` inspect the handoff and freeze the verified diff. Commit
   only the slice when authorized. Otherwise pin the working tree. Pause
   writes during review. Use [wyrd-task-review](../wyrd-task-review/SKILL.md)
   for both kinds of candidate. For an eligible authorized combined review,
   the same pair also applies [wyrd-change-review](../wyrd-change-review/SKILL.md).
3. For initial review assign a fresh read-only discovery reviewer, then a
   separate independent validator. Give both the pinned subject, approved
   contract, relevant rules and evidence without the writer's conversation
   or a preferred verdict.
   Give the validator the proposed findings to challenge against source and
   require a check for missed obligations even when discovery found none.
   Consolidate confirmed findings into one verdict. Return `BLOCKED` if
   independent review is unavailable.
4. [Record the verdict](../../../changes/spec-driven-development.md#record-the-verdict-before-handoff)
   before another assignment. For `FIX_REQUIRED` send the bounded correction
   to the original writer on the same branch. Replace the writer only if
   unavailable or following an approved redesign. Carry forward evidence,
   findings and round. Require the shared cause and affected sibling paths
   to be checked. Pin the repair and assign **one fresh closure validator**
   for the delta and affected seams. Arrange a focused independent source
   check for a new blocker. Never restart discovery for a repair.
5. Initial review is round zero. After two unsuccessful reviewed repairs,
   persist `BLOCKED`, the validator's cause assessment and the decision
   needed. Wait for the maintainer. Route material contract decisions as
   `SPEC_REVISION_REQUIRED`. Never reset the count on a worker, PR or session
   change.

## Publish and finish

Follow the workflow's local PASS, evidence and merge rules. Reuse the same
open PR for updates. Monitor required checks for the actual head. For a
confirmed code or test defect reopen the existing verdict and apply the
[repair limit](../../../changes/spec-driven-development.md#record-the-verdict-before-handoff)
before assigning work. A local PASS at round two leaves no automatic repair.
If another repair is allowed, send the failing check and logs to the writer.
Require local closure PASS before pushing. Route runner or service outages
to their owner and retry only when warranted. A retry alone consumes no
repair round.

Confirm the accepted patch and evidence landed on `main` before unlocking
dependents. For authorized [final verification](../../../changes/spec-driven-development.md#final-change-verification),
assign independent change review once, reusing a combined result. A subset
finishing never implies completion. On final PASS immediately hand the
payload to [wyrd-complete](../wyrd-complete/SKILL.md). Review record-only
edits before publication. For a merged defect preserve its finding and round
through the corrective PR and resume integrated review on corrected `main`.

Report merged tasks with PR and resulting commit, local or pending work
with its candidate and check state, and any blocker or next decision.
Distinguish integration from release.
