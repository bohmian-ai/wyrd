---
id: TASK-012
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-10]
depends_on: []
---

# Scope Vitest servers to compatible verification stories

Follow the [TypeScript assessment](../../../initiatives/test-gate-runtime/research/language-journeys.md#typescript-verification-14-starts-to-two) under `sdks/wyrd-sdk-ts/wyrd/tests/`. Extend the use of `serverTest` and `assistantTest` in `support/{server,assistant}.ts`. Preserve the original files, named outcomes, explicit selectors and per-test fixtures for other cases. Restore the correct environment before each case.

## Acceptance

1. **Assistant author verifies an answer (REQ-10).** Use the five reviewed cases in `integration/verify-in-real-time.test.ts` on one file-scoped deployment with the original local judge. Create fresh state each time. Verify pass and failure requirements, subject, Run and execution readback, positional binding and exact local errors. Global judge counts, permission changes, scheduling, baselines and pressure remain isolated.
2. **Policy author evaluates a desk (REQ-10).** In `integration/verifier-building-blocks.test.ts` share gateway configuration, declaration, pull and workload credential for the nine listed cases. Retain individual Bifrost clients, Runs and traces. Check actual step errors, citations, missing policy, trace lookup and inconclusive outcomes. The oversized input must produce no subsequent provider traffic. Confirm a forbidden call would be visible without filtering away unrelated deliveries.
3. **Maintainer runs mixed fixture scopes (REQ-10).** Run each case alone and in reordered groups beside isolated cases. Check collected IDs and results. Fail a case early and verify client, receiver, native server, home and environment cleanup without invalidating another active fixture. Compare 14 isolated starts with two proposed groups on equivalent runners, including setup, execution and cleanup. Keep independent deployments where performance or sensitivity regresses.

Use `mise run ts:test:integration`, `mise run ts:format:check`, `mise run ts:lints`, `mise run ts:typecheck` and `mise run ts:napi:check`. Preserve the private testing addon and public package boundary.
