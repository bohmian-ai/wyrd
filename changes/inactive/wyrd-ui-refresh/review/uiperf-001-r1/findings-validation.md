# TASK-001 focused UI performance remediation validation

Recommended verdict: FIX_REQUIRED.

## Subject, authority and method

Base: c76e32a839ecbeb143a008643963148abf5ad9a8.
Candidate: b48a122d230f23859eadd0910eeed46772353b18, detached and unchanged.
Reviewed comparison: git diff c76e32a839ecbeb143a008643963148abf5ad9a8 b48a122d230f23859eadd0910eeed46772353b18.
Original task: changes/active/wyrd-ui-refresh/tasks/TASK-001-core-pages.md.
Assigned closure: UIPERF-001-1 through UIPERF-001-7 and UIPERF-UNOWNED-6's Prompt comparison/header portion. The Repository selected-policy binding count is explicitly reassigned and excluded.

The candidate's spec.md is approved revision 5; the original task front matter records revision 4. Current instructions additionally supply the 2026-11-26 revision-6 verifier_ref ruling, which governs this focused review without requiring this checkout to contain another branch's producer implementation. Requirements remain REQ-001/002/003/004/030 and implementation-plan.md's maintainer hard rule 2. The audit's concrete targets apply under the current maintainer instruction; no measurement disputes those targets.

The revised task-review skill from the maintainer's wyrd-ui-refresh worktree governs. Root and applicable SQL/Python/TypeScript AGENTS.md, changes/spec-driven-development.md, TESTING.md, agent_docs/index.md, agent_docs/maintainer-style.md, agent_docs/rust.md, architecture/README.md, architecture/wyrd-design.md's Card inventory/heavy artifact boundaries and architecture/wyrd-security-posture.md's Postgres tenant binding were consulted. CodeGraph was consulted before source tracing; its returned coverage did not include several requested TypeScript owners, so the actual diff and uncovered source supplied the missing detail.

A fresh remediation review checked prior closure, affected consumers, assertions and evidence. A separate fresh focused source check independently confirmed each retained finding below. The latter did not implement or edit the subject. Existing FIND-TASK-001-1 through -17 belong to earlier task rounds and remain distinct; this review starts new IDs at -18. The original audit IDs remain the maintainer's assigned scope, not newly discovered findings.

## Closure assessment

- UIPERF-001-1: initial response bounding is implemented. overview.ts:315-392 classes grouping-set rows and ranks at most 21 additional subjects per source; the merged projection displays at most 20, preserving whole-Service and declared-component totals. ui-pages.test.ts's bounded telemetry case asserts SQL bounds, merged cardinality, totals, multicurrency and rendered rows. ui-library.integration.test.ts's real Bifrost cases retain exact p95/currencies and cross a page boundary. Continuation remains incomplete: FIND-TASK-001-18.
- UIPERF-001-2: the SQL defect is closed. FieldColumn::Uuid validates and binds UUID values; the compiler produces card_uid = ANY($1), with no cast on the column. field_resolver.rs's compilation assertion and list.rs's real migrated plan case cover one and twenty UIDs over a large unrelated population. The route statement-capture case pins one domain SELECT. The current result-label consumer is separately outside the supplied ruling: FIND-TASK-001-20.
- UIPERF-001-3: closed. Home asks for latest=true, order=newest, limit=12. The existing SQL owner uses a family index step and top-one semantic-version probe, scalar summary projection and exact family count. The long-history test has 40 families times 250 versions and asserts a late family plus a new release of an old family; the server test pins 1.10.0 above 1.2.0, scoped families, stable selection and continuation. The full Home loader assertion prevents per-family reads or automatic history enumeration.
- UIPERF-001-4: closed. card_inventory uses one SELECT with a narrow independently indexed recent branch and an uncorrelated exact grouped count. The scoped long-history case checks exact counts and ordered recent rows; the route capture pins one inventory SELECT; the migrated plan asserts idx_cards_registered and no Sort beneath Limit. Exact inventory count still visits its readable population and is not claimed constant-time.
- UIPERF-001-5: initial load/scheduling closed, continuation incomplete. The detail route authorizes one exact Card, starts the one bounded version page beside the overview, and does not follow a returned cursor automatically. The route test holds the version response until four Service Bifrost requests have issued. Its continuation assertion examines only cards.list requests and misses the repeated exact read: FIND-TASK-001-18.
- UIPERF-001-6: closed. GetCardResponse.artifacts carries the already-verified completed manifest. nodeExecutor retains those entries only for its single load and serves the artifact panel without another request. Its transport test asserts one by-ref GET and no SDK artifact call; the real route capture pins one manifest SELECT. Existing completed/empty/denied reads and Model/Data journey assertions cover identity, files and permissions at their owning tiers. No duplicate full-route harness is needed to re-prove the shared executor and server guarantees. The hydration storage get remains one call in source, with integrity verification preserved.
- UIPERF-001-7: the scheduling change is correct for the previous UID enrichment: naming chains immediately from verification/drift while independent telemetry is pending. The hold/release test would deadlock under the old scheduling and pins the single batch. Current authority removes that enrichment when it labels result rows: FIND-TASK-001-20; no additional timing benchmark is required.
- UIPERF-UNOWNED-6: the header now uses one bounded server-ordered registration page; explicit history browsing no longer loops automatically. Prompt default comparison is still incorrect for prereleases in a long history: FIND-TASK-001-19. Repository-policy binding count is excluded by reassignment.

