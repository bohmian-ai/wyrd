# TASK-008 domain review

Subject: base 7a875f1fb, candidate fbd2d725663449ade9a33256917d9b1b27e1b25c; cumulative two-commit diff. Spec revision 4. Candidate source was not changed. Reports alone are written in the review directory.

Authority read: root AGENTS.md; wyrd-sql/AGENTS.md; maintainer-style; revised task-review skill, TESTING.md, implementation-execution.md and spec-driven-development.md in the maintainer worktree; current implementation-plan.md including Orchestrator decisions and hard rules; spec REQ-027–030 and TASK-008 evidence; architecture Browser RUM, resource/retained visibility, Bifrost managed-write and attribution contracts. The newer testing workflow supersedes historical per-scenario RED mechanics. No benchmark requirement is imposed.

## Scope and inspected flow

Reviewed contracts and production server routes, Rum application/configuration operations, batch validation, Service attribution, receipt claims, Scribe fence and acknowledgement, private source-map upload/index/read/delete, RumSql, managed table registration/expiry, storage inventory and usage integration. Followed the UI load to server reads and inspected the Rust journey assertions and browser read-count assertions. CodeGraph was used before source tracing. SDK/browser/UI presentation coverage belongs to the primary and UI review boundaries.

Tenant state uses TenantConn with forced RLS on all three new Postgres tables. Application mutation/read uses Service-family Card authority; ingest validates release against an exact registered Service and refuses another workload root/rootless restricted credentials. Reads authorize the viewer before the tenant SYSTEM execution, restricted to the RUM table. Source-read is separate from event-read and only gates returned original frames; no sourcesContent is returned. Resolver never fetches stack URLs. No cross-tenant or platform ingestion path was found in this boundary.

Receipt acceptance timestamps survive retries. Event rows carry the exact Service UID as both workload and subject, and the fenced Scribe frame is keyed by application/batch identity. Managed public writes are refused. UsageSource::OtherManaged includes Rum; ObjectIntake identifies source content by artifact UUID, deletion carries no intake. The source-based composition plus the integration assertions supports the recorded once-only event storage and exact source-content totals; the lower-bound OtherManaged assertion alone does not prove exact event metering, but this is honestly recorded and backed by the generic fence/meter owner evidence. No demand for guarantees outside the 24-hour receipt window is warranted.

RumEventsTable declares TENANT expiry with no default/minimum. Its hourly axis is server ingestion time; the CLI policy assertion and generic Forge hourly tests are valid composition evidence for eligibility. They do not demonstrate physical expiry of real RUM rows, which is explicitly recorded. No source-proven defect in that generic table integration was found.

## Independent query audit

Only the new Browser route directly reads RUM Bifrost in this diff. Observe layout gains navigation only. The BFF load starts application listing alongside reads when app is specified; absent app, it waits for listing to choose an application. No per-row query loop occurs in sessions/errors/performance. Each server read rechecks current viewer permissions.

| Load or action | Actual Bifrost executions when table exists | Other operations |
| --- | --- | --- |
| Empty application list | 0 | One Postgres application-list operation |
| Sessions tab/app or range selection | 1 | Application list plus session authorization/catalog lookup |
| Errors tab | 1 | Application list plus error-list authorization/catalog lookup |
| Performance tab | 3 concurrently | Three query executions each resolves SYSTEM authority; SQL vital, support/sample-rate, resource statements |
| Open session in sessions tab | 2 concurrently | Summary/list query plus timeline; list reloads by conventional full route navigation |
| Open error in errors tab | 2 concurrently | Error groups plus error detail; detail then index transaction and serial private map object reads |
| Open detail while performance tab remains selected | 4 concurrently before map work | Three performance plus one detail; URL accepts tab and detail independently |
| Close drawer | Tab's 1 or 3 | Navigation reloads tab/list |

Counts exclude Postgres authorization/control-plane queries and object reads. Each Bifrost statement filters application_id and ingested_at lower-inclusive/upper-exclusive. Tenant isolation comes from the tenant-bound execution context/catalog rather than a textual tenant column predicate. Aggregation is in SQL, with exact percentile_cont and latest-per-view vital windowing; service code combines grouped support totals, without recovering raw events for aggregation. No approximate aggregates or unbounded raw event scans are used; timeline is capped at 10000.

