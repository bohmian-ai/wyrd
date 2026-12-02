# CLOSE-002 r1 — Independent Findings & Coverage Validation (`ponytail-rev`)

- **Subject:** `CLOSE-002` (`changes/active/wyrd-ui-refresh/tasks/CLOSE-002-observe-verify-reconciliation.md`)
- **Base commit:** `40fbc7387d50c9bb1c5e9a9369b3079623f65acc`
- **Candidate commit:** `5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691` (verified immutable via `git rev-parse HEAD`)
- **Approved spec:** `SPEC-wyrd-ui-refresh`, revision 7 (`status: approved`)
- **Assigned obligations:** `REQ-001, REQ-005, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-030, REQ-032, REQ-033, REQ-034`
- **Discovery reports validated:**
  - `task-review-behavior.md` (`behavior-rev`)
  - `task-review-domain.md` (`domain-rev`)
  - `task-review-invariant.md` (`invariant-rev`)
- **Recommended verdict:** `FIX_REQUIRED` (5 validated blocking findings: `FIND-CLOSE-002-1` through `FIND-CLOSE-002-5`; 0 rejected; 0 newly discovered blockers).

---

## Validation Disposition Table

| Source ID | Source Reviewer | Disposition | Stable ID | Classification | Summary |
|---|---|---|---|---|---|
| `BEH-1` | `behavior-rev` | **CONFIRMED** | `FIND-CLOSE-002-1` | `MISSING` | Estimated trace counts (`approx_distinct(trace_id)`) in Traces totals and trace facets are not labeled as estimates (`traces.md:220,277–278`). |
| `DOM-1` | `domain-rev` | **CONFIRMED** | `FIND-CLOSE-002-2` | `REGRESSION` | `vala-bifrost-redux` unit test `tables::tests::verification_tables_match_their_approved_schemas` still asserts the 7-column managed envelope (`tables/mod.rs:2038–2091`) and deterministically fails against the 8-column `MANAGED_COLUMNS` envelope. |
| `DOM-2` | `domain-rev` | **CONFIRMED** | `FIND-CLOSE-002-3` | `DRIFT` | `architecture/bifrost-design.md:2362` still states `envelope_fields` has *"all seven managed columns"*, contradicting line 63 (*"eight server-owned managed columns"*). |
| `INV-1` | `invariant-rev` | **CONFIRMED** | `FIND-CLOSE-002-4` | `INCORRECT` / `EVIDENCE_GAP` | `observe/metrics/+server.ts` passes `request.signal` directly instead of wrapping in `untilDeparted`, `offerKeys` (`observe/+layout.svelte:383`) passes no `AbortSignal`, and no test proves upstream cancellation (`abandoned`) for `/observe/metrics`. |
| `INV-2` | `invariant-rev` | **CONFIRMED** | `FIND-CLOSE-002-5` | `INCORRECT` | `verify/+page.svelte:100` writes `extra` without checking `reading.get(column) === controller`, allowing a late-resolving facet response after `forget()` or facet close to overwrite and permanently shadow a newer population's facet counts. |

---

## Retained Validated Findings (Single Authoritative Definition)

### `FIND-CLOSE-002-1` (from `BEH-1`) — Estimated trace counts in Traces totals and trace facets are not labeled as estimates

- **Disposition:** `CONFIRMED`
- **Classification:** `MISSING`
- **Requirement / Authority:** `SPEC-wyrd-ui-refresh` `REQ-032` (`spec.md:623–626`, incorporating `design/closeout-001-sql/observe/traces.md`):
  - `design/closeout-001-sql/observe/traces.md:218–220`: *"`traces` estimates distinct traces containing matching spans; `error_traces` estimates distinct traces with matching ERROR spans. **Label estimated trace counts accordingly.**"*
  - `design/closeout-001-sql/observe/traces.md:277–278`: *"Show ten values and use the eleventh as a more-values sentinel. **Label counts as estimates.**"*