## SQL, contracts and preserved invariants

Production list/inventory query functions take TenantConn and execute through its transaction. No raw production pool, manual tenant predicate, transaction boundary or RLS bypass is introduced. push_card_filters retains lifecycle, kind/name/range/filter and object visibility restrictions, including each recursive/lateral family probe. Summary rows omit full declarations and principals; description is a scalar projection. LIMIT remains validated against MAX_LIST_LIMIT=200; Home returns 12 displayed rows with a continuation sentinel, versions return one page of 100.

Migration crates/wyrd/wyrd-sql/migrations/20261126000000_card_list_indexes.sql supplies tenant-leading partial indexes matching status <> 'deleted': idx_cards_registered at lines 10-12, idx_cards_kind_registered at 15-17, idx_cards_family_registered at 20-22, and stable semantic idx_cards_family_latest at 27-33. The UID key comes from 20260601000006_cards.sql and tenant/UID uniqueness from 20260601000014_card_declaration_operations.sql. Plan tests inspect the actual migrated production statements; latest's family-step case additionally bounds touched blocks. These are conventional indexes and SQL, with no new cache, materialized view or framework. The single-load artifact response reuse is the requested reuse of an already-authorized read, not a cross-request process cache.

Service spans/logs/Gateway retain the time range and workload_card_uid predicates. Exact percentiles, counts, per-call token aggregation and separate currency totals remain SQL-owned; output paging does not truncate whole totals. Existing drift still bounds both result and output sides by ended_at and retains exact subject/baseline Verifier predicates. Oracle remains the authenticated tenant query boundary. No new mutation, audit writer, durable handoff or recovery topology is introduced. Permission refusals still gate the exact Card before dependent panels, and independent analytical failures retain their separate section states. No additional correctness, tenancy, audit or durability regression was established in the affected paths beyond the comparison defect below.

New public list order/latest/total and exact-read artifacts live in wyrd-spec. SDK Rust re-exports, CLI arguments/output, authored Python stubs/native projection and generated TypeScript contract are updated. Recorded Python/TypeScript/CLI journeys exercise the new public listing behavior and refusal codes; UI uses the same server contract. New fallible production SQL/compiler helpers have # Errors and return WyrdError. The remaining bounded rustdoc omissions are FIND-TASK-001-21.

## Evidence assessment and execution limits

The task's UI performance remediation closure table identifies concrete assertions and exact focused runners for SQL plans, statement counts, SDK parity, UI scheduling and live Bifrost/browser behavior. The actual assertions were inspected rather than inferred from test names. Counts at the server filter domain table statements; SET LOCAL and transaction/control-plane overhead are disclosed separately, not silently represented as domain SELECTs. One Bifrost query operation is one statement; an executor batch is not counted as a single HTTP request.

