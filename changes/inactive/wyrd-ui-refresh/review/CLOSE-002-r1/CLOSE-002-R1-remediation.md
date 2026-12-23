---
id: CLOSE-002-R1
kind: remediation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 7
obligations: [REQ-030, REQ-032, REQ-033]
parent_task: CLOSE-002
remediates: [FIND-CLOSE-002-1, FIND-CLOSE-002-2, FIND-CLOSE-002-3, FIND-CLOSE-002-4, FIND-CLOSE-002-5]
---

# Remediate CLOSE-002 r1 review findings

## Reviewed identities and context

- **Parent task:** `changes/active/wyrd-ui-refresh/tasks/CLOSE-002-observe-verify-reconciliation.md`
- **Approved spec:** `changes/active/wyrd-ui-refresh/spec.md` (`SPEC-wyrd-ui-refresh`, revision 7)
- **Reviewed base → candidate:** `40fbc7387d50c9bb1c5e9a9369b3079623f65acc` → `5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691`
- **Authoritative finding definitions:** `changes/active/wyrd-ui-refresh/review/CLOSE-002-r1/findings-validation.md`
- **Verdict:** `changes/active/wyrd-ui-refresh/review/CLOSE-002-r1/verdict.md`

## Diagnosed gaps and smallest correction boundaries

### 1. `FIND-CLOSE-002-1` — Label estimated Traces counts (`REQ-032`, `traces.md:220,277–278`)
- **Gap:** `observe/+layout.svelte:492,501,526` and `FacetRail.svelte:65` render HyperLogLog `approx_distinct(trace_id)` totals (`traces`, `error_traces`) and trace facet counts without indicating they are estimates, violating `design/closeout-001-sql/observe/traces.md:220` and `:277–278`.
- **Smallest correction boundary:** Add an explicit estimate marker/accessible label (e.g., `~` prefix with an accessible `title` noting estimated distinct traces) to `totals.traces` and `totals.errorTraces` in `crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/observe/+layout.svelte` and to facet counts when `signal === 'traces'` in `crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/FacetRail.svelte`.
- **Affected consumers & preserved behavior:** Spans and Logs counts remain exact and unlabeled; existing Traces layout, copy, and exported `FacetRail` contract are preserved (other callers not passing `traces` keep exact formatting).

### 2. `FIND-CLOSE-002-2` — Update verification table managed-envelope test expectation (`REQ-030`, `proposal.md` §6, `AGENTS.md`)
- **Gap:** `crates/vala/vala-bifrost-redux/src/tables/mod.rs:2029–2091` (`verification_managed_envelope` and `tables::tests::verification_tables_match_their_approved_schemas`) still asserts the old 7-column managed envelope (missing `wyrd_row_id: FixedSizeBinary(16)` non-null), causing the `vala-bifrost-redux --lib` lane to fail deterministically.
- **Smallest correction boundary:** Update `verification_managed_envelope()` in `crates/vala/vala-bifrost-redux/src/tables/mod.rs:2038–2048` (and its doc comment at `:2032–2037`) to include `wyrd_row_id: FixedSizeBinary(16)` non-null as the eighth managed column, and run the full `vala-bifrost-redux --lib` test suite to verify no other unit test in the crate regressed.
- **Affected consumers & preserved behavior:** Production `MANAGED_COLUMNS` and `BuiltinTable::schema()` are unchanged; no new schema/migration changes.

### 3. `FIND-CLOSE-002-3` — Fix managed-column count contradiction in `architecture/bifrost-design.md` (`REQ-030`, `AGENTS.md`)
- **Gap:** `architecture/bifrost-design.md:2362` still describes `envelope_fields` as *"all seven managed columns"*, contradicting line 63 (*"eight server-owned managed columns"*).
- **Smallest correction boundary:** Change `seven` to `eight` at `architecture/bifrost-design.md:2362`.
- **Affected consumers & preserved behavior:** No behavioral change; restores internal consistency of the governing Bifrost authority document.

