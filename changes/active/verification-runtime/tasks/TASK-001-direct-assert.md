---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-007, REQ-010]
depends_on: []
---

# Run a direct Assert through one engine in both hosts

[Design](../design/notes.md#first-working-path) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 180–320 handwritten lines

Give the process handle in `vala-verify` its first real consumer,
[run_direct](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L708). Move the general direct invocation
to `VerificationEngine::execute`. Keep the current graph per execution,
renaming its Rust uses together. Bind `ExecutionResources` to the existing
scoped executors and to in-memory inputs. Keep route admission, staging
and queued execution working as they are until their own slices.

## Acceptance

1. **REQ-001, REQ-002** Run the pinned `answer-is-one` fixture in a Vala library
   test through the production graph. Inputs 1 and 2 must pass and fail
   respectively, with the expected ordered detail and distinct IDs.
   No server, programmed verdict or special Assert branch.
2. **REQ-002, REQ-007, REQ-010** Extend [the bound HTTP case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L1890)
   only for missing detail and ID freshness. Match the same subject,
   Verifier, requirement order and verdicts. Keep its audit, empty queue
   and cold SQL control for zero warm statements. Check no recovery read,
   one shared target lookup on concurrent misses and one process handle.
   Preserve the arrival deadline through loading and dispatch. The
   Verifier may only shorten it.
