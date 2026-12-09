# TASK-008 r1 findings validation

Verdict recommendation: FIX_REQUIRED.

Subject: base 7a875f1fb6175e4e5a22abfa48f640a7895b157f; candidate fbd2d725663449ade9a33256917d9b1b27e1b25c; approved spec revision 4; original task tasks/TASK-008-rum.md. Reviewed the cumulative two-commit diff. Independently verified that ad331ad9a to this candidate changes only task evidence, so the recorded final production/test executions remain applicable. No source or tests were changed.

Applied the maintainer-worktree revised task-review skill, TESTING.md, implementation-execution.md and spec-driven-development.md; current external implementation-plan.md Orchestrator decisions; root/nested AGENTS.md; maintainer style; approved spec; original task; applicable Browser RUM, Bifrost and security authority; and wyrd-ui skill. CodeGraph preceded source tracing; uncovered source was read directly. Historical RED order is not a gate. No benchmark, new coordination protocol, durable resolution queue, usage dimension or aged-ingest fixture is required.

Completed discovery reports independently reconciled: task-review-behavior.md, task-review-domain.md and task-review-ui-browser.md. Primary coverage includes contracts, clients, CLI, integration and repository rules; domain coverage includes tenancy, ingest, storage, source maps, accounting and waits; browser/UI coverage includes instrumentation, host controls, interactions, presentation and reads. These boundaries provide the required expertise. Additional invariant/system/repo/maintainer reviewers would duplicate covered work rather than fill a material gap. The validator independently traced each retained proposal and requirement coverage. The validator-originated stopped-lifecycle issue received a separate focused source/executable check in the UI/browser report before retention; the reused-XHR proposal received independent source validation here.

## Retained findings

### FIND-TASK-008-1 — INCORRECT — stopped collection still delivers on page lifecycle events

Source proposal UI-BROWSER-01: CONFIRMED by separate focused validation.
Authority: REQ-027 and S02b; the public stop contract says collection and delivery stop while queued events stay.
Location: sdks/wyrd-sdk-ts/wyrd/src/browser.ts:513–525, 736–741, 778–784.
A started collector queues an action, then the host calls stop and the user hides/leaves the page. Lifecycle handlers call deliver(true) regardless of state; deliver drains/posts the queue while diagnostics remain stopped. This defeats a supported application pause/consent decision. The separately executed current-source harness records stopped/queued=1/sent=0 before pagehide and stopped/queued=0/delivered=1/sent=1 afterwards. Independent source tracing confirms the missing state guard; this is not an assertion about cancelling a request already sent.
Smallest correction: enforce paused delivery at the existing delivery owner, covering lifecycle/timer entry points. Preserve queued data, start/resume and clear. Closure: both hidden visibilitychange and pagehide send nothing while stopped; resume sends retained events once and clear prevents later delivery, using focused units and the existing real-browser relay journey.

### FIND-TASK-008-2 — INCORRECT — reused XHR emits phantom resources

Source proposal UI-BROWSER-02: CONFIRMED.
Authority: REQ-027 XHR collection and REQ-028 accurate performance exploration; S02a.
Location: sdks/wyrd-sdk-ts/wyrd/src/browser.ts:697–714.
Reusing one completed XMLHttpRequest for another open/send is supported browser behavior. Every send installs permanent abort/loadend listeners. The old closure retains the prior URL/start/trace while reading the new request's status; the second completion emits both old and new resources. The focused reproduction emits first, first, second. Independent source validation confirms listener accumulation and fresh event IDs, which server deduplication cannot repair. Counts, durations and trace links become incorrect.
Smallest correction: retire per-request listeners at settlement/reopen in the existing instrumentation owner without removing application listeners. Closure: real XHR reuse for repeated success and abort followed by success produces one accurate resource per request, with correct outcome and trace, through focused unit and existing browser relay coverage.

