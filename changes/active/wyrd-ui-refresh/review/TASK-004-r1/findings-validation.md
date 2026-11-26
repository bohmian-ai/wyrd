# TASK-004 findings validation

Subject: base `0fcf7c6daae6c28d482b2894379af68d754213e8`; candidate `34e9401cf19acca6fc9cc3745f428a412f081f86`; SPEC-wyrd-ui-refresh revision 4. Validation inspected the cumulative two-dot diff, current producers and consumers, all three discovery reports and their actual assertion locations. Candidate source was not changed.

All retained findings below are blocking within settled approved behavior. Source inspection establishes implementation defects and explicit documentation gates; missing executable assertions are classified separately. Supplied execution results are not represented as independently rerun. There are no validator-origin findings awaiting independent source checking.

## Proposal reconciliation

| Discovery proposal | Validation | Retained ID or disposition |
|---|---|---|
| DOMAIN-01 and DOMAIN-03 | REVISED | FIND-TASK-004-1; consolidate reliance on finite Scribe retry history, retaining both distinct replay paths and closure cases |
| DOMAIN-02 | CONFIRMED | FIND-TASK-004-2 |
| DOMAIN-04 | CONFIRMED | FIND-TASK-004-3 |
| BEH-02 | CONFIRMED | FIND-TASK-004-4 |
| BEH-03 | CONFIRMED | FIND-TASK-004-5 |
| BEH-04 | CONFIRMED | FIND-TASK-004-6 |
| BEH-05 | CONFIRMED | FIND-TASK-004-7; corrected helper line locations below |
| UI-001 | CONFIRMED | FIND-TASK-004-8 |
| UI-002 | CONFIRMED | FIND-TASK-004-9 |
| UI-003 | REVISED | FIND-TASK-004-10; required cold snapshot enumeration is not itself forbidden |
| UI-004 | CONFIRMED | FIND-TASK-004-11 |
| BEH-01 | REJECTED | ObjectIntake::batch_key creates a custom version-8 UUID, and scribe/preprocess.rs:508,828-831 uses an empty logical digest and length for this key. The alleged correlation-field digest conflict does not follow. Current attribution changing alone is insufficient evidence of the proposed regression. The primary report now records its withdrawal. No remediation derives from it. |

## FIND-TASK-004-1 — INCORRECT: once-only intake outlives its only deduplication custody

Authority: REQ-012, REQ-014 and REQ-015; design/usage.md:100-112,161-167 requires durable duplicate completion resolution and compact resolved delivery identity until reoffers are impossible.

Locations: `crates/wyrd/wyrd-server/src/components/storage/routes.rs:282-304`; `crates/wyrd/wyrd-server/src/scribe_outbox.rs:1625-1631`; `crates/vala/vala-sql/src/queries/scribe_batch_commits.rs:411-429,528-547`; `crates/vala/vala-sql/src/queries/usage.rs:339-374`; `crates/wyrd/wyrd-server/src/components/usage/projector.rs:132-167`; `crates/vala/vala-bifrost-redux/src/usage.rs:227-235,269-292`.

Two supported triggers expose the same insufficient custody boundary:

- A File/Card upload completes and its inventory publishes. After ordinary receipt history expires and cleanup removes its storage.objects batch receipt, the caller repeats completion for the same retained upload. `wyrd-storage/src/service.rs:568-583` explicitly accepts Completed status without a corresponding replay deadline. Every completion still creates Some(ObjectIntake), and the meter charges every accepted completed row carrying that identity. The upload ID remains stable, but the only intake fence was the now-removed Scribe receipt. This retry charges the same object content again.
- A projector holds an owned claimed delivery and is delayed before offering it. A replica takes over after the lease, records and checkpoints the delivery. Complete removes both delivery and contributions; cleanup then stops protecting its usage_hourly receipt. If the original sender resumes after receipt removal, deliver accepts its held body without a resolution/lease check and creates another append under the forgotten identity. Its 30-second ACK timeout does not prove that all earlier offers are cancelled; it starts only inside deliver and is not a durable stale-offer fence.

Expected: neither reconciliation nor a delayed original offer adds intake. Actual: finite retry history can be the last remaining identity record while supported reoffers remain possible. The default history is one hour or 10,000 newest identities, subject to existing WAL handoff safety. Handoff proves data custody, not impossibility of either application-level reoffer.

Independent source validation traced completed-upload replay through the fact constructor, version-8 batch key and meter, and delivery takeover through owned bodies, complete and receipt cleanup. Immediate object replay and takeover tests retain receipts. The cleanup test proves protection only while delivery remains unresolved. These assertions do not cover either post-cleanup offer.

