# TASK-004 · Option B + Backend SQL Redesign

**Independent validation — ponytail-rev**

## Candidate identity

| Component | Identity |
|---|---|
| Specification | `SPEC-platform-console`, approved revision 5 |
| Wyrd base | `b8a0bf4088d235912d4c446b2c00e2f169d5ada2` |
| Working-tree code SHA-256 | `07d588e0e9b58b74ccdc412ed053d9a252ea6dd560b4f81439d7280947abb2ba` |
| DataFusion | `0d3876567c3ae78f39f4f5ae4e6e22c2cf7f838b` |

Both Git HEADs independently verified. The working-tree checksum is supplied by the implementation record. Its exact 920-file manifest was unavailable for independent reproduction.

### Specialist coverage

| Reviewer | Assigned boundary | Candidates |
|---|---|---:|
| behavior-rev | Browser journeys, transferred assertions, measurement integrity, closure evidence | 9 |
| domain-rev | Backend SQL, analytical correctness, EXPLAIN, collection and pruning | 6 |
| invariant-rev | Session lifecycle, asynchronous ownership, navigation, investigation state and chart semantics | 7 |

All three reports were available. I independently checked their 22 candidates against production source, tests, the approved specification, TASK-004, Option B remediation and the SQL redesign audit.

This was a read-only validation. No builds, tests, benchmarks or live-server checks were executed.

## Findings Validation

Identifiers B1–B9, D1–D6 and I1–I7 follow each discovery report's original ordering.

| ID | Candidate | Disposition | Verified reason |
|---|---|---|---|
| B1 | Dashboard Reset loses original range | **CONFIRMED** | First brush preserves a null base while replacing URL bounds. Reset subsequently resolves the brushed bounds. Same defect as I2. |
| B2 | Verify budget excludes prohibited traffic | **CONFIRMED** | The assertion restricts recorded requests to `/verification/`. An additional raw query escapes it. The positive control exercises only another Verify request. |
| B3 | Cross-tab restoration proof | **CONFIRMED** | The second tab opens Account without populated investigation evidence. Assertions inspect protected content only after login becomes visible. |
| B4 | Approval and reversed-response races | **CONFIRMED** | Approval immediately confirms. The pending-to-terminal approval transition is absent. The brushed summary accepts every delivery outcome, including cancellation. |
| B5 | Metric values disconnected from groups | **CONFIRMED** | Independent tuple and sorted-value comparisons permit swapped measurements. Explicitly violates §4.4. |
| B6 | Recorder forgets unresolved work | **CONFIRMED** | Document requests increment a shared sequence before commitment. Lifecycle events delete unresolved entries without establishing completion or cancellation. AC-P requires complete settlement. |
| B7 | Transferred browser assertions overclaimed | **CONFIRMED** | Multiple acceptance rows identify tests that exercise different triggers or populations. Existing Account coverage supplies partial evidence but does not close the identified Board transfers. |
| B8 | Missing closure evidence | **DOWNGRADED** | The changed-file manifest and precise assertion mapping remain required under §4. Live `dev:full` is a post-PASS handoff check under the supplied sequencing. |
| B9 | Reviewer attribution in production | **CONFIRMED** | The literal `ponytail:` attribution violates the repository's explicit prohibition on agent references. This is a bounded compliance correction. |
| D1 | Verify silently clamps invalid limits | **CONFIRMED** | `VerifyPage::new` accepts zero and values above 200. The service submits the adjusted query. SQL audit §§5.1 and 15 require rejection before analytical work. |
| D2 | Histogram discovery executes scalar aggregation | **CONFIRMED** | Name-only ungrouped histogram reads execute the scalar window and aggregation before discarding their values. Audit §§12.6 and 15 expressly require separation. |
| D3 | EXPLAIN ordering comparison is incomplete | **CONFIRMED** | Ordered substring matching accepts extra ordering keys and reversed subject direction. The required exact ordering tuple is unproved. |
| D4 | Continuation and drift EXPLAIN coverage | **CONFIRMED** | SQL length substitutes for cursor semantics. Filtered facets reuse an unfiltered position. Review-dependent and drift plans lack required matrix coverage. |
| D5 | Five null review projections | **REJECTED** | The implementation conditionally omits the review join and preserves a stable nullable projection. The governing deletion criteria do not require removing these aliases. No incorrect result was established. |
| D6 | Redundant JSON serialization | **REJECTED** | §5.4 requires one execution path, keyed collection during consumption and exact byte accounting. Those requirements do not prohibit canonical serialization for measurement. The suggested optimization lacks a demonstrated contract failure. |
| I1 | Workbench range bypasses Router | **CONFIRMED** | Explicit time changes update local state while ordinary navigation retains previous URL bounds. Reload loses the applied window. |
| I2 | Dashboard Reset loses original range | **CONFIRMED** | Duplicate of B1. One correction and regression journey suffice. |
| I3 | Shared Dashboard conflict reload | **CONFIRMED** | Explicit latest selection becomes `null`, then nullish fallback reinstates the original shared revision. The discard-and-reload action cannot reach latest. |
| I4 | Late Dashboard save overrides history | **CONFIRMED** | Same-dashboard revision navigation preserves the mounted mutation observer. Its completion can subsequently navigate away from the user's newer selection. |
| I5 | Rejected candidate abandons support reads | **CONFIRMED** | Population rejection clears the outstanding-work reference without cancelling inactive support reads. Subsequent navigation cannot recover those keys. |
| I6 | Chart clipping occurs after series selection | **CONFIRMED** | Out-of-window groups participate in sample detection and consume `MAX_SERIES` capacity before visible points are clipped. Valid in-window groups can disappear. |
| I7 | Product-read authentication expiry | **CONFIRMED** | The shared query error callback handles resource refusal exclusively. Protected analytical 401s have no corresponding session teardown path. |