### FIND-TASK-008-3 — INCORRECT — source lifecycle expiry hides the retained error behind a 503

Source proposal DOMAIN-1: CONFIRMED.
Authority: REQ-028/029, S05a and Browser RUM authority require unavailable mapping after earlier source expiry while retaining the original error.
Location: crates/wyrd/wyrd-server/src/components/rum/service.rs:995–1003, 1093–1106; crates/wyrd/wyrd-storage/src/handle.rs::get_object_bounded.
A matching map remains indexed after supported object lifecycle cleanup removes its object. Opening the error calls get_object_bounded, whose typed ObjectNotFound is propagated as service unavailability before the mapping-status fallback. The whole error read fails, including for an event-only analyst. The existing delete_source test tombstones the index first and skips this failing path, so it does not refute the defect. Independent storage/error-source tracing confirms missing-object classification exists.
Smallest correction: distinguish an absent/expired artifact at the existing resolver/storage boundary and return the preserved error with honest unavailable mapping; preserve genuine backend-outage handling. Closure: remove the private map through the actual cleanup/storage boundary while leaving the index, then read the retained error as source and event-only readers. No hidden map copy is permitted.

### FIND-TASK-008-4 — MISSING — source decoding/resolution executes inline on request workers

Source proposal DOMAIN-3: CONFIRMED with bounded correction.
Authority: REQ-029 explicitly requires bounded background resolution; repository performance rules keep expensive CPU work off latency-sensitive workers.
Location: crates/wyrd/wyrd-server/src/components/rum/service.rs:515, 995–1003, 1085–1103; source_map.rs:111–199.
An ordinary error with substantial uploaded maps causes every read to retrieve and synchronously decode complete mappings on the async request worker, including for event-only readers. Maps may be 32 MiB each and a stack can reference multiple maps; upload decoding is inline too. There is no bounded background dispatch or whole-resolution admission limit. This repeats CPU/allocation work under concurrent reads instead of meeting the approved execution boundary. The candidate's newly added read-time architecture description does not establish approval to remove the spec's explicit bound/background promise.
Smallest correction: use bounded background execution/offload at the existing RUM owner for expensive parsing/resolution while preserving identity matching, original stack, late-map behavior and expiry. This finding does not require a durable queue, persisted resolution cache, generic framework or new coordination protocol. Closure: focused execution-bound proof plus the existing late/mismatched/expired-map journeys. A decision to remove the approved background requirement belongs to specification authority, not implementation evidence.

### FIND-TASK-008-5 — EVIDENCE_GAP — configured source retention is represented only by manual deletion

Source proposal DOMAIN-4: CONFIRMED as proof gap, not an established missing policy service.
Authority: REQ-028/029 and S05a require configured source-artifact policy through the existing inventory/storage cleanup owner.
Location: tasks/TASK-008-rum.md S05a; components/rum/service.rs upload_source/record/delete_source; crates/wyrd/wyrd-storage/src/sweeper.rs:171–183; docs/src/content/docs/reference/browser-rum.md source/retention claims.
The supplied artifact proof invokes delete_source directly. ObjectFact/ObjectIntake establish inventory/accounting; the inspected sweeper reclaims expired multipart/control state. Neither proves policy configuration reaching cleanup of completed RUM maps. Required policy-driven expiry followed by unavailable mapping therefore lacks credible connected evidence, independently of the missing-object defect.
Smallest correction: identify, document and exercise the actual supported artifact lifecycle configuration and cleanup owner. If bucket lifecycle is that owner, precise configuration guidance and a bounded real-storage seam proving removal and subsequent retained-error behavior suffice. No new policy engine is prescribed; production changes are required only if the real owner connection is absent. Manual DELETE remains useful separate proof.

### FIND-TASK-008-6 — EVIDENCE_GAP — actual Bifrost execution count lacks its mandatory regression assertion