### 4. `FIND-CLOSE-002-4` — Cancel upstream `/observe/metrics` reads on abort/departure (`REQ-032`, `metrics.md:165–166,241–245`)
- **Gap:** `crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/observe/metrics/+server.ts:33` passes `request.signal` directly instead of wrapping upstream Bifrost calls in the existing `untilDeparted` helper (`src/lib/server/support.ts:100–117`), so abandoned `GET` requests under SvelteKit's Node adapter never abort upstream queries. Additionally, `offerKeys` (`observe/+layout.svelte:383`) passes no `AbortSignal`, and no integration test proves upstream cancellation (`abandoned`) for `/observe/metrics`.
- **Smallest correction boundary:**
  1. Reuse `untilDeparted(event, (signal) => ...)` in `observe/metrics/+server.ts` for all upstream loader calls (`loadMetricKeys`, `loadMetricCadence`, `loadMetric`, `loadMetricNames`), matching `observe/support/+server.ts`, `observe/overview/support/+server.ts`, `verify/support/+server.ts`, and `ui/load/+server.ts`.
  2. Give `offerKeys` in `observe/+layout.svelte` an `AbortController` aborted on supersession and `onDestroy`.
  3. Add a focused browser integration proof using the existing `supportGate` hook in `ui-pages.integration.test.ts` showing that superseding or leaving during a held `/observe/metrics` read closes the upstream query (`abandoned`).
- **Affected consumers & preserved behavior:** Metrics SQL calculations, cadence refinement, `(metric_name, metric_type, unit)` selection, histogram views, and `wyrd_row_id` point paging are preserved. No new cancellation mechanism is introduced.

### 5. `FIND-CLOSE-002-5` — Guard stale Verify facet responses against overwriting newer populations (`REQ-033`, S7, S10)
- **Gap:** `crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/verify/+page.svelte:100` writes `extra = { ...extra, [column]: ... }` unconditionally on `response.json()` resolution without checking `reading.get(column) === controller` (unlike `.finally` at `:107` and sibling `observe/+layout.svelte:116`). Because `facetOf(column)` prefers `extra[column]?.facet` over `support?.facets[column]`, a late-settling facet response after `forget()` or facet close can permanently shadow a newer population's facet counts and labels.
- **Smallest correction boundary:** Guard both the `.then` (`:100`) and `.catch` (`:105`) writes in `verify/+page.svelte` with `if (reading.get(column) === controller)` (matching `observe/+layout.svelte:116`), and add a focused unit test in `ui-pages.test.ts`.
- **Affected consumers & preserved behavior:** Verify discovery statement budgets, lazy facet loading, Repository facet, and cursor paging are preserved.

## Non-goals

- Do not redesign Traces/Metrics/Verify queries, change `FacetRail`'s data contract for exact signals, add a new cancellation framework, or re-run unrelated test suites or the broad `gate`.

## Observable closure scenarios and verification