Performance performs three scans of the same application/time range, but they have distinct domains and vital windowing. This is reported as a potential combination opportunity under the hard rule; no finding demanding a more complex polymorphic SQL result is proposed without a concrete smaller correction. Independent object reads in resolver are serial; a bounded executor/concurrency limit is addressed in DOMAIN-3 rather than an unbounded parallel fetch proposal.

The existing SQL test counts locally constructed vectors of statements. The browser test records BFF HTTP paths. Neither observes the number of actual query executions, so an extra self.query call in a handler passes both tests unchanged. DOMAIN-2 below covers that mandatory regression boundary.

## Proposed findings for fresh validation

### DOMAIN-1 — INCORRECT: missing expired source object fails the error read

Authority: REQ-028 source-artifact configured cleanup and REQ-029 unavailable mapping after artifact expiry; architecture Browser RUM promises deleted/expired maps report unavailable.
Location: crates/wyrd/wyrd-server/src/components/rum/service.rs:1093–1100, called by error_detail at 995–1003.
Starting state/trigger: a matching uploaded source artifact remains indexed while a configured object-storage lifecycle removes its private object; an authorized reader opens its error. This is the supported storage-policy route for artifacts, distinct from the dedicated DELETE API.
Expected: return the preserved error and unavailable mapping when the artifact is gone.
Actual: get_object_bounded's missing-object error is mapped through unavailable and propagated with ?, producing a whole-request 503; the mapping-status fallback at 1105 is not reached. It also fails an event-only analyst, since resolution occurs before frames are withheld.
Evidence: storage has an explicit ObjectNotFound result; resolver propagates all object-read errors indiscriminately. The journey at sdks/wyrd-sdk-rust/tests/integration/rum.rs tests delete_source, which first tombstones the index; that branch skips the object read and does not exercise lifecycle expiry.
Consequence: users lose access to the original retained error when source retention expires earlier than event retention, precisely when the contract promises readable evidence with unavailable mapping.
Smallest correction: distinguish missing/expired private artifacts at the existing resolver/storage boundary and keep the original event response with honest mapping status. Preserve real backend outage semantics. Add a focused real-storage seam/journey that removes the object through the cleanup/lifecycle boundary while retaining the index, then reads the event as source and event-only readers. No hidden retained map or new durable machinery is needed.

### DOMAIN-2 — EVIDENCE_GAP: actual Bifrost query-count regression is not pinned

Authority: implementation-plan.md Maintainer hard rules 2026-11-25 item 2; explicit user mandatory review criterion 2.
Locations: components/rum/sql.rs::tests::every_read_is_few_pruned_bounded_statements (142–205); wyrd-ui/src/lib/ui-rum.integration.test.ts:375–418; actual Rum query executions in service.rs:766–817 and callers.
Starting state/trigger: a server read accidentally executes the same SQL twice, or calls an extra per-row query, while returning the same DTO. Expected: required query-count regression detects the added load. Actual proof only counts generated strings and HTTP operations; both still pass if the handler issues an extra execution.
Consequence: the exact fan-out property requested as a mandatory gate has no credible regression assertion at its actual execution boundary.
Smallest correction: count real executions at the existing Bifrost query boundary in a focused read journey or existing test instrumentation; assert the counts in the audit for the supported tab and drawer flows. Keep test instrumentation local and reuse existing harnesses. No new production query framework is called for.

### DOMAIN-3 — MISSING: resolver is foreground synchronous parsing rather than bounded background work

Authority: REQ-029 explicitly requires bounded background resolution; repository performance rule keeps expensive CPU work off latency-sensitive asynchronous runtime workers. Candidate architecture's newly added read-time description does not override the approved spec.
Locations: components/rum/service.rs:515 (upload parsing), 995–1003 (error detail awaiting resolve), 1085–1103 (serial reads and inline SourceMap::parse); source_map.rs:111–199 (complete mapping decode/allocation). MAX_SOURCE_MAP_BYTES is 32MiB; a stack can reference multiple artifacts.
Starting state/trigger: readers open errors from ordinary bundled applications with substantial maps; each request retrieves and reparses each distinct uploaded map, even for an event-only reader. Concurrent reads repeat the full work. Expected: bounded background resolution, preserving original errors and mapping status, with resource limits at that owner.
Actual: synchronous full-map decoding executes directly on the request's async runtime worker, with no bounded background dispatch or resolver admission bound. The only size bound is per artifact; no whole-resolution work bound exists. Upload parsing also runs directly in its async handler workflow. No worker/resolver integration exists in this change.
Consequence: expensive mapping work blocks async request workers and is repeated in the error read path rather than using the specified bounded background execution. Late-upload behavior is established only by doing this work again on reads.
Smallest correction: move expensive decoding/resolution through bounded background execution at the existing RUM owner and preserve exact identity, original stack, late-arrival behavior and expiry. A bounded task executor/offload can satisfy this boundary without a durable queue, generic framework, extra coordination state or exactly-once protocol. Focused tests should exercise execution bounds and late/expired maps through the existing journey. If the maintainer instead approves foreground resolution, settle that material spec/architecture discrepancy explicitly rather than treating the task evidence as authority.