## Verdict

**VERDICT: FIX_REQUIRED**

The candidate has verified production defects and material evidence gaps. The recorded 34 passing browser cases do not establish the missing behavioral assertions.

The review does not reopen native Variant cardinality, recorded-result selection, trace footer pruning, or the previously established immutable revision cache design. No additional hot-path wait was identified in the reviewed pruning changes.

Live `dev:full` verification remains scheduled after task review PASS.

## Required Remediation

Paths use the following repository-relative prefixes.

| Prefix | Directory |
|---|---|
| `UI` | `crates/wyrd/wyrd-server/wyrd-ui` |
| `V` | `crates/wyrd/wyrd-server-verification/src/control` |
| `A` | `crates/wyrd/wyrd-server-analytics/src` |
| `T` | `crates/wyrd/wyrd-testing/tests` |
| `P` | `changes/active/platform-console` |

Verification selectors below are prospective and target existing cases to extend.

### 1. Session and investigation ownership

#### FIND-004-19 — Protected-read expiry and restoration

**Locations**

- `UI/spa/lib/query.ts:50–62`
- `UI/spa/lib/http.ts:184–195`
- `UI/spa/routes/tenant/TenantLayout.tsx:96–111,168–178,214–219`
- `UI/tests/board.integration.test.ts:2585–2618`

**Requirements** — RT-4, TASK-004 §3, remediation §§3.2 and 5.6.

A protected analytical request can return an authentication failure while the existing session, cached content and Recent remain available. The cross-tab test also permits transient disclosure before login renders.

Route confirmed protected-query expiry through the existing session controller. Restrict teardown to the active client and preserve resource-specific refusal handling. Populate both tabs, hold reconciliation across Back and continuously observe protected content until reconciliation finishes.

```bash
WYRD_UI_BOARD_FILTER='^Metrics lifecycle (cross-tab logout and Back|same-user relogin)$' mise run test:board:ui
```

#### FIND-004-20 — Rejected candidate cancellation

**Location** — `UI/spa/lib/investigation.ts:913–915,999–1005,1073–1087`.

**Requirement** — Remediation §3.2 Apply, step 8.

A rejected population releases ownership of outstanding support requests before cancelling them.

Use the existing cancellation owner on rejection before recording the rejected state. Preserve active independent observers. Hold support reads, reject the population and verify cancellation while the prior applied rows remain available.

Remove the reviewer attribution at `investigation.ts:1197–1198` in the same correction, as required by AGENTS.md.

```bash
WYRD_UI_BOARD_FILTER='^Investigation candidate cancellation and refusal$' mise run test:board:ui
mise exec -- rg -n 'ponytail:' crates/wyrd/wyrd-server/wyrd-ui/spa/lib/investigation.ts
```

The second command must return no matches.

### 2. Workbench and Dashboard ownership

#### FIND-004-21 — Workbench range restoration

**Location** — `UI/spa/features/query/QueryPage.tsx:184–216,668–671`.

**Requirements** — Q-2, remediation §3.1, UI architecture lines 58–65.