- **Exact Locations:**
  - `crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/observe/+layout.svelte:492` (`detail: plural(totals.traces, 'trace')`)
  - `crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/observe/+layout.svelte:501` (`value: fmtNumber(totals.errorTraces)`)
  - `crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/observe/+layout.svelte:526` (`{plural(totals.traces, 'trace')}`)
  - `crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/FacetRail.svelte:65` (`<span class="count">{fmtCount(numeric(n))}</span>`)
- **Starting Conditions and Trigger:** Open Observe → Traces over a populated trace range and expand any trace facet (e.g., `+ Service`).
- **Expected Behavior:** Headline/listbar trace totals (`traces`, `error_traces`) and opened trace facet counts—which CLOSE-002 switched from exact `count(DISTINCT trace_id)` to HyperLogLog `approx_distinct(trace_id)`—are visibly labeled as estimates (e.g., `~` prefix and accessible title/text indicating estimated distinct traces).
- **Actual Behavior:** Direct source inspection of `observe/+layout.svelte:492,501,526` and `FacetRail.svelte:65` confirms no estimate marker, prefix, or accessible label is rendered; approximate HLL counts render identically to exact counts.
- **Validation Evidence:** Verified verbatim wording in `traces.md:202–220` and `:262–278` (both explicitly approved `"Agree"` by the maintainer) and read `observe/+layout.svelte:470–560` and `FacetRail.svelte:1–193`.
- **Consequence:** Violates the approved `traces.md` contract under `REQ-032`; operators cannot distinguish approximate HLL trace counts from exact counts when HLL diverges from exact row counts.
- **Smallest Testable Correction:** Add an explicit estimate marker/label (such as a `~` prefix with an accessible `title` noting estimated distinct traces) to `totals.traces` and `totals.errorTraces` in `observe/+layout.svelte:492,501,526` and to facet counts when `input.signal === 'traces'` in `FacetRail.svelte:65`. Pin both in `ui-pages.test.ts` and `ui-library.test.ts`.

---

### `FIND-CLOSE-002-2` (from `DOM-1`) — Broken `vala-bifrost-redux` unit test still asserts the 7-column managed envelope

- **Disposition:** `CONFIRMED`
- **Classification:** `REGRESSION`
- **Requirement / Authority:** `REQ-030`, `changes/active/wyrd-ui-refresh/review/close-002-row-identity/proposal.md` §6, `AGENTS.md` (Testing: *"Run the narrowest lanes for what you changed"* and *"A red gate is yours to fix whoever turned it red"*).
- **Exact Location:** `crates/vala/vala-bifrost-redux/src/tables/mod.rs:2029–2091` (`tables::tests::verification_managed_envelope` and `tables::tests::verification_tables_match_their_approved_schemas`).
- **Starting Conditions and Trigger:** Run the owning crate's unit test lane (`mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib`, or `mise run test:vala` / `mise run test:bifrost` / `mise run gate`).
- **Expected Behavior:** Every built-in verification table's physical schema matches its authored columns plus the 8-column managed envelope ending with non-null `wyrd_row_id: FixedSizeBinary(16)`, and the full `vala-bifrost-redux --lib` lane passes.
- **Actual Behavior:** `BuiltinTable::schema()` (`tables/mod.rs:638–647`) constructs the physical schema via `managed_columns::ensure_managed_columns(Self::arrow_fields())`, which appends all 8 entries in `MANAGED_COLUMNS` (`managed_columns.rs:93–102`, ending with `ManagedColumn::row_id(WYRD_ROW_ID)`). However, `verification_managed_envelope()` (`tables/mod.rs:2038–2048`) still returns only 7 fields (ending at `WYRD_INGESTED_AT`), and its doc comment (`:2032–2037`) still claims *"seven-field envelope"* and *"Bifrost stamps no per-row position"*. Therefore, `assert_eq!((definition.schema)().fields()..., physical)` at `:2083–2091` fails deterministically.
- **Validation Evidence:** Directly verified `tables/managed_columns.rs:93–102` (8 columns), `tables/mod.rs:638–647` (appends `MANAGED_COLUMNS`), `tables/mod.rs:2029–2091` (hardcodes 7 columns), and `CLOSE-002-observe-verify-reconciliation.md:532` (ran only 5 cherry-picked `-E 'test(=...)'` tests, bypassing `verification_tables_match_their_approved_schemas`).
- **Consequence:** The `vala-bifrost-redux` unit test suite (`test:vala`, `test:bifrost`, `gate`) is deterministically broken on candidate `5b08e84fa`.
- **Smallest Testable Correction:** Append `Field::new(wyrd_spec::vala::WYRD_ROW_ID, DataType::FixedSizeBinary(16), false)` to `verification_managed_envelope()` in `crates/vala/vala-bifrost-redux/src/tables/mod.rs:2038–2048`, update its doc comment (`:2032–2037`) to describe the 8-field envelope including `wyrd_row_id`, and run the full `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib` lane to prove no other unit test in the crate was broken by the envelope change.

