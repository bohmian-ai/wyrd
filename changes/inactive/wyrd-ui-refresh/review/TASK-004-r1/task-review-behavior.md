# TASK-004 behavioral review

Subject: detached candidate 34e9401cf19acca6fc9cc3745f428a412f081f86 against cumulative base 0fcf7c6daae6c28d482b2894379af68d754213e8. Source was inspected through the two-commit diff and current caller/consumer paths. Approved authority is SPEC-wyrd-ui-refresh revision 4. The task's revision-2 metadata does not narrow that authority. This is a first review.

The revised review skill and TESTING.md, changes/implementation-execution.md, and changes/spec-driven-development.md from the maintainer-designated worktree govern proof. Historical RED ordering is not assessed. Root and SDK AGENTS.md, agent_docs/maintainer-style.md, agent_docs/rust.md, agent_docs/errors.md, agent_docs/agent-surfaces.md, the packet spec/design/plan, and the changed owning architecture sections were consulted. S05b physical expiry and configured retention consumption await TASK-009; that integration dependency is not an implementation finding here.

## Scope and navigation

Primary coverage follows accepted rows through meter, staged records, publication, delivery, authorized HTTP reads, public Rust/Python/TypeScript/MCP consumers, and assertion boundaries. SQL custody/recovery/accounting and UI/mock/query auditing have separate specialist assignments. Their reports must close those boundaries; this report does not substitute for them.

The main source chain is vala-bifrost-redux/src/usage.rs, scribe/member_stager.rs, hot_stage.rs, claim_publication.rs and file_list_writer.rs; vala-sql/src/queries/usage.rs; wyrd-server/src/components/usage/{projector,service,routes}.rs and components/storage/{inventory,routes}.rs; shared/wyrd-client/src/usage.rs; the SDK public projections; and wyrd-server/src/mcp/usage.rs. Consumers inspected include wyrd-testing/tests/bifrost/scribe/usage.rs, the Card completion route journey, MCP usage.rs, and both language integration usage files.

## Coverage observations for the reconciled verdict matrix

- REQ-012, S01a-c: the scalar, recursive-container, encoded/slice, Variant, managed-column, closed-source and object-content assertions are substantive pure-owner tests. The real Rust HTTP journey accepts a known 30-byte, three-row batch and checks its eventual custom-data count once. Separate specialist evidence is required for meter edge correctness and persistent custody.
- REQ-013, S02a-c: the known-size journey exercises normal admitted appends before any projector tick; the recovery journey retires both batches' WAL, restarts against retained staging, injects an ambiguous publication, and asserts exactly 60 bytes/six rows. Metering is in the existing background member stager; no append/WAL/admission files change. The publication and recovery specialist must close the durable identity audit.
- REQ-014, S03a-b: the Card route journey retries completion and checks object-content length once. The initially suspected actor-change conflict is negated by the version-8 retry branch, as recorded below. Other physical rewrite and receipt-lifecycle claims need the selected specialist's evidence.
- REQ-015, S04a-d: task evidence names real custody, lease takeover and unresolved-receipt checks, and the source connects persisted deliveries to the existing keyed outbox writer. Their failure/recovery sufficiency is reserved to the assigned specialist.
- REQ-016, S05a-c: the Rust HTTP journey has nonzero exact hourly counts, isolation, no-grant refusal, invalid range, separate storage and backlog assertions. The late-hour journey checks 42 bytes/two rows in the original hour. Non-Rust journeys exercise real servers but lack controlled nonzero input; daily production query coverage checks query count rather than exact sums (BEH-03). Freshness reads only published contributions; see the independently assigned accounting report for accepted-but-unpublished dwell. Cutoff/legacy staged evidence is useful; S05b expiry remains deferred as instructed.
- REQ-001 and S05d: UI source, mock parity, actual browser proof and responsiveness are reserved to the UI specialist. Fixture UI checks are not treated here as browser journey evidence.
- REQ-030: HTTP routing, schemas/generator roots, Python native registration/public module/stub, TypeScript native registration/generated declarations/wrapper and MCP discovery/dispatch are connected. The public Rust SDK projection is absent (BEH-02). Public contract prose contradicts the shipped read in two places (BEH-04).

## Proposed findings

### BEH-01 — Attribution-conflict hypothesis rejected during discovery

A same-upload completion by another authorized principal was traced because the inventory retains current caller attribution. This is not retained as a finding: ObjectIntake::batch_key uses uuid::Builder::from_custom_bytes, producing a version-8 identity. preprocess.rs:501-510 recognizes that identity as content-derived, and prepare_slice at :829-831 deliberately gives it the empty logical digest. The principal-byte comparison therefore does not cause the proposed conflict. Existing actor auditing and permissions remain applicable. No remediation is requested for this hypothesis.

### BEH-02 — The first-class Rust SDK does not expose Usage

Classification: MISSING. Authority: REQ-030 connected delivery and preservation of first-class SDK ownership; root AGENTS.md client/server rule; task S05a and the task's server/client scope.

Location: sdks/wyrd-sdk-rust/src/lib.rs:129-133, with the newly added shared/wyrd-client/src/lib.rs:34 and :45 exports.