A preset or brush changes the executed range without updating the ordinary investigation URL.

Commit absolute bounds through Router while preserving the saved target or draft and ordered parameters. Preserve opaque shared URLs. Assert exact instants after reload and history navigation.

```bash
WYRD_UI_BOARD_FILTER='^Workbench definition and chart round trip$' mise run test:board:ui
```

#### FIND-004-22 — Dashboard range and revision transitions

**Locations**

- `UI/spa/features/dashboards/DashboardPage.tsx:83–98,173–186,212–215`
- `UI/spa/features/dashboards/DashboardPage.tsx:286–313,374–377,521–526`
- `UI/tests/board.integration.test.ts:862–882`

**Requirements** — Remediation §§2.3, 2.4 and 2.6, `P/acceptance.md:387`.

Correct the three distinct transitions at their existing owner.

1. Capture the displayed base range on the first brush. Reset must restore its exact bounds and loaded result without another execution.
2. Distinguish an unset shared revision override from explicit latest. A conflict reload must actually display latest.
3. Apply mutation presentation effects only to the initiating dashboard revision. Release a held save after history navigation and verify that the selected revision and edits remain authoritative.

Preserve layout-equivalent execution observers and immutable cache entries.

```bash
WYRD_UI_BOARD_FILTER='^Dashboard (immutable pinned and latest revisions|layout equivalence and navigation|resize and range execution)$' mise run test:board:ui
```

#### FIND-004-23 — Authored chart range selection

**Location** — `UI/spa/components/Charts.tsx:349–350,424–428,499–522`.

**Requirements** — Q-2, remediation §§4.3–4.4.

Out-of-range groups can exhaust the series limit before valid groups are considered. An entirely out-of-range result can also produce a misleading populated legend.

Exclude rows outside explicit half-open bounds before constructing authored series. Preserve automatic extent inference when explicit bounds are absent. Test excess out-of-range groups followed by an in-range group and an entirely empty window.

```bash
WYRD_UI_BOARD_FILTER='^Charts authored series gaps and brushing$' mise run test:board:ui
```

### 3. Backend SQL

#### FIND-004-24 — Verify limit validation

**Location** — `V/sql.rs:90–98,784`, `V/search.rs:154–164`.

**Requirements** — SQL audit §§5.1 and 15, `wyrd-spec/src/verification/search.rs:179–202`.

Validate supplied limits in the shared page constructor. Default omitted limits to 50 and reject values outside `1..=200` before Oracle submission. Update both production and EXPLAIN callers.

Assert HTTP refusal and zero submissions for `0` and `201`, with successful boundary controls.

```bash
mise exec -- cargo nextest run --locked -p wyrd-testing --test server_verification -E 'test(=pg_verify_search::verify_search_summary_values_and_progressive_reads)'
```

#### FIND-004-25 — Histogram fallback computation

**Location** — `A/observe/service.rs:1012–1039`, `A/observe/sql.rs:1558–1597`.

**Requirements** — SQL audit §§12.6, 12.8 and 15, remediation §4.2.

The name-only histogram path computes and discards scalar plots.

Separate histogram population identification from scalar calculation within the existing statement budgets. Preserve compatibility checks, one-statement ungrouped numeric reads and at most two histogram statements. Inspect the production plan to establish that histogram samples bypass scalar window aggregation.

```bash
mise exec -- cargo nextest run --locked -p wyrd-testing --test server_registry -E 'test(=pg_observe::histograms_refuse_incompatible_bounds_and_unrecorded_extremes) | test(=pg_observe::metric_series_keep_groups_resets_and_every_point)'
```

### 4. Production EXPLAIN evidence

#### FIND-004-8/17 — Ordering, continuation and missing plan branches

**Location** — `T/server_verification/pg_verify_search.rs:553–578,636–673,1807–1888,1922–1987,2026–2052`.

**Requirements** — Remediation §5.5, SQL audit §16.2.

The current matcher accepts additional leading ordering keys and reversed grouping direction. SQL-length comparison cannot establish continuation semantics. Review-dependent searches lack continued bounded plans, and drift has behavioral evidence without the required EXPLAIN coverage.

Correct the shared plan inspection owner.

- Compare normalized complete ordering expressions, including direction and applicable null ordering.
- Obtain facet continuation positions from their corresponding filtered and unfiltered first pages.
- Assert actual continuation comparisons, positional binds and lookahead.
- Exercise review-dependent continuation and both production drift builders at `V/sql.rs:582–630`.
- Add live mutations for extra ordering keys and reversed grouping direction.

