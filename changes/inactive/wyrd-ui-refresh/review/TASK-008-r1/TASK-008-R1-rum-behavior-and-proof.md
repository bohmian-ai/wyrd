---
id: TASK-008-R1
status: ready
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
parent: TASK-008
findings: [FIND-TASK-008-1, FIND-TASK-008-2, FIND-TASK-008-3, FIND-TASK-008-4, FIND-TASK-008-5, FIND-TASK-008-6, FIND-TASK-008-7, FIND-TASK-008-8]
---

# RUM behavior and required proof

Reviewed base: 7a875f1fb6175e4e5a22abfa48f640a7895b157f.
Reviewed candidate: fbd2d725663449ade9a33256917d9b1b27e1b25c.
Original task: changes/active/wyrd-ui-refresh/tasks/TASK-008-rum.md.
Finding authority and evidence: findings-validation.md in this directory.

## Outcome

Application teams can pause collection without lifecycle events sending retained data, reuse browser XHR objects without corrupting resource analytics, and inspect retained errors after source artifacts expire. Resolution follows the approved bounded background boundary. Close the existing artifact-expiry and query-count proof gaps, and expose the new Python contracts and Rust error documentation accurately.

This is one bounded remediation of the reviewed RUM owners. Keep original scenario expectations, exact identities, tenant and source permissions, original stacks, late-map behavior, retry identities and shared accounting intact. No new generic framework, coordination protocol, durable queue, hidden artifact copy, consent policy engine or additional exactly-once guarantee is authorized.

## Corrections and closure scenarios

### Paused delivery — FIND-TASK-008-1

REQ-027 / S02b. At browser.ts lifecycle handlers and delivery entry, a queued collector that has been stopped still transmits on pagehide or hidden visibility. Fix pause enforcement at the existing delivery owner; retain queued data for restart or clear.

Closure: start a collector, queue an action, stop, then hide and leave the page. No relay request occurs and queued data remains. Restart delivers the retained event once; clear before restart prevents delivery. Cover both lifecycle entry points with focused browser unit cases and extend the existing real-browser authenticated-relay journey. Do not change the meaning of flush or stop merely to satisfy the test.

### XHR listener lifetime — FIND-TASK-008-2

REQ-027/028 / S02a. browser.ts adds persistent per-send abort/loadend listeners. Reusing a completed XHR records the first resource again on the second completion, with stale URL/timing/correlation. Dispose instrumentation listeners at their request lifetime boundary while preserving application handlers and normal XHR semantics.

Closure: reuse one XHR for multiple completed requests, then exercise abort followed by another request. Assert one resource event per request and correct URL, outcome and trace context; previous listeners cannot affect later requests. Use focused unit assertions plus the actual browser → relay → server path already owned by ui-rum.integration.test.ts. No new instrumentation framework is needed.

### Missing source objects — FIND-TASK-008-3

REQ-028/029 / S04b–c, S05a. service.rs::resolve propagates a missing private object as a whole error-detail 503. Existing manual-delete proof tombstones the index first and does not cover storage lifecycle expiry. Distinguish absent/expired artifacts at the existing storage/resolver boundary and return the retained error with unavailable mapping. Preserve genuine storage outage semantics, source-access checks and original frames/stack policy.

Closure: upload a matching map, retain the metadata index, expire/remove its object through the supported storage cleanup boundary, and read the retained error as both a source-authorized and event-only viewer. Both retain error access, report unavailable mapping and reveal no hidden source content. Prove against real storage using the narrow existing dependency seam/journey; a disconnected mocked resolver is insufficient.

### Bounded background resolution — FIND-TASK-008-4

REQ-029 / S04a–b. service.rs::error_detail fetches and synchronously parses maps in its request path; upload also parses synchronously. Each map can be 32 MiB, and concurrent readers repeat decoding on async workers. Move expensive decode/resolution through bounded background execution at the RUM owner, reusing the existing resolver and private storage/index mechanisms. A local bounded executor/offload is sufficient; no durable coordination service or general queue framework is required.

Closure: focused owner tests establish the execution/admission bound and that expensive parsing runs outside async request workers. Existing real-server source-map journeys must still demonstrate exact matching, mismatched rejection, late-map resolution, preserved original error/status and private-source refusal. Artifact expiry cannot be bypassed by retained hidden copies. Keep absent/expired source artifacts from erasing otherwise retained error evidence; preserve genuine backend-outage semantics.