### DOMAIN-4 — EVIDENCE_GAP: configured artifact retention has only manual-delete evidence

Authority: REQ-028/029 and S05a require configured source-artifact cleanup through the existing inventory/storage owner.
Locations: TASK-008 S05a artifact evidence; service.rs upload_source/record/delete_source; docs reference/browser-rum.md:75,89; storage/sweeper.rs:171–183.
Starting state/trigger: a tenant configures source artifact retention earlier than event retention and waits for its cleanup policy. Expected: actual configured artifact cleanup, with no hidden retained copy, followed by unavailable mapping. Available proof invokes delete_source directly. The storage sweeper inspected only discovers expired multipart/control idempotency state. Recording ObjectOrigin::RumSource and ObjectIntake proves inventory/accounting, not a configured artifact cleanup consumer.
Consequence: the required policy→cleanup→unavailable journey is unproven; source expiry could be an unsupported claim even after DOMAIN-1 is fixed.
Smallest correction: identify and exercise the actual existing artifact lifecycle policy/cleanup owner, documenting configuration and proving its effect on an uploaded map. If external bucket lifecycle is the intended existing owner, a bounded storage seam plus precise supported configuration guidance can establish that composition; do not demand a new RUM policy service. Production code changes are warranted only for a demonstrated missing owner connection. Keep this separate from DOMAIN-1: correct missing-object handling alone does not demonstrate policy-driven cleanup.

## Verification and limits

No Cargo test was started in this scope: shared warm-cache execution is owned by the primary reviewer to avoid conflicting builds. Supplied task assertions/results were inspected. Candidate ad331ad9a's production/test tree matches fbd2d7256; the latter changes the task evidence only, so the recorded focused executions remain relevant. Supplied orchestrator lints log ends exit 0. Candidate remains immutable. No historical RED was required, and setup limitations are not product findings.

Domain recommendation: FIX_REQUIRED if DOMAIN-1/2/3/4 survive independent validation. Source-local proposals above await that validation and are not final stable finding IDs.

## Wait audit

| Added/moved wait | Owner sanction and effect |
| --- | --- |
| Application config/list/delete TenantConn acquire, SQL and commit | Durable application/index coordination is assigned to the server/Postgres; tenant RLS retained |
| Ingest application lookup, exact Card lookup, receipt purge/insert/read and commit | Coordination claims hold IDs/timestamps, no evidence payload. Browser RUM architecture explicitly assigns Postgres event claims; Scribe retains events |
| Ingest outbox reserve and Scribe ACK, bounded by half request timeout | This is the RUM append admission/commit ACK, not an added usage/audit wait. Existing Scribe durable admission reused |
| Source upload object PUT | Required private artifact content custody before indexing |
| Source upload ObjectInventory reserve/ACK | Existing content completion owner records durable inventory/intake. New call reuses that sanctioned completion path |
| Source upload replacement-index SQL/commit; old objects delete and inventory ACK | Metadata index and private object lifecycle; actual cleanup is serial, see resolver/expiry findings |
| Source/application deletion index transaction; object delete and inventory ACK | Existing storage lifecycle invoked by explicit mutation. No audit ACK is introduced |
| Each read application/permission/catalog/SYSTEM resolution SQL plus Oracle execution | Authorized analytics/control-plane lookup and Bifrost query are required read operations. Table SYSTEM authority stays tenant-scoped |
| Error-detail matching-index read, per-map object GET, inline decode | Index/object reads are necessary for source resolution, but their foreground placement and absent bounded background execution conflict with REQ-029 (DOMAIN-3) |

No Vault wait, new client/pool/runtime construction, foreground usage projection, or audit persistence wait was found. Changes to Scribe add a typed Rum payload, projection and existing fence/ACK arm; they add no new I/O operation to unrelated append/query paths. Every source-map object read is bounded by 32MiB, but that does not bound total concurrent decode work across reads.