The before/after table is present. Its method discloses 30,000 rows, description payload size, analyzed repository Postgres, one discarded warm-up and median of five statement-group runs, plus before/after code/index identities. It explicitly excludes end-to-end loader latency and Bifrost latency, and the temporary timing harness was not retained. These are supplied SQL statement-group measurements, not independently reproduced page-latency measurements. No extra end-to-end measurement or benchmark is required by this review. The Home wave entry is inconsistent with source and needs the documentation-only correction in FIND-TASK-001-22. Continuation rows candidly disclose the remaining duplicate reads; disclosure does not close FIND-TASK-001-18.

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-001-r1-checks.log records workspace all-features/all-targets Clippy, UI checks with 174 tests in 14 files and zero Svelte errors/warnings, and codegen sync, ending exit 0. The implementer's task separately records focused Rust/SQL, live Bifrost/browser, Python and TypeScript execution. No independent behavioral execution was attempted in this review, and no hypothetical Docker/pnpm/mise denial is claimed. git diff --check for the immutable comparison passed. Source, tests and HEAD remained unchanged.

## Retained findings

### FIND-TASK-001-18 — INCORRECT — continuation reload repeats unrelated reads

Validation: CONFIRMED by separate focused source check. Assigned closure remains incomplete for UIPERF-001-1 and UIPERF-001-5; authority is their explicit continuation targets and maintainer hard rule 2.

Locations: detail/+page.server.ts:67-69,87,114-116; ServiceOverview.svelte:42-46,170-171; VersionList.svelte:36; service-host.ts:141-145; ui-pages.test.ts:559-561. UI paths are under crates/wyrd/wyrd-server/wyrd-ui/src.

Starting with a loaded exact Service and another page of subjects, selecting More subjects changes ?subjects and reloads the complete route. It repeats the exact Card, version page, verification, logs and all telemetry rather than only the bounded detail sources. Starting on Versions, selecting Older versions similarly repeats the exact Card before the requested listing. The latter test filters requests to cards.list, so its one-list assertion passes while the extra read remains. Evidence table rows 504 and 518 disclose the full reload/two-request behavior; there is no measured dispute showing the audit target worsens latency.

Expected: subject continuation reads only the necessary bounded detail sources; version continuation issues one listing read, without repeating exact hydration or unchanged sections. Consequence: every page interaction pays avoidable transport, database and blob latency despite bounded rows.

Smallest correction: isolate continuation at the existing page/read boundary, preserving exact identity, viewer authorization, source-local refusals, whole/declared totals and existing page state. Reuse the existing listing and telemetry owners; no cross-request cache, materialized view or framework. Extend the current route/interaction assertion to count the entire transport set, not a filtered subset. Prove unchanged totals and no unrelated source requests when crossing a subject page, and one listing only when crossing a version page.

### FIND-TASK-001-19 — INCORRECT — long Prompt comparison skips prerelease predecessor

Validation: CONFIRMED by separate focused source check. Authority: UIPERF-UNOWNED-6 explicitly requires a correct adjacent version with prereleases and registration order different from semantic order. The disclosed stable-only limit is not a sound dispute or an approved behavior change.

Locations: packages/ui/src/lib/cards.ts:374-393; src/lib/ui-library.test.ts:3792-3804, under the UI root.

Starting with a Prompt family longer than one page, viewed 1.1.0, predecessor 1.1.0-rc.1 and older stable 1.0.0, default comparison unconditionally replaces even an already-found prerelease predecessor with latest=true's stable 1.0.0. With only prerelease predecessors it can instead claim that the viewed version is first/only registered. The new regression supplies stable versions only. A limit of the chosen latest API does not authorize excluding versions already supported by comparison.

Expected: the exact adjacent semantic predecessor, including prereleases, in a bounded server read. Consequence: the engineer sees a misleading diff or no diff as soon as the family history crosses the page boundary.

Smallest correction: use/extend the existing registry adjacent-version selection boundary to include prereleases with semantic ordering and one bounded result, retaining the normal version page and explicit comparison override. Do not enumerate history. At the shared owner, test long stable/prerelease history and adversarial registration order, then test the Prompt consumer chooses that predecessor and retains fixed request counts. Do not replicate semver proof in every caller or add a benchmark.

