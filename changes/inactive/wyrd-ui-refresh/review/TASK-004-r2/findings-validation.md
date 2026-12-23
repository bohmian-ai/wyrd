# TASK-004 focused remediation validation

Verdict: FIX_REQUIRED. The behavioral fixes and their affected consumer paths have credible proof. One existing mandatory documentation finding remains partially open; no new finding is retained.

## Subject and method

Candidate: 4184fb76f0f58fe3fe2fb90e34187a866e241a36, detached and unchanged during review. Cumulative base: 133a30034328be11a255e18d28c4d5dec1db5a24. Previous candidate: 34e9401cf19acca6fc9cc3745f428a412f081f86. Reviewed the cumulative diff and the prior-to-candidate diff, separating TASK-004 changes from merged predecessor work. The contract is spec.md revision 4; TASK-004's older revision metadata does not narrow it. REQ-031's usage retention seam is included.

Applied the revised task-review skill and workflow/testing documents from the maintainer-designated wyrd-ui-refresh worktree. Required behavioral proof, rather than historical per-scenario TDD order, governs acceptance. Reused prior source-backed coverage where source, dependencies and authority remain valid. The single reconciled acceptance matrix and full read accounting are in verdict.md.

## Prior finding closure

| Existing finding | Disposition and checked evidence |
|---|---|
| FIND-TASK-004-1b | CLOSED. UsageReports::rows performs DISTINCT over delivery identity and immutable key/value deltas before grouping. The stale-offer journey restarts the durable pod, deletes usage receipts with an affected-row assertion, successfully reoffers the held delivery, publishes it and still reads exactly 30 bytes / 3 rows. Recorded mutation without DISTINCT yields 60 / 6. No extra durable identity machinery was introduced. |
| FIND-TASK-004-2 | CLOSED. CallCapture::persist returns the retained objects' ObjectFacts; GatewayInvocation::capture stages them through ObjectInventory::stage beside the capture. PayloadObjects::facts gives each call/digest its own intake identity, exact length, completed state and gateway_capture origin. The existing Gateway journey decodes actual inventory IPC, checks tenant, two distinct call intakes and the single content path. The shared meter's object-content assertions and retained-inventory aggregate complete the existing consumer path. The recorded unreserved-outbox shedding limit remains explicit; this review adds no new capture durability guarantee. |
| FIND-TASK-004-4 | CLOSED. The public wyrd-ai Rust SDK re-exports Usage and usage. Its own integration journey imports that public surface, writes known rows and checks exact nonzero daily/hourly results and denial. |
| FIND-TASK-004-5 | CLOSED. Python and TypeScript journeys write a/bb/ccc through their public Bifrost clients, invoke the production-projector harness hook, and read exact 6-byte / 3-row daily buckets plus other-tenant isolation. MCP does the same through a real rmcp client. The Scribe journey checks three original-hour deltas across two UTC days and exact daily buckets of 5 and 42 bytes, total 47 / 3. Assertions distinguish missing, duplicate and wrongly bucketed accounting. |
| FIND-TASK-004-6 | CLOSED. MCP describes separately measured current retained storage; the Python read stub states the actual default of day. Default-day data-bearing journeys corroborate the description. |
| FIND-TASK-004-7 | PARTIALLY CLOSED; retained below. Intent docs and missing Errors sections named in r1 were added, but applicable Panics sections remain absent on task-owned meter test items. |
| FIND-TASK-004-9 | CLOSED. identity_ui_e2e::usage_ui_journey writes known data, projects it, starts the production BFF and drives actual Chromium sign-in and Usage. Browser assertions cover exact source bytes and CSV content, month reload, local Chart/Table changes, denied and unavailable states, and the other tenant's sign-in boundary. No session API is mocked in this journey. |
| FIND-TASK-004-10 | CLOSED. stored_bytes now enumerates once and obtains all table cuts through read_cut_cached, then cut_metadata/cached_table/pin_iceberg_snapshot reuse the existing metadata and manifest caches. No per-table SqlCatalog::load_table remains on this path. The regression writes three tables, warms the caches and checks exactly two Oracle statements, at most three cut reads and zero metadata document re-reads across ranges and granularities. Necessary cold metadata enumeration remains distinct from eliminated catalog N+1. |
| FIND-TASK-004-11 | CLOSED. Usage owns hidden for the page lifetime and binds it into StackedBars. The live browser journey hides Traces, visits Table and Chart, then checks Traces stays unpressed, Custom data remains pressed and no data reload occurred. |