Source proposal DOMAIN-2: CONFIRMED.
Authority: implementation-plan.md Maintainer hard rules 2026-11-25 item 2 and explicit review criterion 2.
Location: components/rum/sql.rs:142–205; wyrd-ui/src/lib/ui-rum.integration.test.ts:375–418; actual query dispatch in components/rum/service.rs::query and read callers.
The SQL test counts locally constructed statement strings. The browser journey counts BFF HTTP requests. Adding another self.query execution inside a handler leaves both assertions green while increasing actual page query fan-out. The required execution-count property is consequently not pinned at its boundary. This is a mandatory proof gap, not a claim that present execution counts exceed the audited values.
Smallest correction: reuse existing query/telemetry test instrumentation in focused read journeys to assert actual executions for tab/range and drawer flows. Keep instrumentation local; no production query framework or broad suite is required.

### FIND-TASK-008-7 — VIOLATION — Python fixed wire contracts are erased

Source proposal B-02: CONFIRMED.
Authority: REQ-030, Python AGENTS.md precise authored stubs, and maintainer-style types-as-contract rule.
Location: sdks/wyrd-sdk-python/python/wyrd/rum/__init__.pyi:5, 47, 144, 166, 202–259.
The closed batch accepts Mapping[str, Any]; five fixed read DTOs return JsonDict=dict[str, Any]; closed identity/range shapes have broad fallbacks, and total=False makes required source identity release optional. A consumer cannot statically inspect units, nullable p75 or permission-dependent frames; a missing release passes typing. Docstrings naming Rust types do not provide their Python projection. Independent comparison against serde request/result types confirms these are closed contracts, not open document fields.
Smallest correction: author the new fixed input/result TypedDicts and tagged unions with precise required/optional/null semantics, using existing stubs and typecheck owner. Keep Any only at genuinely open wire fields. Closure: focused valid/invalid typing examples, affected stub/export and type checks; no model framework or native runtime rewrite.

### FIND-TASK-008-8 — VIOLATION — required fallible-item Rust documentation is missing

Source proposal B-01: CONFIRMED as one bounded mandatory documentation correction.
Authority: root AGENTS.md requires # Errors on every changed fallible Rust item and blocks merge on missing rustdoc; current plan repeats the gate.
Locations independently checked: crates/shared/wyrd-client/src/rum.rs:234,245,261; components/rum/routes.rs:59,70,79; wyrd-spec/src/rum.rs:74,91,102,114. The same omission occurs in server service helpers listed by the primary report.
These introduced fallible helpers describe their operation without the required error sections, leaving refusal/availability behavior to source reconstruction. Public methods having error documentation and a passing lint run do not satisfy this explicit per-item rule.
Smallest correction: add accurate bounded error documentation to changed fallible RUM items at their existing owners, including the repeated server-helper omissions. Closure is source inspection plus affected format/lint checks. No runtime code changes, new checker or unrelated documentation sweep is needed.

## Query audit reconciliation

Independently traced the load, BFF transport, server methods, SQL and query dispatch. Empty tenant performs zero Bifrost executions; sessions and errors one each; performance three concurrent executions; session/error drawer from its corresponding tab two; drawer on performance four; closing a drawer returns to the tab count. Application listing is Postgres. Explicit application loads run independent work concurrently; default application selection necessarily waits for listing. Every statement restricts application and a half-open ingested_at range; tenant authority comes from the tenant-bound execution capability. No per-row Bifrost N+1, missing pruning predicate or approximate aggregate was found. Aggregation/windowing is SQL; summing grouped coverage counts is exact presentation assembly.

Performance's three scans have different row domains and result shapes, including latest-vital windowing, sample/support groups and resource percentiles. Combining them would require additional polymorphic SQL/decoding machinery; no source-backed smaller behavior-preserving correction justifies another blocking finding under proportionality. Drawer navigation conventionally reloads its base list. Source-map object reads are serial and can repeat decoding; the bounded-background correction addresses this owner without prescribing unbounded concurrency. No optional performance refactor is retained. FIND-TASK-008-6 is the mandatory execution-count proof gap.

