---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-007, REQ-010]
depends_on: []
---

# Run and record direct verification through one engine

[Design](../design/notes.md#first-working-path) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Move [run_direct](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L708)
to the process-wide `vala-verify::VerificationEngine::execute`. Rename the
existing per-execution graph and update its Rust callers together. Use
that graph for every direct request. Bind `ExecutionResources` to the
current scoped executors and the in-memory host. Move the order of
admission, execution and recording together so the engine controls the
reservation on every exit. Implement `VerificationRecording` for both
hosts. Keep authorization, ingress, pools and [physical staging](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L1144)
in the server. Queued work keeps its current path.

## Acceptance

1. **REQ-001, REQ-002** Run the pinned `answer-is-one` fixture in a Vala library
   test through the production graph. Inputs 1 and 2 must pass and fail
   respectively, with the expected ordered detail and distinct IDs.
   No server, programmed verdict or special Assert branch.
2. **REQ-002, REQ-007, REQ-010** Reuse [the bound HTTP case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L1890)
   for both inputs. Require fresh IDs on repeated requests. Match subject,
   Verifier, ordered requirements and verdicts against the pinned expectations
   in both hosts. After capture, correlate recorded detail by execution ID
   and compare its ordered values to those expectations. Keep the compact
   reply, audit and empty queue. Use the cold SQL observation as the positive
   control for zero warm statements. Check no recovery read,
   one shared target lookup on concurrent misses and one process handle.
   Preserve the arrival deadline through loading and dispatch. The
   Verifier may only shorten it.
3. **REQ-001, REQ-002, REQ-007** Preserve [refusal order](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L769).
   After eligibility and authorization, reserve input and result together
   without blocking. Only then check Bifrost ingress and direct capacity.
   Exhausted item or byte capacity returns `VerificationStagingFull` even
   with ingress blocked. No effects or partial staging. Reuse existing
   [refusal cases](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L2320).
   On later refusal, timeout or disconnect release unused
   capacity once and start no further work.
4. **REQ-002, REQ-007, REQ-010** In [the held-outbox journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L1988),
   return the compact judgment while delivery remains pending.
   Verify original inputs, detail with added evidence
   and summary reach the existing writer once. Keep its retries and loss
   accounting. Late delivery failure cannot change the reply.
