---
id: TASK-007
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-007, REQ-010]
depends_on: [TASK-001]
---

# Submit every queued origin through one acknowledged handoff

[Design](../design/notes.md#behavior-through-the-extraction) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Add `submit` to 001's handle. For [manual work](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L985),
[schedules and groups](../../../../crates/wyrd/wyrd-server-verification/src/scheduler.rs#L883)
and [PR reservations](../../../../crates/wyrd/wyrd-server-verification/src/github_pull_requests.rs#L820),
use `VerificationQueue` capacity and `VerificationRecording` receipts
in both hosts. Keep origin selection, producer reservations, reply
channels, [batched transactions](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs#L73)
and refusal status staging in the host. Route all origins through the
same handoff so they cannot disagree about when input is safe to run.

## Acceptance

1. **REQ-001, REQ-003, REQ-007** In memory reserve queue capacity
   before staging one owned input. Refusal releases unused capacity.
   Only the matching acknowledgement transfers custody once. Use
   [the held-input journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L3753)
   for cross-origin ordering. No runnable work before its own receipt.
2. **REQ-003, REQ-010** Reuse [keyed HTTP admission](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L492).
   No 202 before commit. Disconnect after staging and observe the committed
   runnable ID before retry. The same scoped key and content return that ID.
   Changed content conflicts without replacement. Unkeyed calls stay fresh.
3. **REQ-003, REQ-010** In [failed scheduled and group handoffs](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_groups.rs#L1610),
   rejection leaves the exact cursor or pending generation eligible.
   Retry commits it once with its execution through the existing batch.
4. **REQ-003, REQ-010** Use the [PR fixture](../../../../crates/wyrd/wyrd-testing/tests/server_registry/pg_github_pull_requests.rs#L1388)
   in `server_registry` with real reserved IDs. Check eligibility after
   commit and a late acknowledgement following cancellation or refusal.
   Only eligible reservations may run. Preserve terminal ID and reason
   on retry. Check committed state independently of the reply.