---

### `FIND-CLOSE-002-3` (from `DOM-2`) — Internal contradiction in `architecture/bifrost-design.md` on managed envelope column count

- **Disposition:** `CONFIRMED`
- **Classification:** `DRIFT`
- **Requirement / Authority:** `REQ-030` (*"Update the owning architecture..."*), `changes/active/wyrd-ui-refresh/review/close-002-row-identity/proposal.md` §6, `AGENTS.md` (*"When documents disagree, the narrowest owner wins. Fix the contradiction in the owner"*).
- **Exact Location:** `architecture/bifrost-design.md:2361–2362`.
- **Starting Conditions and Trigger:** Reading `architecture/bifrost-design.md` as the governing authority for `/v1/bifrost/tables` describe responses (`envelope_fields`).
- **Expected Behavior:** `architecture/bifrost-design.md` consistently documents eight managed columns across all sections.
- **Actual Behavior:** `architecture/bifrost-design.md:63` states *"Every Bifrost table has eight server-owned managed columns: ... wyrd_row_id"*, whereas line 2361–2362 still states *"`envelope_fields` all seven managed columns in stored order"*.
- **Validation Evidence:** Directly read `architecture/bifrost-design.md:55–85` and `:2345–2375`; ran `git grep -n "seven" architecture/bifrost-design.md architecture/wyrd-design.md` confirming no other stale managed-column count remains.
- **Consequence:** The governing Bifrost architecture document contradicts itself on the wire contract of `describe_table`.
- **Smallest Testable Correction:** Change `seven` to `eight` at `architecture/bifrost-design.md:2362` and verify with `mise run docs:check`.

---

### `FIND-CLOSE-002-4` (from `INV-1`) — `observe/metrics/+server.ts` does not cancel upstream Bifrost queries on client abort/departure

