# TASK-004-06 — Independent review

**FIX_REQUIRED — One finding closed, two evidence gaps remain.**

### Candidate verification

| Check | Result |
|---|---|
| HEAD `02760d6e41a1cd9081dc8d788f5603287e3b69bd` | PASS |
| Manifest SHA-256 `71396c82d3162748bbeab7a51ca2a2754353a3621706e98d8b014a954b5c20cb` | PASS |
| All 65 file hashes, rechecked at completion | PASS |
| Approved spec revision 5 | Confirmed |
| Supplied verification gates | Accepted |
| 75 pre-existing file-size violations | Waiver honored |

One independent remediation validator and two focused reviewers examined the remaining evidence gaps. No builds, tests or fresh discovery were performed.

### Closure assessment

| Finding | Status | Assessment |
|---|---|---|
| FIND-004-12 | **CLOSED** | Execution revision mapping and history regression covered. |
| FIND-004-6/15/18 Metrics | **OPEN** | Successful late delivery remains unproven. |
| FIND-004-8/17 EXPLAIN | **OPEN** | Two timeline plans bypass sort inspection. |

All nine prior closures and the passed Execution, Verify and Trace portions remain closed.

### FIND-004-12 — PASS

`DashboardPage.tsx:130–169,240–251` records the equivalent execution revision before updating the asset cache.

`board.integration.test.ts:1829–1958` exercises the same-document `42 → 77 → 42 → 77` history sequence and verifies zero additional executions for loaded, pending and failed layout saves.

### FIND-004-6/15/18 Metrics — EVIDENCE_GAP

`spec.md:208`, `acceptance.md:390`

Equal bounds, clearing before B resolves and B-first ordering pass inspection.

Three gaps remain in `board.integration.test.ts`:

- **174–194:** Successful `route.fulfill()` completion does not establish browser receipt. Chromium can suppress fulfillment errors following cancellation.
- **1435–1457:** The held HTTP 200 body is never inspected. An incorrectly ungrouped response could satisfy every chart assertion.
- **1514–1515:** Tenant A’s delivery result is ignored.

The production query passes an abort signal through `queries.ts:671–673`. Cancellation is therefore a concrete alternative explanation for the passing assertions.

**Correction:** Verify the held response contains both regional series, observe successful browser-side receipt before asserting discard, and distinguish confirmed Account cancellation from unexpected delivery failures. Correct the closure claims accordingly.

### FIND-004-8/17 EXPLAIN — EVIDENCE_GAP

`spec.md:202`, `acceptance.md:501`

Physical predicate rendering through `phase1_source.fmt_extra`, removal of the fused-scan bypass and independent rejection reasons for all three controls pass inspection.

The remaining gap is in `pg_verify_search.rs:649–655,763–774,834–838`. Both timeline variants set `bounded_order = false`, skipping the entire `SortExec` inspection.

Timeline SQL legitimately groups without requiring top-k ordering. An unexpected unbounded sort in either plan would nevertheless pass.

**Correction:** Inspect every `SortExec` across all ten plans. Condition only the mandatory top-k check on `bounded_order`. No production SQL change is required.

### Remaining remediation

Restrict the next round to these two evidence gaps and their corresponding acceptance claims. No additional product requirements or external hot-path waits were identified.

The workspace is read-only. This report is delivered inline, and the existing empty `review/task-004-06/verdict.md` remains unchanged.

VERDICT: FIX_REQUIRED