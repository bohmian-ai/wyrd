---
name: wyrd-change-review
description: Independently audit an immutable integrated Wyrd change against its approved specification, task verdicts, cross-task seams, actual diff, and verification evidence, then complete it on approval.
---

# Wyrd Change Review

Verify the whole approved change once at the
[final verification boundary](../../../changes/spec-driven-development.md#final-change-verification).
The caller coordinates independent review and completion. An assigned
reviewer stays read-only and returns the assessment without delegating.

## Pin the whole change

Read `AGENTS.md`, applicable authority, the approved revision, tasks, review
entries and actual verification evidence. The caller assigns a reviewer independent of
implementation and integration. Use specialists only for a concrete risk.

- **Integrated change.** Pin a `main` commit containing every slice and the
  active packet. Match each accepted candidate to its actual landed patch
  and fixes, including squash and rebase merges. Include relevant intervening
  changes. An intervening unrelated PR is outside scope.
- **Eligible single-task change.** Pin the committed local candidate and
  base. Combine [task review](../wyrd-task-review/SKILL.md) and final review
  using the same independent pair. Reuse any valid task PASS. Identify the
  merge as pending.

If a required review entry exists only locally, return the missing evidence
integration to the caller. Never infer whole-change acceptance from the
last task or a subset of tasks.

## Reconcile the integrated result

Trace the approved outcome across task boundaries. Confirm each merged
consumer uses the intended owner, obsolete paths are gone and preserved
guarantees still hold. Compare actual tests, configuration, journeys and
hot-path waits with the accepted evidence. Run only missing or invalidated
[required checks](../../../TESTING.md#which-lane-do-i-run). Verify that
lasting decisions are reflected in the governing documentation.

Return one compact mapping of obligation, implementation evidence, verification
evidence and result. Reference existing entries and include exclusions.
Apply the [shared findings rules](../../../changes/spec-driven-development.md#review-and-remediation).
For repairs, check affected guarantees and reuse valid conclusions.

## Hand off once

The caller records a non-passing verdict in the integrated entry and follows
the [repair limit](../../../changes/spec-driven-development.md#record-the-verdict-before-handoff).
Preserve history across corrective PRs. On final PASS the caller immediately
invokes [completion](../wyrd-complete/SKILL.md) with the reviewed target,
bases, task closure, round, acceptance mapping, delivery references and
pending merge status. Never edit the reviewed subject during assessment.
