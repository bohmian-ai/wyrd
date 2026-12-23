# TASK-005 behavioral review

Subject: base `48fe50d43`, candidate
`6799e991c91c12fe5e509debd7c5b9ce0f671e55`, detached review checkout.
Reviewed the direct cumulative `git diff 48fe50d43 6799e991c`, original
TASK-005, and SPEC-wyrd-ui-refresh revision 4. No predecessor implementation
is required. No prior findings exist.

Authority consulted: root and applicable SDK, SQL and docs AGENTS.md;
agent_docs/index.md, rust.md, errors.md, agent-surfaces.md and
maintainer-style.md; approved spec and implementation-plan.md, including
the TASK-005 midpoint rulings and maintainer hard rules; owning Gateway
sections of wyrd-design.md, capture/outbox/query authorization sections of
bifrost-design.md and wyrd-security-posture.md; wyrd-ui/SKILL.md. The revised
task-review skill, TESTING.md, changes/implementation-execution.md and
changes/spec-driven-development.md from the maintainer's wyrd-ui-refresh
worktree govern execution and evidence assessment. Historical RED order is
not an acceptance requirement. No benchmark is required.

## Navigation and reviewed boundaries

- GatewayInvocation admits through the existing snapshot, authorization,
  routing and GatewayLedger owners; CallTask settles execution and sends
  CallFacts to CallCapture, the process ScribeOutbox and gateway.calls.
  GatewayRecorder supplies per-tenant recording health.
- GatewayPriceCatalogs refreshes validated reference data in the background;
  GatewaySnapshots resolves the pinned catalog; PriceBook and GatewayLedger
  value calls using analytics and enforcement revisions separately.
- GatewayAdministration::status supplies the typed GatewayStatusView through
  HTTP, the shared Rust Gateway client, the Python and TypeScript wrappers,
  CLI status, and MCP gateway.get_status. All these surfaces reuse the server
  owner and the existing permission/error machinery.
- Gateway's production browser journey runs the built BFF, invokes the real
  server/local provider, reads actual gateway.calls, saves through public
  administration, and follows the existing Secrets owner in both directions.
  Detailed mock fidelity and per-interaction query accounting are assigned
  separately; this report does not substitute for those reports.

CodeGraph was consulted before source tracing. Its two queries returned
unrelated files rather than the specifically requested new Rust journey
symbols; direct source/diff inspection covered those omitted files.

## Coverage and evidence assessment

REQ-017 / S01a: the Rust status journey asserts one successful and one refused
call as two actual Bifrost rows, with no payload, correct attempt counts,
usage presence/absence and stable refusal code. The server capture-slot test
also exercises a successful metadata-only call while every reservable slot
is held and asserts completion before its short deadline. This establishes
the important difference between metadata recording and payload reservation.
S01b has direct server assertions for failed payload storage/deadline work
keeping a metadata row; provider stream tests distinguish actual content from
lifecycle events. Existing server streaming/cancellation tests inspect
terminal call rows. The newly supplied TS streaming journey checks the public
status recording count after fully consuming the stream.

REQ-017 / S01c: the production paths connect shedding to tenant health in
source, but the supplied tests do not execute that connected failure path.
See B-1. This is missing behavioral proof, not an assertion that the source
necessarily misbehaves.

REQ-017 / S02a-S02b: the capture assertion checks initial/retry/fallback
classification, stable failure category, duration and bounded row projection;
the real invocation test makes a failed attempt and then success, delivering
one call row and two attempt spans. Provider adapter tests assert OpenAI,
Anthropic and Google cache/reasoning/audio normalization. Pricing tests cover
subset subtraction and input-tier selection. These are pure transformation
and accounting assertions at their appropriate owners, supplementing the
actual Gateway-to-Bifrost journeys rather than replacing that path.

REQ-019 / S03a-S03d: the Rust pricing journey uses a real WyrdTestServer,
repository Postgres and a local catalog/provider. It changes the catalog,
observes new analytics versus pinned enforcement revisions, updates policy,
and compares the full immutable sequence of stored costs and provenance.
It also checks last-good revision after 503 and tenant override precedence.
The second journey executes an unpriced model before and after adding a
budget, asserting admitted-unpriced versus refused and the stored outcome.
The SQL test checks deduplication, pinned persistence and operator-only
access. These are meaningful connected assertions. Final acceptance also
depends on the separately assigned persistent-data/hot-path assessment.

REQ-018 / S04a-S04b: status is a typed public server capability, rather than
UI-derived enforcement. Rust/Python tests assert the consumed request limit,
zero remaining allowance, reset and stable refusal reason. MCP compares its
price view with HTTP and checks reader denial; CLI checks its JSON status and
reader denial. TS verifies the public status wrapper and metadata count.
The production browser test reads real unpriced/known-cost populations,
compares exact p95 against the actual recorded latencies, saves price,
limits and budgets, verifies their committed server state and preservation
of the other sections, and verifies an unauthorized direct form submission
does not mutate governance. The accepted ruling deliberately leaves
consumed/remaining/reset columns out of the mock's Limits card; their absence
is not a finding.

REQ-001, REQ-018 / S05a-S05b: the production browser journey follows the real
credential identity to Secrets and back to the selected deployment. Gateway
does not add a secret form/store/readback. Existing Secrets lifecycle remains
the owner; the new interaction is the contextual link/highlight, not another
credential lifecycle. The journey captures both modes at 1440 and 390 and
asserts the whole page does not overflow horizontally. Visual equivalence
and the 15 accepted differences need the separate mock assessment. The
280px Controls select cap is explicitly accepted by the current request.