```bash
mise exec -- cargo nextest run --locked -p wyrd-testing --test server_verification -E 'test(=pg_verify_search::verify_statements_bound_every_scan_and_sort)'
```

### 5. Browser measurement and journey evidence

#### FIND-004-26 — Recorder settlement and Verify traffic sensitivity

**Locations**

- `UI/tests/support/recorder.ts:134–135,187–210,250–256`
- `UI/tests/support/board.ts:433–435`
- `UI/tests/board.integration.test.ts:2760–2781`

**Requirements** — AC-P, TASK-004 §1, remediation §5.6.

Classify document replacement only after establishing a committed main-document transition. Preserve unresolved current-document requests until completion or demonstrated cancellation. Remove unconditional unanswered-font dismissal.

Check prohibited raw-query traffic against the complete recorder history. Exercise both prohibited mounts as positive controls and prove that a held request prevents premature settlement.

```bash
WYRD_UI_BOARD_FILTER='^(Verify budgets independent support and probe sensitivity|Investigation transport retries and cancellation)$' mise run test:board:ui
```

#### FIND-004-6/15/18 — Missing discriminating browser assertions

**Locations and corrections**

| Location in `UI/tests/board.integration.test.ts` | Required correction | Authority |
|---|---|---|
| `408–412` | Demonstrate lost approval reply, authoritative pending readback, unknown state, Check status and terminal settlement with one mutation. | §1.5 |
| `2783–2797` | Establish successful obsolete summary delivery independently of cancellation and verify retained Reset results. | §5.6 |
| `2097–2103,2132–2142` | Compare each rendered group tuple directly with its seeded value, including absent and literal `(none)` regions. | §4.4 |
| `1194–1268,1478–1516,1558–1605,2454–2517` | Restore the missing transferred interactions listed below. | TASK-004 acceptance transfer, §5.6 |

The following acceptance claims require their actual discriminating triggers before retaining PASS.

| `P/acceptance.md` | Missing proof |
|---|---|
| `375–378` | Verify and Logs workspace replacement, Logs and Trace brush/Reset races, facet history at both populations. |
| `381,405` | Populated Home identity and chooser behavior at both required widths. |
| `387` | Dashboard original-range reuse and competing brush outcomes. Covered by FIND-004-22. |
| `389` | Logs-specific Live hold, distinct arrivals and resume. |
| `394` | Exact 69-of-70 population, paging, restoration and restricted population controls. |
| `399` | Explorer column order, CSV, keyboard resizing and exact Query transfer. |
| `408,414` | Service scope behavior and exact execution-ID WHERE navigation. |

Extend the corresponding existing cases and retain independently selectable failure modes.

```bash
WYRD_UI_BOARD_FILTER='^Execution recovery distinguishes unknown and terminal outcomes$' mise run test:board:ui

WYRD_UI_BOARD_FILTER='^(Metric values identity grouping and overflow|Verify budgets independent support and probe sensitivity)$' mise run test:board:ui

WYRD_UI_BOARD_FILTER='^(Investigation Live hold and brush|Facets independent cache and continuation|Verify population authorization and restoration|Logs selected detail and history|Trace origin and exact correlated logs)$' mise run test:board:ui

WYRD_UI_BOARD_FILTER='^(Home independent sections and selection recovery|Metrics lifecycle Account workspace replacement|Metric values discovery selection and reset|Workbench definition and chart round trip)$' mise run test:board:ui
```

### 6. Candidate evidence

#### FIND-004-27 — Reproducible closure record

**Location** — `P/tasks/TASK-004-investigation.md:209–235`.

**Requirements** — Option B global rule 10 and integrated handoff §4.

The candidate record provides aggregate counts and test titles without the complete changed-file manifest and exact assertion mapping required to reproduce closure.

Record the corrected candidate's tracked and untracked manifest, checksum procedure, focused commands, results and assertion locations. Preserve historical evidence and reconcile the affected acceptance rows against the corrected cases.

```bash
mise exec -- git diff --name-status HEAD
mise exec -- git ls-files --others --exclude-standard
mise exec -- git diff --check HEAD
```

**Post-PASS handoff:** Execute `mise run dev:full` and record the seven §5.8 interactions at 1280px and 1440px, including identities, visible results, request counts and browser errors. Its current omission does not contribute to this verdict.