## Coverage reconciliation for the verdict matrix

| Existing references | Implementation and credible proof | Status |
| --- | --- | --- |
| REQ-028 S01a–b | Ingest context/receipt/Scribe owner; real SDK/server/Bifrost assertions of exact Service dimensions, rejection/no mutation, retry/replay and stored-once rows; public Rust/Python/TypeScript journeys | PASS |
| REQ-027 S02a | Browser-safe entry, actual Chromium relay/server fixture, navigation/fetch/XHR/error/action/vital assertions; resource hook fails reused-XHR case | FAIL — FIND-TASK-008-2 |
| REQ-027 S02b | Start/stop/clear/sample/filter/redaction assertions and bounded unit coverage; separate stopped lifecycle reproduction | FAIL — FIND-TASK-008-1 |
| REQ-027 S02c | Queue/retry identity, recovery/exhaustion, unsupported vital units/coverage and latest-sample assertions at unit plus real relay tiers | PASS |
| REQ-028 S03a | Allowed traceparent recorded with resource identity, third-party absence, real backend continuation and authorized Observe link | PASS |
| REQ-028 S03b | Real saved analytics chart consumes RUM exact-Service population; viewer refusal and nonempty platform stream excludes marker/session | PASS |
| REQ-029 S04a–c | Scoped real uploads, CLI injection/upload, exact/mismatched/late identity, preserved stacks and private frames; resolution execution boundary fails | FAIL — FIND-TASK-008-4 |
| REQ-001/028/029 S05a | TENANT declaration, policy set/clear and inherited generic hourly Forge proof support event expiry/no default; manual map deletion is proven but configured map expiry lacks proof and missing-object reads fail | FAIL — FIND-TASK-008-3,5 |
| REQ-001/028/029 S05b | Existing idioms, URL state, setup guidance; real empty/missing/denied/populated session/error/performance flows; supplied light/dark desktop/narrow captures | PASS for presentation/setup; query proof tracked below |
| REQ-001/028/029 S05c | Exact source-map ObjectContent and deletion totals, OtherManaged lower bound plus exhaustive mapping, stored-once events and inherited Scribe/meter proof | PASS |
| Maintainer query hard rule | Actual counts/pruning/exactness/concurrency independently reconstructed; generated-string and HTTP counts do not observe executions | FAIL — FIND-TASK-008-6 |
| REQ-030/repository gates | Shared contracts/routes/SDK/CLI/table/migrations/generators/docs ship together; fixed Python projection and required Rust item documentation incomplete | FAIL — FIND-TASK-008-7,8 |

No approved RUM mock exists; no layout mismatch is inferred from that absence. Generic table-expiry composition is sufficient without fabricating old server-stamped RUM ingest. The mixed OtherManaged lower bound is honest and supported by the owning fence/meter integration; no exact-isolated-source framework is required. No additional retained finding arises from TDD order, benchmarks or out-of-window idempotency.

## Execution and limits

Inspected the recorded real Rust RUM/CLI, Python, TypeScript, Chromium relay, expiration and owner-unit assertions/results. Production/test source matches the recorded final candidate. The supplied exact-candidate lint log ends exit 0. Full journeys and screenshot renders were not independently rerun here. UI scope's fresh source-current in-process reproductions succeeded; they confirm the two defects but do not replace required real-browser closure. Its normal mise state path was read-only; using temporary state/cache allowed mise exec, but installed tooling/build outputs in the external warm worktree could not be mutated. These setup limits are not product findings. No speculative gate failure was inferred from them.

All eight retained findings have independent source support, settled authority and bounded corrections. No selected reviewer/report is missing and no unresolved material contract ambiguity prevents returning FIX_REQUIRED. No prior remediation round exists.
