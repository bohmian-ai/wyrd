# Verification retirement review

## Task readiness

**READY** for [TASK-001 through TASK-008](tasks/TASK-001-independent-delivery.md#delivery-order-and-shared-evidence)
under [approved revision 1](spec.md). The independent `wyrd-task-review`
reviewer rechecked all eight revised tasks for ownership, removals,
preserved behavior and the cheapest sufficient evidence for each
acceptance entry. The recheck returned `READY`. No planning findings
remain open.

- **Shared completion, closed.** 001 proves the common decision for new
  completions, replays and stale attempts. 004 and 005 consume it. 007
  checks the same operation on the ordinary serving path.
- **First sweep, closed.** 008 compares the same pending deliveries,
  active jobs and producer decisions before restart, after restart and
  after the first production sweep. It checks actual removal in a quiet
  tenant and compares reported counts and ages with fixture expectations.
- **Authorization, closed.** 001 tests delivery and revocation after
  removal and restart before expiry. 005 checks lost access on replay
  of an existing review key separately from permission to deliver.
- **Admission, closed.** 002 verifies reservation before staging. 003
  and 008 use independent replicas across restart and expiry with delayed
  and concurrent cleanup. 007 checks rollback of mixed admissions and
  completions in the same fixture.

Reviewed working tree based on `29fd06b93c77`. The SHA-256 of the eight
task files concatenated in task order was
`414e64b8ac0c3ce349ac5632eb4af6270f5aebb277f713f05a49df4c1272e0b0`.
This review covers planning only. Implementation, tests and integrated
acceptance are pending.

[Stage 3](../../completed/2026/verification-storage.md) has since landed. The task digest
above predates the storage reference updates in 001 and 006. The task
requirements and dependencies are unchanged.

## Packet publication

**PASS** for the independent review of `367c330db8..a2a05eb291`. No open
findings. The rebase preserved the approved patch. The design, specification,
eight tasks, roadmap and architecture agree on retry expiry and deletion
safeguards. Relative links and `git diff --check` passed. This verdict
covers publication only.

## TASK-001 — Deliver a scheduled failure after removing its job

- **Round 1 (`67e17bdf2..2750d66ae`):** `FIX_REQUIRED` (Astra 6.3 medium, read-only).
  1. **Installed-schema completion can report multiple winners** (REQ-002, Acceptance 1): submitting two completions for the same running execution and lease in one batch with different result IDs can classify both as `Applied` (`completion.rs:110–143`, `completion.rs:313–343`), and concurrent identical replay during commit can also classify as `Applied`. Preserve winner identity through installed-schema settlement and extend the parity test for competing results on one live lease and concurrent identical replay.
  2. **Changed completion reads lack required cost evidence** (REQ-012, Acceptance 1, `AGENTS.md`): add focused `StatementCapture` measurements at 1 and 50 items with positive controls, large seeded `EXPLAIN` plans, and wait accounting for the added completion context reads / group locking query (`completion.rs:37–60`, `completion.rs:290–309`).
  3. **Applicable isolation and dependency gates missing from record** (TASK-001 shared proof, `TESTING.md`): run and record `mise run check:tenant-isolation` and `mise run check:deps`.
  - Advisory (non-blocking): track removal of producer-specific orchestration inside `VerifierExecutionQueue::complete_many` and fixture-selected statement sets in TASK-002..TASK-007.
