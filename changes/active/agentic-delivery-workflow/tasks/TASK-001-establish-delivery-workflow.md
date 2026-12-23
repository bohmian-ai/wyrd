---
id: TASK-001
kind: implementation
status: review
spec: SPEC-agentic-delivery-workflow
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004]
depends_on: []
---

# Establish the agentic delivery workflow and CI recovery policy

Validate the carried-over changes as one baseline PR to `main`. Correct
inconsistencies at their owner. Preserve already-correct work and use the
existing records as proof. The [landing boundary](../design/notes.md#landing-boundary)
keeps the workflow, its skill entry points and its first initiative together
so contributors can follow the instructions from the merged checkout.

## Acceptance

Checked the working tree on `change/test-gate-runtime` against `a02f50470`
as the starting revision. Used `mise exec -- python3` with PyYAML and Git
to check metadata, local links, file moves and untracked whitespace.

1. **Follow a slice through delivery (REQ-001).** Start at
   [CONTRIBUTING.md](../../../../CONTRIBUTING.md#contributing-changes) and
   [changes/README.md](../../../README.md). Follow the same slice through
   [AGENTS.md](../../../../AGENTS.md#changes), the [workflow](../../../spec-driven-development.md#delivery-sequence)
   and [execution guidance](../../../implementation-execution.md).
   Validate changed skill front matter, agent metadata, local links and
   discovery through both `.agents/skills` and `.claude/skills`. Follow
   `wyrd-design` scope selection through `wyrd-spec` human approval and
   `wyrd-plan` slice planning. Reject planning from an unapproved revision.
   Use [CI recovery](../../ci-recovery/design/notes.md) as the example.
   Verify that startup and coverage share one design, approval and plan.
   With full delivery authority, continue after confirming startup on
   `main`. With startup-only scope, stop there and leave the packet open.
   Trace `wyrd-deliver` through writer assignment, independent review,
   authorized publication, repair and integration. A confirmed defect
   requires a focused fix and independent review before updating the PR.
   If the cause remains unclear, escalate to the maintainer. Reject
   self-approval, unreviewed pushes, assumed Git permission, dependent work
   before merge or retirement before integrated acceptance.

   **Evidence.** The contributor entry points share the same sequence.
   Planning stops at the exploring recovery design until finalization and
   human approval. One plan then covers startup and coverage. After
   confirming startup on `main`, full delivery continues and startup-only
   delivery leaves the packet open. The same PR receives a reviewed fix
   for a confirmed defect. An unclear cause pauses affected work for a
   maintainer decision. Only the merged result reaches final acceptance.
   Verified all eight skills and prompts through both discovery paths
   and checked local links and fragments.

2. **Compare verification decisions (REQ-002).** Follow
   [TESTING.md](../../../../TESTING.md#which-lane-do-i-run) and the planning,
   implementation and review skills for a focused edit with valid prior
   evidence, then a change requiring the full gate. Check that an invalidated
   journey is rerun at its real boundary, unchanged equivalent evidence is
   reused and unrelated assertions in the broad run do not require manual
   inspection. Reject any instruction that drops a required execution,
   negative case or affected assertion.

   **Evidence.** Traced the dashboard Reset example through the skills and
   testing rules. A changed browser journey needs fresh proof at the real
   boundary. Equivalent unaffected results still count. A required full
   gate still runs with negative cases intact. Manual review covers changed
   and new assertions, acceptance proof and affected regressions only.

3. **Follow the relocated records (REQ-003).** From the
   [roadmap](../../../initiatives/test-gate-runtime/roadmap.md), resolve
   revision 2, its research, the inactive plan and the startup section of
   the recovery design. Compare with the base tree under `changes/active/test-gate-runtime`.
   Account for moved files, verify unchanged obligations and confirm all
   20 tasks are superseded. Fail if a live instruction still sends a writer
   to the retired plan or treats the startup proposal as implemented.

   **Evidence.** Matched all 47 base files with `git ls-tree` and `git show`.
   Revision 2 and all 18 obligations match after changing design link paths.
   All 26 research files remain, with updated links and a historical note.
   All 20 tasks are superseded. The roadmap leads to the exploring startup
   proposal and gives the retired plan no authority.

4. **Check the recovery boundary (REQ-004).** Compare the tracked and
   untracked candidate with the [PR 1 policy](../../../initiatives/test-gate-runtime/design.md#temporary-ci-recovery-policy).
   Exclude CI implementation, mise, product, platform-console and deployment
   changes. Only a demonstrated pre-existing CI failure is eligible on PR 1.
   Reject a new regression, an unexplained failure, the same installation
   failure on PR 2 or reuse of this exception on a later process-only PR.
   Verify that independent review, approvals and branch protection still
   apply. During authorized delivery, record actual CI results and base
   evidence in the PR. Never infer a failure from this walkthrough.

   **Evidence.** Inspected the diff from `a02f50470` and untracked files.
   Only guidance, skills and change records changed.
   `mise exec -- git diff --check a02f50470` passed.
   PR 1 needs matching base evidence for each red result. Missing review,
   unexplained failures and regressions block merge. Approvals and branch
   protection still apply. Installation blocks PR 2 if it fails. Later
   process edits require green checks. PR CI and merged confirmation remain
   pending.

Use document and skill inspection, link and metadata validation and
`mise exec -- git diff --check` on the candidate. Check untracked files
explicitly. Record results against the four scenarios. Run all selected CI
work when published. Confirm the merged baseline before PR 2 implementation.