Consequence: exact ingress and object counts can increase without new intake. Smallest correction: establish durable new-intake/reconciliation and resolved-delivery identity custody at the existing ObjectInventory/completion and usage custody/receipt owners. Preserve identities until their actual reoffer sources are retired or durably fenced. Preserve separate identical-content submissions as new intake, tenant separation and existing ACK boundaries. Do not retain full request payloads/WAL forever or add a second collector. Closure requires both real completion → eligible receipt cleanup → completion replay and takeover/checkpoint → eligible cleanup → stale original offer, with unchanged totals, plus a distinct new-upload positive case.

## FIND-TASK-004-2 — MISSING: retained Gateway binary intake bypasses ObjectInventory

Authority: REQ-012 and REQ-014; design/usage.md:114-120 explicitly includes newly captured binary content and uncovered durable object producers.

Location: `crates/wyrd/wyrd-server/src/components/gateway/capture.rs:633-635,803-825`; shared intake recognition at `crates/vala/vala-bifrost-redux/src/usage.rs:208,232-235,269-292`.

Starting condition and trigger: an existing capture policy retains supported binary content from a Gateway call. PayloadObjects::persist writes and verifies a tenant-qualified object and the call publishes references. Expected: its logical completion reaches ObjectInventory and the common meter once. Actual: the producer performs only storage reads/writes; it never creates an inventory intake. The metered call row contains the reference metadata, not the referenced opaque content bytes. The object also misses the inventory-derived retained-object measure.

Validation independently inspected PayloadObjects::reference/persist, their capture caller and the object fact/intake producers. Only upload completion constructors supply ObjectIntake. Existing S03a proof covers an uploaded Card artifact, not this expressly included producer.

Consequence: a supported tenant capture flow undercounts retained binary ingress. Smallest correction: connect this durable producer's logical completion to the existing inventory owner with stable new-intake/reconciliation semantics. Preserve asynchronous capture, its failure isolation and physical-copy exclusions; do not hook generic PUT or add an independent meter. Prove known binary length once through real capture/storage/inventory/meter, retry/recovery and tenant isolation.

## FIND-TASK-004-3 — INCORRECT: freshness omits accepted intake before publication

Authority: REQ-016 explicitly includes staging/publication dwell and forbids treating the latest projection as completeness; S05c.

Locations: `crates/vala/vala-sql/src/queries/usage.rs:395-417`; `crates/wyrd/wyrd-server/src/components/usage/service.rs:95-109,139-154`; contribution creation at `crates/vala/vala-bifrost-redux/src/scribe/file_list_writer.rs:561-576`.

Starting condition and trigger: accepted rows from an hour that has just closed remain below ordinary staging/publication targets, or publication is delayed with staged custody intact. Read the closed hour before its first usage contribution publishes. Expected: honest incomplete/provisional freshness covering the unrecorded dwell. Actual: freshness counts only published contributions and min(published_at). With no such row and query.to no later than now, the report returns zero pending and provisional=false. Later projection changes those supposedly settled totals. A previous last_projected_at does not account for this intake.

Validation independently traced the entire freshness SQL and provisional expression to the publication-only producer. The accepted-rows journey at `wyrd-testing/tests/bifrost/scribe/usage.rs:158-177` checks its first report with a range reaching now, then checks backlog only after flush publishes the input. The staged restart test establishes the prepublication state without asserting its freshness. Those tests cannot falsify this defect.

Consequence: a tenant/export consumer can mistake incomplete historical usage for settled zero. Smallest correction: make existing Scribe/staged/publication progress feed conservative usage freshness through recovery and tenant separation. Preserve REQ-013's unchanged incoming append work/ACK and normal seal geometry. Do not use a latest projection timestamp or elapsed wall time as a completeness boundary. Prove a delayed closed-hour read remains incomplete before and across staged recovery, then projects exact original-hour totals; include another tenant's isolation.

## FIND-TASK-004-4 — MISSING: the public Rust SDK omits Usage

Authority: REQ-030 connected delivery, root AGENTS.md first-class SDK/client ownership, S05a.

Locations: `sdks/wyrd-sdk-rust/src/lib.rs:129-133`; new shared exports at `crates/shared/wyrd-client/src/lib.rs:34,45`.

A Rust application depending on the supported wyrd-ai package cannot import the new Usage handle or its usage type module. The SDK enumerates exports and includes neither. The shared client's new public items do not automatically propagate through it; existing usage journeys directly import wyrd_client instead.

Expected: the same thin first-class Rust SDK projection as the other delivered clients. Actual: consumers must bypass that supported package. Independent source validation checked the SDK export list and shared owner. Smallest correction: expose the existing shared handle/types through the existing SDK projection and exercise that public import. No transport, behavior or duplicate wrapper is required.

## FIND-TASK-004-5 — EVIDENCE_GAP: nonzero consumer and exact daily results lack journey assertions

