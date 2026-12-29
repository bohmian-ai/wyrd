---
id: TASK-003
kind: implementation
status: proposed
spec: SPEC-verification-retirement
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-006, REQ-009, REQ-012]
depends_on: [TASK-002]
---

# Protect manual submissions without retaining execution identity forever

Follow the [design](../design/notes.md) and [shared proof](TASK-001-independent-delivery.md#shared-proof).
002 supplies the common job. Convert [manual admission](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L862)
and its [batch writer](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs).
Fresh execution IDs affect what [group readers](../../../../crates/wyrd/wyrd-server-verification/src/groups/history.rs)
can count, so input confirmation belongs here. Leave group admission and
verdict comparisons to 004. Keep the shared runtime outbox's other users
unchanged and verify the real sweep races in 008.

## Architecture

Manual submission owns the temporary tenant, subject, actor and key
mapping to request digest and execution ID. Replace permanent key-derived
execution identity and conflict executions. Use the shared job and tenant
commit. Active work stays protected. Protection ends five minutes after
settlement, independently of cleanup. A lost commit reply never authorizes
a blind insert. Groups count the confirmed keyed input from Bifrost, never
from that temporary mapping. Preserve opaque keys, fresh unkeyed requests,
bounded buffering and existing SDK retry policy.

## Acceptance

1. **REQ-001–003, REQ-009, REQ-012.** **PostgreSQL integration.** Add
   the approved mapping to prospective SQL. Extend the [key scope](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L895),
   [concurrent writer](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L1097)
   and [same-batch](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L3750)
   cases only where needed. Race duplicates and mismatches across
   connections. Verify the original ID, one execution, tenant, subject
   and actor separation and one batched lookup. Check just before,
   at and after expiry by PostgreSQL time. Neither response extends it.
   Delayed cleanup must allow a new ID and deleting the old job must
   preserve the replacement mapping. Keep these permutations out of SDK tests.
2. **REQ-002, REQ-004.** **Writer integration.** Exercise the actual
   [submission writer](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs)
   against PostgreSQL. Lose the commit reply and separately prove rollback.
   Only the latter permits automatic retry. Check one durable decision,
   no blind resubmission and no false success. Reuse [outbox](../../../../crates/shared/wyrd-runtime/src/outbox.rs)
   unit coverage for lane ordering, backoff, shutdown and loss accounting.
   A transport failure cannot prove commit uncertainty. 007 covers mixed
   producers and 008 resumes this writer after deletion.
3. **REQ-006.** **Unit.** Extend the [group history cases](../../../../crates/wyrd/wyrd-server-verification/src/groups/history.rs#L843).
   Vary staged attempts and published identities. Count the confirmed
   input once at its original ingest, including a supplied genuine refusal.
   Exclude conflicts, abandoned or duplicate attempts and inputless
   refusals. Key reuse cannot erase the earlier input. Keep the existing
   pre-confirmation behavior for unkeyed sources.
4. **REQ-003, REQ-006, REQ-012.** **Scribe-to-group journey.** Extend the
   [acknowledgement case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_groups/selected.rs#L1024).
   Hold confirmation of concurrent keyed attempts through a real group
   read. Observe no early activity. Release confirmation and check one
   selected input and no duplicate reschedule. Include a supplied refusal.
   Observe pending activity and visibility separately. Measure one Bifrost
   selection here. Leave the full eligibility matrix in entry 3.
5. **REQ-003, REQ-004, REQ-012.** **Caller journeys.** Extend [active retry](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/admission.rs#L191)
   through an approval wait over five minutes. Race matching and
   conflicting requests through independent server replicas, restart and
   repeat across expiry with cleanup delayed. Two SQL connections alone
   miss independent writers. Check one execution per window, one original
   then one replacement ID, matching replies and every 409 naming that
   window's winner. Read both results independently. Reuse [caller cases](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L545)
   for optional opaque keys, fresh unkeyed IDs and the exact conflict
   code and details. Check [HTTP](../../../../crates/wyrd/wyrd-server-verification/src/control/routes.rs#L291)
   and [MCP](../../../../crates/wyrd/wyrd-server-mcp/src/verification.rs#L115)
   projections including truthful 503 for unresolved admission. Reuse
   entry 2's fault where possible. Prepare matching contract descriptions
   and examples for 007. Keep surface assertions to caller-visible behavior.
