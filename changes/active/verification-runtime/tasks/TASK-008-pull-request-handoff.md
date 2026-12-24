---
id: TASK-008
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-007, REQ-010]
depends_on: [TASK-006]
---

# Preserve pull request reservations through submission

[Design](../design/notes.md#behavior-through-the-extraction) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 80–170 handwritten lines

Use 006's submission for each [reserved PR execution](../../../../crates/wyrd/wyrd-server-verification/src/github_pull_requests.rs#L820).
Preserve batch reservation, pinned input, reply collection and refusal
status staging. Keep generation choice, review recording and GitHub
delivery with their current owners.

## Acceptance

1. **REQ-001, REQ-003, REQ-007, REQ-010** Use the [PR fixture](../../../../crates/wyrd/wyrd-testing/tests/server_registry/pg_github_pull_requests.rs#L1388)
   in `server_registry` with its real reserved IDs.
   Hold the input acknowledgement. Inspect eligibility before and after
   the matching commit, including a late receipt after cancellation or
   refusal. Only the eligible reservation may run. Verify the terminal
   ID and reason survive retry. Do not infer admission from a reply or
   repeat manual idempotency coverage.
