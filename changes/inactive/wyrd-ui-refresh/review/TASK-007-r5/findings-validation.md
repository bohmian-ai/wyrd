# TASK-007 r5 findings validation

Recommendation: FIX_REQUIRED.

Subject: base 7a875f1fb6175e4e5a22abfa48f640a7895b157f; candidate 3ff8fdfd16a5b5b92e9cf87f7bf710621558f5c3; SPEC-wyrd-ui-refresh revision 4; original task changes/active/wyrd-ui-refresh/tasks/TASK-007-query.md. Validation covers S03b and affected Query behavior only. Findings 1–6 remain closed under r3/r4. No unchanged scope was reopened.

The maintainer-designated revised task-review skill and TESTING.md were read from the wyrd-ui-refresh checkout. Applicable authority includes root AGENTS.md, the SQL directory rules for the unchanged persistence seam, changes/spec-driven-development.md, agent_docs/maintainer-style.md, spec REQ-006–010, implementation-plan.md hard rules and proportionality ruling, architecture/wyrd-design.md Saved analytics, and architecture/wyrd-security-posture.md Saved analytics access. CodeGraph preceded code tracing. The UI behavior and persistent-data/query-boundary discovery reports were independently checked against source and actual assertions. Their division covers the affected boundaries; this conventional UI adapter introduces no further lifecycle, recovery, runtime or ownership boundary needing another specialist.

## Retained findings

### FIND-TASK-007-7 — Range roles become fixed variables after reloading the generated address

Discovery B1: CONFIRMED. Classification: INCORRECT.

Authority: REQ-007 requires saved typed declarations and context bindings; REQ-006 preserves range and bindings; S03b requires save/reopen with preserved bindings. This is the existing supported range-bound definition, not a new input class.

Location: crates/wyrd/wyrd-server/wyrd-ui/src/lib/query-host.ts:192, 204–209, 236–238; src/routes/t/[tenantKey]/query/+page.server.ts:42–44; src/lib/query/Workbench.svelte:77–80, 282.

Starting state and trigger: reopen a query or inline chart whose first parameters are range_start, range_end and bucket using asset= alone. The load restores ranged=true and clears example. Run, switching result views, or saving then calls sync. Since this is authored SQL, writeQuery emits both sql and resolved params without the ranged mode. Reload that generated address and save the next revision.

Expected: range declarations survive ordinary address reload and resave unless the reader deliberately changes bind mode or values. Actual: readQuery infers ranged=false from the present params; load skips all saved-state restoration when sql exists; the save submits ranged=false and queryDefinition converts the former context roles into variable defaults holding concrete timestamps and bucket. Future execution of the saved revision uses the frozen defaults rather than the selected range. This is a silent persisted semantic change.

Evidence: the complete caller-to-save path above is structural and deterministic. The new unit test at ui-pages.test.ts:1805–1843 separately checks range mapping and asset identity, but never composes URL synchronization, reload and save. The browser journey at ui-pages.integration.test.ts:5060–5147 exercises variable bindings only, so its passing execution does not falsify this path.

Smallest correction: preserve range-binding mode through the existing Query URL/read/write/load owners while preserving edited SQL and intentionally manual binds. Add a focused round-trip assertion and a browser save/reload/resave check that rereads the stored declarations through Analytics. Keep the existing manual-edit behavior that disables range following. No new durable state or generic framework is needed.

### FIND-TASK-007-8 — New save and asset-reopen interactions lack the required query-count guard

Discovery D1: CONFIRMED. Classification: EVIDENCE_GAP.

Authority: implementation-plan.md:392–398 requires per-interaction enumeration and a query-count regression test; the current review instruction explicitly requires counting save/reopen reads and reporting missing assertions.

Location: changes/active/wyrd-ui-refresh/tasks/TASK-007-query.md:459–470; crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts:1805–1855; src/lib/ui-pages.integration.test.ts:5060–5096.

Starting state and trigger: save through the new action and load asset=, including a chart pinning an exact saved query revision. Expected proof bounds the added analytics calls and Bifrost reads, and proves no authored execution is added. Actual: the evidence table omits these interactions; the mapping test calls no route; the existing route read-count test opens no asset; the browser listener counts only browser ?/run POSTs and takes its baseline after saving. It cannot detect execution or metadata reads initiated inside save/reopen. Thus no new-branch count assertion exists. This is a missing mandatory regression guard, not a claim that the current implementation unexpectedly executes SQL.

Smallest correction: extend the existing route recording test with session API responses and assert the save call, asset GET, dependent exact-revision GET when applicable, and bounded workbench metadata calls, with no unintended query execution. Update the existing page-to-queries table with these rows and the planning-only associated-asset case. Keep actual browser/server journeys for durable behavior. This gap needs focused tests and evidence, not production machinery.

### FIND-TASK-007-9 — Asset reopen serializes independent metadata reads

Discovery D2: CONFIRMED. Classification: VIOLATION.

Authority: implementation-plan.md:392–398 explicitly requires independent reads to run concurrently; the current review instruction requires reporting serial reads that could run concurrently. This is an explicit packet rule, not a preference for a different implementation.