Starting state and trigger: a Rust application depends on the supported wyrd-ai package and attempts to read the same tenant Usage that Python and TypeScript can read. Expected: the public Rust SDK exposes the thin shared handle and its wire types. Actual: the SDK has an explicit enumerated re-export list, not a wildcard; neither Usage nor usage is in it. The shared client addition does not make it available from wyrd_ai. Existing usage journeys import wyrd_client::usage directly, so they cannot detect the omission.

Consequence: the newly delivered capability is unavailable to the public first-class Rust SDK unless an application reaches behind it into the implementation crate. Correction: extend the existing SDK projection with Usage and its public type module, then exercise the supported SDK import in focused proof. No new transport, validation or wrapper owner is needed.

### BEH-03 — Required data-bearing consumer and daily aggregation proof is missing

Classification: EVIDENCE_GAP. Authority: REQ-016 exact UTC hourly/daily sums and sources; REQ-030 shipped consumers; root AGENTS.md testing tier 1 and both SDK AGENTS.md journey requirements; task S05a.

Locations: sdks/wyrd-sdk-python/tests/integration/test_usage.py:41-50; sdks/wyrd-sdk-ts/wyrd/tests/integration/usage.test.ts:18-33; wyrd-mcp/tests/bifrost/mcp/usage.rs:58-100; wyrd-testing/tests/bifrost/scribe/usage.rs:470-515.

Expected proof: accepted data with a known count reaches each shipped language/protocol consumer, and actual daily aggregation preserves the hourly counts/source breakdown. Actual proof: Python and TypeScript read the server but never submit controlled intake; their total assertion only equates the answer to its own sum and accepts an all-zero answer. MCP likewise checks shape/source vocabulary and provisional status without controlled nonzero intake. The substantive Rust known-size journeys request hourly reports. The daily call in the query-count regression is executed but its totals/buckets are not asserted. Pure fold tests and query-count success do not prove the data-bearing daily SQL result or the nonzero SDK/protocol projections.

This is a missing-proof finding, not an assertion that those implementations are incorrect. Smallest correction: extend the existing focused server-backed journeys with controlled accepted input and eventual exact nonzero bucket/source assertions; include a daily read over known hourly deltas and assert exact combined totals. Reuse existing server/persistence fixtures and the same production path; no production change or historical RED is required merely to close proof. Run only those focused language/protocol/owner journeys through repository runners and record candidate-bound results.

### BEH-04 — Public read descriptions contradict the wire contract

Classification: INCORRECT. Authority: REQ-030 typed, literal machine-consumer contracts; agent_docs/agent-surfaces.md Tool contracts and SDK public documentation rules.

Locations: wyrd-server/src/mcp/usage.rs:31-32; sdks/wyrd-sdk-python/python/wyrd/usage/__init__.pyi:136-139.

Starting conditions and trigger: an agent consults usage.read's advertised description, or a Python developer follows Usage.read's public documentation and omits granularity. Expected: descriptions agree with UsageReport and the default UsageGranularity. Actual: the MCP descriptor says retained storage is not part of this read, but every successful read includes storage and measures it through UsageReports::storage. The Python method says hour is the default, but UsageGranularity::Day is the serde default and the same stub's type-level query prose correctly says day. An agent can miss an available result and a Python caller can consume daily buckets believing they are hourly.

Smallest correction: fix these two descriptions at their existing owners to match the already-settled wire contract. Do not alter behavior or generate a second schema. Descriptor/source parity review is sufficient; exercise the existing default-granularity read if adding an assertion in BEH-03.

### BEH-05 — New Rust items miss the explicit mandatory rustdoc gate

Classification: VIOLATION. Authority: root AGENTS.md Code (missing rustdoc blocks merge) and agent_docs/rust.md Rustdoc, including private and test helpers and Errors on fallible functions.

Exact examples: wyrd-spec/src/usage.rs:306 at and :312 query have no rustdoc; wyrd-server/src/components/usage/service.rs:353 at has none; vala-bifrost-redux/src/usage/tests.rs:24 tenant and :30 dataset have none. New fallible meter helpers usage.rs:243 ingestion_hours, :269 object_intake, :416 child_sizes, :441 add_list and :458 add_runs lack the required Errors section. This is an explicit merge gate, not a subjective documentation preference; public missing_docs lint does not cover these private items.

Smallest correction: add intent/invariant documentation and applicable error/panic behavior to the newly added or materially modified Rust items, bounded to this task's changed code. Do not document untouched code or change implementation to satisfy it. Review the corrected changed items and rerun the affected existing format/lint checks.

## Verification and limits

The implementer supplied scenario-bound PASS records for the focused Rust, SQL, storage, Python, TypeScript and MCP checks plus scoped format/lint/codegen checks. This report inspected the actual assertions rather than treating those names as proof. It did not rerun Cargo while the coordinator owns shared build scheduling. Docker CLI exists but the test Postgres socket is inaccessible in this review sandbox; setup failure is not a product finding. No benchmark is required by this packet and none was run. git diff --check 0fcf7c6da 34e9401cf passed. No source or tests were edited; this report is the only owned write.

The proposed findings require fresh independent validation before retention. Specialist reports remain necessary for the assigned SQL/recovery and UI/mock/query boundaries. No final task verdict is asserted by this discovery report.