| Scenario | Maps | Observable proof and narrowest runner |
|---|---|---|
| R1-1: Estimated Traces counts labeled | `FIND-CLOSE-002-1`, `REQ-032` | Unit tests in `ui-pages.test.ts` and `ui-library.test.ts` render Traces totals (`traces`, `error_traces`) and an opened trace facet (`FacetRail` with `signal: 'traces'`) and assert the visible estimate marker/accessible label, while Spans/Logs counts remain unlabeled. **PASS** (`341460644`). Traces totals and trace facet counts are prefixed `≈`, with the title `Estimated distinct traces` on the list-bar count and on each trace facet count. `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-library.test.ts:1619` asserts that every trace facet count is marked; `:1640` asserts that span facet counts are exact and unmarked. Observe's layout is not rendered in any unit test, so the totals are pinned in the browser at `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts:284-286` (`≈1 trace`, both in the Spans/min headline and in the titled list-bar count) and `:1209` (list bar `^≈1 trace · `). The Spans list bar stays `^3 spans match` (`:1225`). This is a mechanical deviation from the unit tier, used because the totals only exist in the rendered layout. Results: C3 and C4. |
| R1-2: `vala-bifrost-redux` unit suite green | `FIND-CLOSE-002-2`, `REQ-030` | `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib` passes in full, including `tables::tests::verification_tables_match_their_approved_schemas`. **PASS** (`9670ec02d`, `ceb4e81c1`). `verification_managed_envelope` has eight fields, ending with non-null `wyrd_row_id` FixedSizeBinary(16) (`tables/mod.rs:2038`). The full lane also failed two other tests for the same cause, which the diagnostician confirmed. `tables::tests::resource_promotions_preserve_final_typed_values` had its widths updated to 66/47/60 (`tables/mod.rs:2462`). `scribe::replay::tests::tagged_wal_replays_without_identity_changes` was removed together with `fixtures/tagged-spans-wal`. Its fixture is a WAL from a Scribe that predates `wyrd_row_id`. Under the approved rule (rebuild with no migration; `bifrost-design.md:149-154`), that WAL belongs to a warehouse that is rebuilt, so replaying it is unreachable. Replay of WAL written under the current schema is still covered by `assert_recovered_slices_authenticate`. C1: 1053 passed. |
| R1-3: Bifrost authority doc consistent | `FIND-CLOSE-002-3`, `REQ-030` | `architecture/bifrost-design.md:2362` reads eight managed columns (matching `:63`) and `mise run docs:check` passes. **PASS** (`9670ec02d`). `architecture/bifrost-design.md:2362` now reads eight managed columns. C6 `docs:check` passes. |
| R1-4: `/observe/metrics` upstream cancellation | `FIND-CLOSE-002-4`, `REQ-032` | Focused browser integration test in `ui-pages.integration.test.ts` holds an `/observe/metrics` read via `supportGate`, switches metrics / changes filter / leaves the page, and asserts the upstream Bifrost read closes as `abandoned` and stale data never replaces the newer chart; unit coverage in `ui-pages.test.ts` confirms `offerKeys` passes and aborts its `AbortSignal` on supersession/destroy. **PASS** (`dffb4b757`, `341460644`, `e7b11eb7d`). `observe/metrics/+server.ts` runs every loader under `untilDeparted`. `offerKeys` reads under an `AbortController`, which an effect keyed on the selected metric aborts when the metric changes or Observe is destroyed. The unit test `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts:1281` covers the cadence, chart, keys and rail-search modes: each upstream signal aborts on socket close and the listener is removed. Pre-fix it failed (`expected false to be true`). In the browser, `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts:837` puts a BFF behind `supportGate`, using its new opt-in `pattern`. It checks that a held cadence probe closes `abandoned` when a newer metric is chosen, that the `ui.queue` chart then shows, and that leaving for Verify also closes a held probe. It also checks that the held group-key read closes `abandoned` when the metric changes. With the `offerKeys` signal removed, the journey timed out with the key read still held (RED observed). With only the route fix reverted, the journey still passed. The reason is that SvelteKit 2.70's Node `getRequest` (`node_modules/@sveltejs/kit/src/exports/node/index.js:138-146`) already aborts `request.signal` when an unread GET's connection closes. So the browser proof covers the browser abort, and the unit test covers the route's own `untilDeparted` wiring. Results: C2 and C4. |
| R1-5: Verify stale facet response ignored | `FIND-CLOSE-002-5`, `REQ-033` | Focused unit test in `ui-pages.test.ts` opens a lazy Verify facet, resolves its response after a population change (`forget()`) or facet close, and asserts `extra` is not written and the newer population's facet counts remain intact. **PASS** (`02901dc3c`). The `.then` and `.catch` writes in `verify/+page.svelte` are guarded by `reading.get(column) === controller`. The test is `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts:1311`. It holds the Verifier facet answer of the first population, marked 999, re-renders with `verdict = failed`, and then delivers the answer. The rail never shows 999. Pre-fix it failed, showing `Verifier ticket-policy@1.1.0 999 ↗latency-drift@1.0.0 999`. Result: C2. |

### Affected checks

Commands run at `ceb4e81c1`, with their results:

- C1 `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p vala-bifrost-redux --lib --no-fail-fast`: 1053 passed. The task's own command omits the Postgres wrapper, and without it the crate's `pg_tests` fail on setup alone (mechanical deviation).
- C2 `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t "every Metrics read stops|Verify facet answer that settles"`: 2 passed. Both failed with their fixes reverted.
- C3 `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-library.test.ts`: 64 passed.
- C4 `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.integration.test.ts -t 'authenticated metrics investigation|authenticated traces and spans|observe boards match approved canvas'`: 3 passed. The metrics journey passed again after `e7b11eb7d`.
- C5 `mise run ui:check`: 14 files and 199 tests passed, with no svelte-check errors.
- C6 `mise run fmt`, `mise run lints`, `mise run docs:check` and `git diff --check`: all clean.
- Non-goals: no query was redesigned, no new cancellation mechanism was added (the existing `untilDeparted` and `AbortController` were reused), and `FacetRail`'s data contract is unchanged.

Planned checks:

- `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib`
- `mise run ui:check` (confirming `ui-pages.test.ts` and `ui-library.test.ts` pass and `svelte-check` has 0 errors)
- Focused Metrics browser integration test via `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t '<focused-metrics-cancellation-test>'`
- `mise run fmt`, `mise run lints`, `mise run docs:check`, `git diff --check`