### FIND-TASK-001-20 — VIOLATION — result-row labels still fetch Verifier Cards by UID

Validation: CONFIRMED by separate focused source check. This is the explicitly supplied 2026-11-26 maintainer scope/ruling, not a newly invented original-task obligation. Revision 6 assigns result-row verifier_ref production to UIPERF-VERIFY; TASK-001 UID batching is permitted only for bound Card labels.

Locations: src/lib/service-host.ts:141-155; src/lib/subject-host.ts:43-49; tenant +page.server.ts:55-56,84-92; src/lib/overview.ts:159-180,500-520; ServiceOverview.svelte:91 and SubjectOverview.svelte's drift Verifier links, under the UI root.

Starting with a failed verification group or drift window whose Verifier is absent from currently loaded binding relationships, Home, Service and Model use its Bifrost result verifier_card_uid to fetch a Card name. The lookup's output labels attention/result or drift rows. It is not enriching a declared bound Card: the bound references already came from relationships/serviceBindings. The scheduling test explicitly supplies unknown result UIDs and requires the extra listing, pinning the superseded path.

Expected: result labels consume the exact verifier_ref from their result producer; preserve separately declared binding labels. Consequence: result display retains an unnecessary registry round trip and depends on a registry name lookup that the current result contract removes.

Smallest correction: remove result-only UID enrichment and consume the UIPERF-VERIFY producer reference through the existing query/projection/consumer path. Coordinate that dependency without implementing its producer/schema migration in TASK-001. Preserve genuine bound Card display, exact navigation and denied/error behavior. Update the existing consumer count/assertion cases to assert labels from the supplied result reference and zero result-only cards.list calls, without duplicating producer tests.

### FIND-TASK-001-21 — VIOLATION — changed Rust items omit mandatory rustdoc

Validation: CONFIRMED by separate focused source check. Authority: root AGENTS.md Code requires rustdoc for every new/changed Rust item, including # Panics where applicable, and explicitly blocks merge for omissions.

Locations: crates/wyrd/wyrd-sql/src/queries/cards/list.rs:463,615,635. Changed build_page has no rustdoc and contains a named-invariant expect at 475. Newly added page has no rustdoc. New assert_reads documents its purpose but omits # Panics despite its assertion failures.

Expected: bounded intent/invariant documentation and the actual panic conditions for these items. Actual: the mandatory item documentation is absent/incomplete. This is a repository gate, not a request for stylistic refactoring.

Smallest correction: document these changed/new items in place. No production logic change, new test, harness or churn is needed. Verify by content inspection and normal affected format/lint checks.

### FIND-TASK-001-22 — EVIDENCE_GAP — Home wave table understates its dependency chain

Validation: CONFIRMED by separate focused source check. Authority: current review request and maintainer hard rule 2 require a credible before/after request/statement/sequential-wave table consistent with implementation.

Location: changes/active/wyrd-ui-refresh/tasks/TASK-001-core-pages.md:497; production tenant +page.server.ts:48-59,84-86.

For populated Home with N=1, inventory/Observe/Service listing start in wave 1; verification/activity start after Service listing in wave 2; Verifier-name lookup starts after verification in wave 3. The table says 2 -> 2 while retaining N's name request and even describes its dependency. Base has the same dependency pattern. Correct accounting is 2+N -> 2+N for the reviewed candidate, excluding layouts; N=0 is two waves.

Expected: source-consistent wave counts. Missing proof is an accurate table entry, not evidence that scheduling code is wrong. Smallest correction: correct the table and align it with any result-label changes from FIND-TASK-001-20. No new runtime measurement, benchmark or production change is required solely for this finding.

## Conclusion

Conventional initial-load fixes for indexed UID selection, family selection, inventory composition, bounded version loading, artifact reuse and independent scheduling have substantial implementation and proof. Continuation behavior, prerelease comparison and the new result-label ruling remain materially incomplete; the two bounded documentation corrections also remain mandatory. No target is soundly disputed by measurements. This is the first focused UI performance remediation review, not another unsuccessful round of the earlier optional owner-context fix; no arbitrary convergence limit is applied.

FIX_REQUIRED