### Configured artifact cleanup proof — FIND-TASK-008-5

REQ-028/029 / S05a. Current evidence demonstrates explicit delete_source, inventory and accounting, but does not identify and exercise configured artifact policy → cleanup. This is an evidence gap, not a finding that requires a new RUM policy service.

Identify the actual existing supported lifecycle owner and configuration, document that setup, and supply focused real-storage composition proof that its configured cleanup expires an uploaded artifact and subsequent error reads report unavailable mapping. If bucket lifecycle is the supported owner, precise deployment configuration guidance and a bounded real-storage seam may establish it. Change production behavior only if the existing owner connection is demonstrably missing. Preserve tenant isolation, no imposed artifact default and no hidden retained copy. Generic event partition expiration remains accepted and does not need separate aged-RUM scaffolding.

### Actual query-count regression — FIND-TASK-008-6

Maintainer hard rule 2 / S03b, S05b. Current browser assertions count HTTP calls and the SQL test counts constructed strings. Neither fails when a server handler executes an extra Bifrost query. Add focused execution-count proof at the existing query boundary using existing test instrumentation where possible.

Closure counts when the table exists: empty application list 0; sessions 1; errors 1; performance 3 concurrent; session/error drawer from its corresponding tab 2; performance plus detail 4; closing a drawer returns to its tab's 1 or 3. Assert page-load and interaction counts through the production load/BFF/server flow and that an added execution would fail the assertion. Preserve application/time predicates, tenant-bound execution, SQL aggregates and independent concurrency. Update the audit if a justified implementation reduces counts. No new production query framework is needed; distinct performance result domains do not require a polymorphic combined-query redesign.

### Python contract projection — FIND-TASK-008-7

REQ-030 and Python AGENTS.md / S01, S03–04. python/wyrd/rum/__init__.pyi erases fixed batch and result schemas into Any mappings, and marks required artifact release optional. Author precise TypedDicts/closed unions for this task's fixed contracts; apply required/optional/null semantics and expose names consistently through existing stub/package conventions. Keep only genuinely open content open.

Closure: existing Python typechecking accepts valid batch, range and identity inputs and typed session/error/performance consumers, and rejects missing required release, invalid closed variants and misuse of nullable mapping frames. Reuse the authored-stub and existing typecheck owner. Native/runtime changes are unnecessary unless a demonstrated projection/export mismatch requires them.

### Required error rustdoc — FIND-TASK-008-8

Root AGENTS.md mandatory gate / REQ-030. Changed fallible helpers in shared client rum.rs, server RUM routes/service and spec rum.rs lack required # Errors sections. findings-validation.md identifies representative items. Correct the same omission across the new/changed RUM items, documenting actual errors at each owner without refactoring runtime behavior or unrelated code. Closure is source inspection plus affected format/lint checks; no runtime test or new scanner is needed for documentation alone.

## Verification

Use the current revised TESTING.md and execution workflow. Scenarios define coverage, not historical RED or per-scenario TDD order. Add actual assertion locations, focused selections and results to the remediation evidence. Run Cargo-backed commands sequentially. Repository Postgres commands use scripts/postgres/with-test-postgres.sh.

Existing runners for new/extended closure cases:

- Browser unit runner: mise run ts:test:unit; record the precise file/test selections after adding cases.
- Real browser/relay owner: crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-rum.integration.test.ts. Existing exact command: mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cd crates/wyrd/wyrd-server/wyrd-ui && WYRD_UI_INTEGRATION=1 pnpm exec vitest run src/lib/ui-rum.integration.test.ts".
- RUM server/client/storage journey owner: sdks/wyrd-sdk-rust/tests/integration/rum.rs, existing mise run test:rum:journey. Record exact nextest selections for changed/new cases rather than substituting a whole integrated journey aggregate.
- Bounded parsing/resolution owner: server components/rum modules, through focused default-feature nextest library tests; record actual exact selectors after adding tests.
- Python authored contracts: mise run py:typecheck and affected py:lints; use existing typecheck fixtures rather than runtime pytest for type-only assertions.
- Affected checks: ui:check for UI/browser journey changes, ts:typecheck for TypeScript, fmt/lints for Rust, and git diff --check. Run codegen:check only if consumed generated contracts/errors change. Reuse still-valid unrelated SDK, usage and expiration evidence.

Do not run broad gate, benchmark experiments or full integrated journey suites merely to close this task. Report setup/access limits honestly; passing source inspection alone does not close a required executable-proof gap.