Authority: REQ-016 exact hourly/daily counts and sources, REQ-030, root/SDK AGENTS.md tier-1 proof, S05a.

Locations: `sdks/wyrd-sdk-python/tests/integration/test_usage.py:41-50`; `sdks/wyrd-sdk-ts/wyrd/tests/integration/usage.test.ts:18-33`; `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/usage.rs:60-103`; `crates/wyrd/wyrd-testing/tests/bifrost/scribe/usage.rs:470-515`.

Expected proof: known accepted input reaches the shipped Python, TypeScript and MCP report consumers, and a daily read exactly combines known hourly deltas. Actual proof: the language/protocol journeys read a real server but submit no controlled intake and assert vocabulary/shape or self-consistency that accepts zero totals. The substantive known-size Rust journeys read hourly. The production daily query-count test executes a daily read without asserting any returned total or bucket.

Validation inspected each actual assertion and its setup; passing supplied runs cannot establish unasserted behavior. This is not a claim that projection or daily SQL is wrong. Smallest correction: extend these existing focused journeys with controlled nonzero input and exact bucket/source/count results, including a daily aggregate of known hourly deltas. Reuse the repository server and persistence seams; only tests and valid candidate-bound execution may be needed. No historical RED or production churn is required.

## FIND-TASK-004-6 — INCORRECT: public descriptions disagree with the read contract

Authority: REQ-030, agent_docs/agent-surfaces.md Tool contracts, public SDK documentation rules.

Locations: `crates/wyrd/wyrd-server/src/mcp/usage.rs:31-32`; `sdks/wyrd-sdk-python/python/wyrd/usage/__init__.pyi:136-139`.

An agent reading the advertised descriptor is told retained storage is not part of usage.read, although every successful UsageReport includes and measures storage (`components/usage/service.rs:109,156,166-185`). A Python caller omitting granularity is told hour is the default, although UsageGranularity::Day is the serde default (`crates/wyrd-spec/src/usage.rs:117-126`). The same stub's query-level prose already describes the daily default.

Expected: literal descriptions match the existing result and default. Actual: agents can miss an available result, and developers can interpret daily buckets as hourly. Validation compared the exact prose with the typed default and service. Smallest correction: correct the two descriptions at their current owners; keep behavior and schema unchanged. Content parity is adequate proof, with default-granularity behavior assertion naturally included in the focused read proof.

## FIND-TASK-004-7 — VIOLATION: changed Rust items miss mandatory rustdoc

Authority: root AGENTS.md Code expressly blocks merge for missing rustdoc; agent_docs/rust.md:233-241 includes private/test helpers and Errors on fallible functions.

Validated examples: `crates/wyrd-spec/src/usage.rs:306,312` at/query; `crates/wyrd/wyrd-server/src/components/usage/service.rs:353` at; `crates/vala/vala-bifrost-redux/src/usage/tests.rs:24,30` tenant/dataset have no rustdoc. In the new meter, `usage.rs:243` ingestion_hours, `:269` object_intake, `:416` child_sizes, `:441` add_list and `:458` add_runs have no required Errors section. Their fallible signatures and propagation were checked directly.

Expected: new/materially modified items carry their required intent, invariants and error/panic documentation. Actual: the explicit gate is unmet despite the recorded green public-doc/lint checks, which do not establish private coverage. Smallest correction: document the affected changed items, with Errors/Panics where applicable, and verify the bounded diff plus affected format/lint checks. Do not document untouched code or change behavior to satisfy this gate.

## FIND-TASK-004-8 — DRIFT: adaptive chart units lack the required mock exception

Authority: REQ-001; implementation-plan.md Maintainer hard rule 1 and the standing deviation ruling; approved mock `design/mock/src/admin/Usage.svelte:31,92`.

Location: `crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/usage/+page.svelte:72-76,139`; task mock-difference item 3.

A tenant with a sub-GB daily peak opens Usage. The approved mock uses GB; production chooses bytes/kB/MB. The task explicitly marks this difference awaiting ruling. Data is available to format as GB, no spec rule requires adaptive units, and no recorded ruling authorizes it. Validation compared both source expressions and the ruling record; the specialist also inspected matching light/dark desktop/narrow screenshots showing the adaptive unit.

Expected: the approved axis under the mandatory rule. Actual: an unapproved presentation difference. Smallest correction: restore the approved fixed-GB presentation, or obtain an explicit maintainer ruling before acceptance. No server change is warranted. Prove sub-GB rendering against the reference in both modes.

## FIND-TASK-004-9 — EVIDENCE_GAP: the actual browser/BFF/server journey is unproved

Authority: REQ-030 connected delivery; S05a/c/d; root AGENTS.md tier 1; revised TESTING.md and implementation-plan.md Verification runners distinguish actual UI integration from fixtures.