FIND-TASK-004-1a and FIND-TASK-004-3 remain rejected by the maintainer; FIND-TASK-004-8 remains accepted as-is. No remediation or optional advice is retained for those rulings. Typed per-bind selection is the accepted mock difference.

## FIND-TASK-004-7 — VIOLATION: mandatory panic documentation remains incomplete

Disposition: CONFIRMED by a separate focused source check, recorded in task-review-rustdoc-validation.md. This is the existing finding's incomplete closure, with no new product behavior or finding number.

Authority: root AGENTS.md, Code, requires Panics documentation when an item can panic and blocks merge for missing rustdoc. agent_docs/rust.md:233-241 explicitly covers private helpers, test helpers and tests. The prior finding and TASK-004-R1-accounting-and-proof.md require applicable Errors/Panics documentation on this task's changed items.

Exact locations, all in crates/vala/vala-bifrost-redux/src/usage/tests.rs:

- batch:38 has intent documentation at line 37 but no Panics section; RecordBatch::try_new(...).expect at line 48 panics on inconsistent fixture fields, types or lengths.
- bytes_of:52 has intent documentation at line 51 but no Panics section; lines 59-61 panic if metering fails, produces no summary or does not produce exactly one hour/source entry.
- shredded_variants_count_as_their_reconstructed_json:332 is new in remediation, with intent at lines 329-330 but no Panics section; lines 339-348 panic on conversion/layout/shredding failures or an incorrect byte count.

Starting conditions and trigger: build or maintain these task-added fixtures and the shredded-Variant regression under the repository's explicit item-documentation gate. Expected: their docs state the existing fixture and assertion panic conditions. Actual: those required sections are absent, despite passing public lint evidence. Consequence: the mandatory merge gate remains unmet; this does not establish a numerical or runtime defect.

Smallest correction: add accurate Panics sections to the three items, preserving code and assertions. No production change, extra runtime fixture, historical RED or runtime reproof is needed. Source inspection and affected formatting/documentation checks establish closure. TASK-004-R2-rustdoc.md supplies the bounded handoff.

## Added seams and proof assessment

REQ-016/031 retention is now connected: UsageHourlyTable declares a tenant-owned 13-calendar-month default/minimum; UsageReports::tenant_state reads the stored horizon and PostgreSQL cutoff on the tenant transaction and clamps the read to the surviving daily partition. The Forge journey records 14-month-old and recent data, refuses 12 months, serves the old 40 bytes under 24 months, clears the policy, runs real maintenance and then proves the old partition remains absent after restoring 24 months while recent 2 bytes remain. Prior deferral on TASK-009 is closed for this seam.

The shredded-Variant fix reconstructs typed_value before canonical JSON measurement on the existing background lane. Its new unit covers an object with a shredded key, an object without it and null, asserting 30 exact bytes; existing unshredded canonical tests remain. The recorded staging-failure diagnosis matches the source fix at add_sizes. Only its missing panic documentation is retained above.

No new coordination, permanent request history, foreground accounting wait, generic framework or benchmark was required or added by these corrections. Existing receipt-window limits and asynchronous capture loss semantics are not enlarged into new guarantees.

## Verification limits

Independently ran check:tenant-isolation through mise with a temporary writable mise/uv state: passed, exit 0. Cumulative git diff --check passed. Exact-candidate orchestrator lints log ends with exit 0.

Attempted the exact stale-offer nextest selection through scripts/postgres/with-test-postgres.sh and mise. Docker socket access was denied before test execution; this is a setup limit, not a product finding or failed behavioral assertion. No runtime tests were rerun after that prerequisite failure. The supplied R1 evidence records final merged-tree focused Rust, Python, TypeScript and browser passes; their actual assertions and unchanged candidate consumer paths were inspected. pnpm is installed, but this checkout has no UI node_modules; the native warm cache is outside the writable roots. No source, tests or dependency artifacts were changed.