Location: crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/query/+page.server.ts:42–45; src/lib/query-host.ts:300–318.

Starting state and trigger: open a query or chart by asset=, optionally with request= for a retained profile. Expected: list_tables and the profile read can start alongside the asset read; describe_table waits for restored SQL when necessary. Actual: load awaits the full asset GET chain, including the second GET for a pinned chart query, before invoking loadWorkbench. Its constant table listing and URL-selected profile therefore add their latency after persistence/revision loading even though neither consumes its result. The later executor Promise.all overlaps only the metadata calls with one another. Every asset reopen takes this serial path.

Evidence: route await ordering and workbenchReads inputs establish the dependency graph directly. Independent focused source confirmation checked the same path; no benchmark or timing threshold is needed to prove this explicit concurrency rule. The missing route branch coverage in finding 8 also means there is no start-order assertion.

Smallest correction: overlap only the independent reads through the existing load/executor promises; keep SQL-dependent describe and the chart's referenced-query GET behind their actual producers. Preserve bounded counts, refusal behavior and zero authored execution. Extend the same route test with a controlled unresolved asset response to prove the independent reads start before it resolves. No scheduler, cache, background owner or new coordination abstraction is justified.

## Actual read audit

Counts distinguish Bifrost SQL from metadata RPCs. Asset persistence and revision SELECTs are PostgreSQL work through the existing TenantConn owner, not Bifrost analytical reads.

| Interaction | Analytics API calls | Bifrost SQL | Bifrost metadata RPCs |
|---|---|---|---|
| New query or inline chart save | 1 POST | 0 | 0 |
| Revision or stale save of an asset created here | 1 PUT | 0 | 0 |
| Query or inline chart asset reopen | 1 GET | 0 | 1 list_tables; 1 describe_table if SQL identifies a table; optional 1 query_profile for request= |
| Chart reopen with pinned SavedQuery | 2 dependent GETs | 0 | Same metadata batch |
| Revision save of an existing Service-family-associated asset | 1 PUT | 1 planning-only EXPLAIN for its bindable query; 0 if binding fails | 0 |

The associated save keeps its existing association, so Analytics::update invokes check_population_support before append_revision, including on a later stale-base refusal. New UI saves supply no association and charts contain inline queries. Source: query route:19–45 and 100–120; analytics/service.rs:469–547, 614–671, 794–908; query-host.ts:300–318; packages/ui/src/lib/node.ts:80–88 and 133–148.

No N+1, duplicate Bifrost execution, repeated data scan or combinable same-table/range data aggregation was found. These interactions perform no Bifrost row scan requiring a partition predicate. EXPLAIN checks planning and Service population support without reading data rows. The chart's second GET depends on the first response. The metadata operations run concurrently within nodeExecutor's Promise.all, but list_tables and optional query_profile currently wait for asset reopening despite not depending on its result; describe_table depends on the restored SQL. This serial independent wait is explicitly recorded rather than hidden by the concurrent-batch description.

## Other acceptance and proof

Query save and inline chart save use the existing server API and retain its tenant/access checks and atomic revision update. The browser journey rereads actual assets through Analytics and checks exact definitions, revision 2, an external revision 3, refusal of the stale save, the draft in the editor/address and unchanged persisted revision. Service reopen retains service_uid separately and the actual scoped Run reports the selected release population. The added cancel proof waits for a real admitted/running request, cancels, observes that request leave the running list, asserts no rows, then obtains the next scoped count of 5. Those assertions support the supplied passing execution.

Mock difference 14 is acceptable under the current instruction's spec-requires-otherwise exception: mock Query.svelte:159 has Copy SQL and no Save, while REQ-007 expressly requires save through the UI and the approved outcome describes saving and reusing a chart. The small disclosed header control and form supply that capability. No extra runtime, durable state, coordinator, dependency or framework was introduced. No proportionality finding is supported.

Prior r3/r4 acceptance remains applicable: profile, history, retention and transport cancellation owners are unchanged; the scoped run body preserves the existing path. This increment completes previously deferred S03b rather than attempting another fix for findings 1–6.

## Execution evidence and limits

Task S03b verification records native/server builds, fmt and codegen checks, ui:check with 160 tests in 14 files, and the focused Query/Service Charts browser command with 6 passed and 36 skipped. Assertions were inspected against this candidate. The supplied external lint log was independently read and ends exit 0. git diff --check 7a875f1fb 3ff8fdfd1 passed.

The independent focused unit attempt stopped before assertions because mise could not create its trusted-config symlink under the read-only home state directory. No independent runtime pass is claimed; this setup failure is not a product finding. Supplied execution plus source inspection is used as authorized. HEAD remains the immutable candidate and no source or tests were edited.

Focused closure runners: mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t 'Query'; mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'saves its work|Service Charts'. The first covers the existing route recorder and added count/order/URL assertions; the second covers the actual browser/save/reload/reread and preserved Service path. Run ui:check for the affected UI check lane. No full journey suite, broad gate or benchmark is required for these corrections.