Location: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts:1374-1456`; absent Usage coverage in the existing UI integration modules.

Expected proof: a signed-in tenant follows the actual host/BFF/server path to a populated Usage report, month/view actions and export, with refusal/outage and interaction read counts asserted. Actual: the cited test directly invokes loadUsage with fabricated browserSession.api and renders fixture props under mocked app state. It has useful component, URL and safe-problem assertions, but bypasses real sessions, navigation and backend. Rust/server proof is disconnected from that browser consumer. Supplied manual images establish appearance, not executable negative/interaction assertions or the identity of the running backend.

Validation inspected the mocked setup and searched the existing integration modules. No actual Usage journey was supplied. This is an evidence gap, not proof of an implementation defect or an environment failure. Smallest correction: add focused Usage coverage to the existing identity-owned UI integration harness using actual accepted/projected data and session/BFF/server results. Cover populated totals/export, month/view requests, authorization/tenant behavior and unavailable accounting. Reuse the existing harness and run its focused selector with repository-managed services; no new production scaffolding or historical RED is required.

## FIND-TASK-004-10 — VIOLATION: avoidable storage catalog N+1 evades the read-count guard

Authority: implementation-plan.md Maintainer hard rule 2 requires removal of N+1/duplicate reads, concurrent independent reads and a query-count regression. The storage source must remain the approved live Iceberg snapshot plus inventory.

Locations: `crates/vala/vala-bifrost-redux/src/catalog/bifrost_catalog.rs:1868-1915`; `crates/wyrd/wyrd-server/src/components/usage/service.rs:166-180`; `crates/wyrd/wyrd-testing/tests/bifrost/scribe/usage.rs:470-515`.

Starting condition and trigger: an ordinary tenant has multiple registered tables and opens Usage or changes month repeatedly. Expected: reuse the existing batched catalog and immutable metadata/manifest mechanisms; the regression protects the implemented read shape. Actual: after enumeration, live_file_bytes calls SqlCatalog::load_table separately for every table and reloads each snapshot's manifest state outside this owner's shared metadata/manifest caches. Eight concurrent tables caps concurrency, not total queries. The two-Oracle metric regression cannot detect this catalog/metadata fan-out.

Validation inspected the new path and the existing alternatives: read_cut/read_cut_cached accept all table references as one set (`bifrost_catalog.rs:495-565`), and the owner reuses immutable metadata and cached_table's shared manifest cache (`:679-765`). Per-table current-snapshot metadata enumeration on a cold snapshot is necessary; the retained finding is the avoidable per-table catalog lookup/repeated unchanged-snapshot loading and missing protection, not a demand for zero cold I/O. Independent table/object inputs already run concurrently. Manifest entries within a table are presently awaited serially.

Consequence: page work grows with avoidable catalog reads and repeated unchanged snapshots while the claimed constant-count test stays green. Smallest correction: reuse the established batched cut/current-metadata and immutable-manifest owner for the exact live-file measure, preserving replacement/deletion semantics and tenant binding. Add focused multi-table/repeated-read protection that observes relevant catalog/metadata work as well as Oracle statements. Do not substitute file_list, old snapshots or a selected-month filter for all-time stored bytes. Do not add a benchmark.

## FIND-TASK-004-11 — DRIFT: Table-to-Chart loses the selected sources

Authority: REQ-001 and mandatory approved-mock interaction fidelity. Mock Usage.svelte owns shown at page lifetime (`:17-21`) and passes it into its conditional chart (`:92`).

Locations: `crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/StackedBars.svelte:55-65`; Usage `+page.svelte:137-159`.

Starting condition and trigger: hide Traces in the legend, switch to Table, then return to Chart. Expected: Traces remains hidden as in the mock. Actual: production stores hidden inside StackedBars; Table removes that component and Chart remounts it with an empty hidden set. Source availability/spec do not require this difference, and it is not in the ruling record.

Validation compared the two ownership/lifetime paths directly. Consequence: an approved view action resets the viewer's comparison selection. Smallest correction: preserve the visibility selection for the page lifetime or preserve the chart instance through the view transition. Keep this presentation state out of server behavior. A focused interaction assertion must hide one source, transition Table → Chart and confirm that source remains unpressed while another remains visible.

## Coverage reconciliation and limits

The selected behavior, domain and UI/query reports cover the task's materially affected boundaries. Independent validation checked the required public Rust consumer, documentation gates, per-surface proof, SQL and replay callers, approved mock source and full read path. No additional boundary specialist is required for an uncovered materially different owner. Exact coverage and query accounting are recorded once in verdict.md.

Physical expiry/configured-retention consumption in S05b depends on TASK-009 and is deliberately UNRESOLVED without a finding. No finding penalizes historical RED, ordering, batching, missing benchmarks or sandbox setup. The source remains the immutable candidate. No prior review findings exist to close.
