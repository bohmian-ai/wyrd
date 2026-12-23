---
name: wyrd-change-review
description: Independently audit an immutable integrated Wyrd change against its approved specification, task verdicts, cross-task seams, actual diff, and verification evidence, then complete it on approval.
---

# Wyrd Change Review

Determine whether the immutable integrated repository satisfies the approved
specification exactly. Review remains read-only; completion is a separate
automatic handoff.
The maintainer authorizes final review directly or through
[wyrd-deliver](../wyrd-deliver/SKILL.md). In a coordinated sequence the
coordinator assigns reviewers and handles the verdict and completion
handoff. Assigned reviewers return their assessment without delegating
or editing the packet.

## Establish the subject

Use the [final verification boundary](../../../changes/spec-driven-development.md#final-change-verification).
Read the complete active packet, verdicts and evidence from the pinned
target. Read `AGENTS.md`, nested rules for affected directories and the
applicable architecture and testing references. Follow CodeGraph instructions.

- For an unmerged slice, pin its base and committed candidate. Inspect
  `git diff <base>...<target>`
  and the resulting behavior against the intended trunk revision.
- For one or more merged PRs, pin a `main` commit containing the change. Use the
  task entries and Git history to identify each PR, reviewed revision and
  actual landed patch, including fixes. Verify the result in the pinned tree.
  Include intervening changes that affect contracts, consumers or evidence.
  Exclude unrelated trunk changes from the acceptance matrix. Do not require
  a reconstructed feature branch or a contiguous history.

Inspect source directly. Do not persist copies of source or patches.

For a previously reviewed task, verify the standalone verdict is in the
target and matches the accepted source. If it exists only in the worktree,
return the pending evidence integration to the caller. Do not discard that
verdict or restart discovery. An evidence-only commit preserves source
approval when the reviewed inputs are unchanged.

For a single task covering an unmerged change without prior PASS, conduct
[combined review](../../../changes/spec-driven-development.md#final-change-verification).
Use `$wyrd-task-review` requirements with one independent primary and validator
covering both scopes. Return task closure in the payload without writing to
the target. Reuse any valid prior PASS. For a repair, use one independent
validator and check the fix, affected seams and prior findings. Confirm new
blockers independently and carry forward unchanged conclusions.

The reviewer must be fresh relative to implementation and integration. If the
current context participated in either, delegate this audit to one fresh
reviewer, using that reviewer as primary in a combined pass. Otherwise review
directly if independent. Use specialists only for concrete integrated risks
that need them. Give the reviewer the approved spec,
original tasks, actual integrated diff, relevant repository rules, and
verification results. Its scope is cross-task seams, resolution drift,
aggregate behavior, public and durable contracts, security and reliability
boundaries, required journeys, and integrated regressions. Do not provide an
intended verdict or rely on implementation summaries.

Apply [verification scope](../../../TESTING.md#which-lane-do-i-run) once to
the integrated candidate. Verify required journeys for shipped surfaces and
change gates, crediting equivalent results on unchanged inputs. Run only
missing or invalidated checks. Do not add unrelated lanes or rerun component
checks already covered by a required aggregate.

## Audit acceptance

Check that integrated consumers use the selected shared owners and obsolete
parallel implementations were removed.
Independently compare new machinery with existing workflows even when a task
prescribed it. A task instruction cannot override repository authority or
justify duplicate state, traversal, validation, transport, or lifecycle logic.

Reconcile each obligation, constraint and non-goal in the final payload.
Reuse unchanged entries during closure. Do not create another requirements file.

| Obligation | Implementation evidence | Verification evidence | Result |
|---|---|---|---|
| `<obligation>` | `<source/diff>` | `<test/check or N/A>` | `PASS | FAIL` |

Confirm each task has credible `PASS` evidence for the integrated result,
including the task assessment in a combined pass. For squash or rebase,
compare the landed change with the reviewed patch. Check that later commits
preserve the behavior even when the original commit remains in history.
Reopen only affected guarantees when the patch or its assumptions changed.

Compare integrated tests, fixtures, selectors and measurement sources against
the reviewed task candidates. Rerun results invalidated by integration,
including shared dependencies and configuration. Confirm cross-task
callers still exercise real owners. Reconcile the task inventories of added
or moved hot-path waits with the integrated diff and sanctioned boundaries.

Use the shared review contract: distinguish implementation defects (`MISSING`,
`INCORRECT`, `DRIFT`, `VIOLATION`, `REGRESSION`) from `EVIDENCE_GAP` and contract
ambiguity. Check scenario coverage against the spec, independently of passing
task tests. The matrix references existing requirements; it creates none.
Behavior needs executable proof, while structural constraints may use source
inspection. Follow the shared ambiguous-wording rule instead of choosing new
semantics. Omit optional improvements, preferences, unrelated debt, and
speculative hardening. Each finding names its requirement or authority,
starting conditions and trigger, expected and actual behavior or missing proof,
exact location, evidence, consequence, and closure scenario.

Reject unearned complexity. Where a standard and conventional way exists (a
published standard such as an RFC, or the established practice of comparable
widely used projects), prefer it when it satisfies approved Wyrd behavior.
Classify duplicate ownership or machinery serving no approved outcome as
`DRIFT`, identifying the deletion or existing mechanism that preserves the
contract. A different conventional implementation alone is not a defect.

## Verdict and routing

Return `PASS`, `FIX_REQUIRED`, `SPEC_REVISION_REQUIRED`, or `BLOCKED`.

After the read-only assessment, the caller [records every non-passing verdict](../../../changes/spec-driven-development.md#record-the-verdict-before-handoff)
in the integrated entry before returning, including the exhausted round count,
open findings and required decision. On resume check this entry before issuing
an assignment. Preserve the count through combined review.

- `FIX_REQUIRED` returns a bounded assignment under the
  [review rules](../../../changes/spec-driven-development.md#review-and-remediation).
  Fix a merged defect through a new PR from current `main`. Preserve the
  finding and repair count. Resume on the corrected trunk revision.
- `SPEC_REVISION_REQUIRED` routes material decisions to human approval.
- `BLOCKED` identifies the missing subject, authority, review or evidence.
  After two unsuccessful repairs, include the independent diagnosis and
  options. Wait for a maintainer decision.
- On `PASS` the caller immediately invokes `$wyrd-complete` with the pinned target,
  reviewed PRs and base revisions, verified merge results where landed,
  acceptance matrix, task closure, round and completion evidence. Identify any
  pending merge explicitly.

Lead with the verdict and list only material findings and verification limits.
Review does not implement, merge, push, or deploy.