- **Disposition:** `CONFIRMED`
- **Classification:** `INCORRECT` / `EVIDENCE_GAP`
- **Requirement / Authority:**
  - `SPEC-wyrd-ui-refresh` `REQ-032` & Acceptance observations (`spec.md:711`): *"Hold/refuse sections to prove local rendering and cancel obsolete loads."*
  - `design/closeout-001-sql/observe/metrics.md:165–166` (*"keep current chart displayed and cancel stale work"*), `:241–245` (*"Search retains the existing 200ms debounce/cancellation... Range/WHERE/facet changes invalidate affected data; cancel stale loads"*).
  - Shared cancellation owner: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/server/support.ts:100–117` (`untilDeparted`).
- **Exact Locations:**
  - `crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/observe/metrics/+server.ts:21,33`
  - `crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/observe/+layout.svelte:375–386` (`offerKeys`)
- **Starting Conditions and Trigger:** On Observe → Metrics, a background `GET /observe/metrics?cadence`, `?chart=<seconds>`, `?q=<search>`, or `?keys=` query is running against Bifrost/Oracle, and the user switches metrics, changes filters/range, or navigates away.
- **Expected Behavior:** The browser aborts the in-flight `fetch` (including `offerKeys`), closing the HTTP connection; `observe/metrics/+server.ts` detects departure via `untilDeparted` and aborts the `AbortSignal` passed to the Bifrost loaders (`loadMetricKeys`, `loadMetricCadence`, `loadMetric`, `loadMetricNames`), matching `observe/support/+server.ts`, `observe/overview/support/+server.ts`, `verify/support/+server.ts`, and `ui/load/+server.ts`.
- **Actual Behavior / Missing Proof:**
  1. `observe/metrics/+server.ts:33` passes `signal: request.signal` directly without `untilDeparted`. As `src/lib/server/support.ts:102–104` documents (and as S2's own diagnosis proved for `ui/load/+server.ts`), SvelteKit's Node adapter only aborts `request.signal` while a request body is arriving, so an abandoned `GET` never aborts `request.signal` and the upstream Bifrost query runs to completion.
  2. `offerKeys` (`observe/+layout.svelte:383`) calls `fetch(`${base}/observe/metrics?${params}`)` without an `AbortController`/`signal`, so switching metrics or leaving Observe never even aborts the browser request.
  3. `ui-pages.integration.test.ts:753–773` only holds response delivery client-side via `page.route` and never asserts upstream cancellation (`abandoned`) via `supportGate`.
- **Validation Evidence:** Directly read `observe/metrics/+server.ts:1–57`, `src/lib/server/support.ts:94–117`, `observe/+layout.svelte:345–387`, `design/closeout-001-sql/observe/metrics.md:163–166,241–245`, and `ui-pages.integration.test.ts:745–774`.
- **Consequence:** Superseded or abandoned cadence probes, cumulative chart refreshes (up to 3 Bifrost statements), rail searches, and key-suggestion scans continue running on Bifrost/Oracle after the user moves on or departs.
- **Smallest Testable Correction:**
  1. Wrap the upstream loader calls in `observe/metrics/+server.ts` with `untilDeparted(event, (signal) => ...)`.
  2. Give `offerKeys` in `observe/+layout.svelte` an `AbortController` aborted on supersession and `onDestroy`.
  3. Add a browser integration assertion (using the existing `supportGate` hook in `ui-pages.integration.test.ts`) proving that superseding or departing during a held `/observe/metrics?chart=` or `?cadence` read closes the upstream query (`abandoned`).

---

### `FIND-CLOSE-002-5` (from `INV-2`) — Unchecked late facet response in Verify can overwrite and permanently shadow a newer population's facet counts

- **Disposition:** `CONFIRMED`
- **Classification:** `INCORRECT`
- **Requirement / Authority:**
  - `SPEC-wyrd-ui-refresh` `REQ-033` (`spec.md:660`): *"Sections render independently and stale loads cannot replace a newer selection."*
  - `CLOSE-002` S7 (L708) and S10 (L1093): *"stale values never replace a newer selection."*
- **Exact Location:** `crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/verify/+page.svelte:96–107,112`.
- **Starting Conditions and Trigger:** On Verify, the user opens a lazy facet (e.g., `verifier_card_uid`) under population A (`toggleFacet` stores `controller` in `reading` and starts `fetch('/verify/support?facets=verifier_card_uid&charts=0', { signal: controller.signal })`). The response body arrives and `await response.json()` resolves while the user changes a filter/range to population B (running `$effect.pre` → `forget()`, which clears `reading` and resets `extra = {}`, and starting `readSupport()` for population B) or closes the facet.
- **Expected Behavior:** Because `controller` was removed from `reading` by `forget()` or `toggleFacet`, the late `.then` (and `.catch`) callback ignores the stale result and does not mutate `extra` (matching sibling owner `observe/+layout.svelte:116`, `if (reading.get(column) === controller)`).
- **Actual Behavior:** `verify/+page.svelte:100` unconditionally executes `extra = { ...extra, [column]: { facet: body.facets[column], labels: body.labels } };` without checking `reading.get(column) === controller` (despite `.finally` on line 107 already performing that exact check). Because `facetOf(column)` (`:112`) evaluates `extra[column]?.facet ?? (countedFacets.includes(column) ? support?.facets[column] : undefined)`, the stale population A facet written into `extra` takes precedence over and permanently shadows population B's `support?.facets[column]` (and merges stale labels into `labels` on `:110`).
- **Validation Evidence:** Directly read `verify/+page.svelte:54–122` and contrasted with sibling owner `observe/+layout.svelte:105–124`.
- **Consequence:** A late-settling facet read from a superseded population can overwrite `extra` and permanently display stale facet counts and Verifier labels for the newer selection.
- **Smallest Testable Correction:** Guard both the `.then` write (`verify/+page.svelte:100`) and `.catch` write (`:105`) with `if (reading.get(column) === controller)`, and add a focused unit/component test in `ui-pages.test.ts` verifying that a facet response resolving after population change or facet close does not populate `extra`.

---

## Coverage, Proof Strength, and Specialist Completeness Check

1. **Requirement & scenario coverage:**
   - All 11 assigned obligations (`REQ-001, REQ-005, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-030, REQ-032, REQ-033, REQ-034`) and all 10 task scenarios (S1–S10) were audited across `behavior-rev`, `domain-rev`, and `invariant-rev`.
   - Exclusions (GenAI tab, coverage prose, Card hydration, UI span dedup, requirement-level discovery, Failed-ID facet/batch, PromQL/custom metric functions, browser histogram math, new member API/table/reducer, result cache, stale `pull_request.generation` consumers) were verified absent.
   - `StatStrip`, `loadObserveOverview`, and `loadExecutionDiscovery` library exports remain intact.
2. **Specialist applicability:**
   - `behavior-rev` (Primary), `domain-rev` (Persistent data, Bifrost/Oracle, tenancy & cross-tier contracts), and `invariant-rev` (UI/Host state, cancellation lifecycle, paging & read budgets) cover every materially affected boundary.
   - Omitted specialists (`repo-rev`, `maintainer-rev`, `system-rev`) leave no coverage gap: cross-tier projections/codegen/rustdoc were audited by `domain-rev` and `behavior-rev`; no new abstraction layer or distributed recovery topology was added.
3. **Proof strength and disclosed limitations:**
   - Recorded limitations in `CLOSE-002` are acceptable under the approved spec and `AGENTS.md`:
     - S8 `WyrdTestServer` `StatementCapture` (`verification_runtime.rs:8284`): valid real-Postgres boundary per `AGENTS.md`.
     - S9 TS wire counts + Rust `query.rs:2382` `StatementCapture`: adequately bounds both Bifrost wire reads and shared `POST /v1/query` PostgreSQL control/permission cost at 1 and 50 rows.
     - S7/S8 `executionsById` non-pruning: approved identity-only exception (`verify/README.md`, S10).
     - S7 unselected retry result: unreachable by writer invariant (`RunState::select` / `runner.rs::conclude`, proven at `pg_durable_verifier_work.rs`), consistent with `AGENTS.md` single-owner testing.
     - S1 SSR placeholders (Decision A) and S4/S5 histogram layout identity (`series.rs:14`): approved/inherent and honestly disclosed.
   - **Proof gap resolved via `FIND-CLOSE-002-2` and `FIND-CLOSE-002-4`:** The `vala-bifrost-redux --lib` lane was not run in full (which hid `DOM-1`), and `/observe/metrics` upstream cancellation had no server-side `abandoned` proof (`INV-1`). Both are captured in the retained findings' closure criteria.
4. **Newly spotted blockers:** None beyond the five confirmed findings above.