REQ-030: source inspection confirms the status contract in wyrd-spec, shared
Rust client method, PyO3 method/package exports/authored stub, native TS
method/wrapper/generated shape, CLI command, HTTP OpenAPI handler and MCP
catalog/dispatch. Owning architecture changes describe metadata independence,
pricing revisions and status; the migration is deployment-wide reference
data through OperatorPool, not a tenant RLS exception. Generated and scoped
check execution still require adequate recorded evidence; see B-2. No new
Card kind, compatibility route or alternate durable client owner was found
in these projections.

## Proposed findings for independent validation

### B-1 — EVIDENCE_GAP: connected metadata shedding and public loss health

Authority: REQ-017; TASK-005 S01c; AGENTS.md Testing rule 1; revised
task-review evidence rules.

Locations: TASK-005-gateway.md:94-109;
crates/wyrd/wyrd-server/src/components/gateway/recorder.rs:70;
crates/wyrd/wyrd-server/src/components/gateway/pg_invocation_tests.rs:3853
and :3958; sdks/wyrd-sdk-rust/tests/integration/gateway_inference/status.rs:156.

Starting condition and trigger: a tenant makes a successful metadata-only
Gateway call while the existing outbox cannot accept its metadata row.
Expected proof: the successful answer remains unchanged and does not wait
for recording capacity, while the tenant can observe the lost-row health
through the production owner/status path; another tenant's health is intact.

Actual evidence: large_items_shed_on_bytes_before_items exercises the generic
outbox; recording_counts_are_per_tenant manually calls recorder.dropped;
the status journey asserts only `(staged, dropped) == (2, 0)`. The
capture-slot test reserves payload capacity but still delivers the metadata
row. The unavailable-Scribe invocation test asserts successful response but
does not assert recording loss/health. None executes a shed Gateway metadata
row and observes its health. Independent unit proofs do not establish that
the call, stage result, recorder and public status remain connected during
the explicit saturation failure scenario.

Consequence: the required visible-loss/unchanged-success behavior can regress
at its integration seam with every supplied assertion still passing.

Smallest correction: reuse the existing invocation/outbox test controls and
status owner to exercise actual metadata rejection, assert the call's
successful result and absence of capacity waiting, and observe tenant-scoped
loss/reason/time through status. Supply a focused server/SDK journey proving
the user-visible result. A lower-tier seam test may cover deterministic
capacity injection; no new production recording API or queue is justified.
Existing valid evidence can close this gap if it already exercises those
assertions. No production defect is presumed.

### B-2 — EVIDENCE_GAP: required focused execution records are incomplete

Authority: revised TESTING.md, Named tests; changes/spec-driven-development.md,
Test command precision; REQ-030 and task verification/handoff.

Locations: TASK-005-gateway.md:72, :92, :109, :125 and pricing evidence entries.

Starting condition and trigger: acceptance relies on the specifically named
new/changed tests. Expected evidence includes their actual exact focused
selection and result, under the repository setup wrapper when needed.

Actual evidence: Rust status/pricing, server, spec, adapter and outbox tests
are named but commands select whole packages/modules such as
`test(/^gateway_inference::/)`, `test(/components::gateway::/)` and
`test(/gateway/)`, or simply the whole gateway library. Python and TS
commands select the file rather than the named test. MCP, CLI and the browser
journey do include exact focused selectors. The task lists codegen and
tenant-isolation checks as owning lanes but does not record their final
candidate-equivalent successful results; the tenant-isolation diagnosis alone
does not establish its green execution.

Consequence: the explicit test-selection/evidence gate has not been met, even
though the supplied batch results are useful behavioral evidence. This does
not demand historical RED or deny the reported batch passes.

Smallest correction: attach existing candidate-equivalent exact focused
results if available, or run the narrow exact selections for the named tests
and record results, plus the affected required projection/boundary checks.
Reuse native artifacts and combine exact nextest expressions in one command;
do not rerun broad suites or alter production to manufacture evidence.

### B-3 — VIOLATION: new Rust default methods omit mandatory rustdoc

Authority: AGENTS.md Code (every new/changed Rust item needs rustdoc; missing
rustdoc blocks merge); agent_docs/rust.md Rustdoc.

Locations: crates/wyrd/wyrd-server/src/components/gateway/recorder.rs:27
(GatewayRecorder::default), and
crates/wyrd/wyrd-server/src/config.rs:3097
(GatewayPriceCatalogConfig::default).

The candidate introduces both methods without rustdoc. Their public owner
types are documented, but the explicit per-item gate also covers methods.
The correction is local documentation of the empty recording state and
default catalog configuration respectively, with no behavior or test churn.
This is a mandatory documentation correction, not a proposed abstraction or
style redesign.

## Verification limits and evidence correspondence

The task's b7a41d7be evidence is not dismissed as stale: direct
`git diff b7a41d7be 6799e991c` changes only implementation-plan.md and
TASK-005-gateway.md. Production and assertion sources are identical, so those
recorded passes carry forward where their assertions prove the claim.

No Cargo command was launched in this scope, to preserve the shared build
serialization. The orchestrating environment check reports Docker socket
access denied, preventing Postgres-backed reruns. This setup limitation is
not a product defect and does not invalidate supplied passing evidence.
It also cannot supply assertions missing from the existing tests.

The proposed findings require independent validation before retention.
Detailed UI/mock/query and persistent-data specialist coverage must be
reconciled into the final verdict; this report alone is not task acceptance.
