# TASK-004 · Independent review · task-004-03

**FIX_REQUIRED — 2 CLOSED, 10 OPEN.**

Verified `WORKING_TREE` at HEAD `02760d6e41a1cd9081dc8d788f5603287e3b69bd`, the supplied manifest digest, and all 63 file hashes. Reviewed against approved spec revision 5. Accepted the supplied passing command results and existing file-size waiver. No commands executed tests or builds. No files modified.

## Implementation defects

| Finding | Status | Closure assessment |
|---|---|---|
| FIND-004-1 | **OPEN** | `sqrt(coalesce(status, 'bad')) > 0` still passes validation. `AnyScalar` erases the known text type and satisfies numeric expectations. `query/floor.rs:568,795–801,862–866,970–975,1084–1092`. |
| FIND-004-4 | **OPEN** | The guard releases when the list settles, while the new window starts independent support reads. Slow summaries, facets or timelines can overlap the next tick. `VerifyPage.tsx:323–357,432–459`, `ObservePage.tsx:413–420,491–516`, `spec.md:76`. |
| FIND-004-5 | **OPEN** | Authored edges and finding selection are implemented. Pagination cursors remain local, and an exact publication miss falls back to step/name, potentially selecting another attempt after reload. `ExecutionPage.tsx:135–140,222–225,296–333,1113–1139`. |
| FIND-004-7 | **OPEN** | Queue-free membership works in one statement. The replacement exports the complete input map and retrieves all matching members before paging in Rust, violating the 50-member projection contract. `control/search.rs:799–801,833–844,872–893`, `design/backend-reads.md:208–214`. |
| FIND-004-10 | **OPEN** | The 20,000-sample truncation is removed. Grouped histograms now require three sequential reads against the approved two-read budget. `observe/service.rs:1423,1491,1499–1531`, `design/backend-reads.md:80,114–119`. |
| FIND-004-11 | **CLOSED** | Both navigation paths preserve originating filters, and Trace emits the correct typed fields. `ObservePage.tsx:1439–1447,1578–1586`, `TracePage.tsx:218–232`, `queries.ts:713–715`, `board.integration.test.ts:1079–1082`. |
| FIND-004-12 | **OPEN** | Shared empty Home and the six-hour default are fixed. Layout saves during pending or failed execution still enable another `/execute` because cache reuse requires existing data. `DashboardPage.tsx:132–144,217–230,302–318`, `HomePage.tsx:87–119,211`. |
| FIND-004-13 | **OPEN** | Hydrated saved references survive ordinary saves. Switching from chart A to B retains A’s definition and revision while B loads. Saving immediately can overwrite B when revisions match. `QueryPage.tsx:183–198,238–264,329–335,408–420,476–487,763`. |
| FIND-004-14 | **CLOSED** | Creation and resolution enforce paired IDs and positive revisions. Query Share supplies the pair. `short_links/service.rs:68–72,156,219–236,343–369`, `state.rs:60–76`, `QueryPage.tsx:385–394`. |

## Evidence gaps

| Finding | Status | Closure assessment |
|---|---|---|
| FIND-004-6/15/18 | **OPEN** | Independent Verify IDs and real continuation retry improve coverage. Browser recovery still exercises Cancel only. Subject and WHERE remain redundant against the fixture. Metrics holds names across full navigations. Trace reaches ten spans instead of the required 10,000-span tie. `board.integration.test.ts:211–235,441–453,649–677,784–834,1151–1173,1184–1226`, `acceptance.md:390,498`, `TASK-004-investigation.md:39,47`. |
| FIND-004-8/17 | **OPEN** | Exact tied predecessors and in-flight cancellation are demonstrated. Generic EXPLAIN tokens cannot establish scan pruning. The drift budget surrounds only empty history, and support operations lack corresponding budget assertions. `pg_verify_search.rs:463–521,781–870,906–943`, `acceptance.md:501`. |
| FIND-004-16/17 | **OPEN** | Configured expiry is demonstrated. EXPLAIN changes the production lookup projection and substitutes a derived-table DELETE with batch 50 for the production CTE with batch 500. Index-name checks permit additional sorts or full scans. `pg_observe.rs:201–230,352–364,376–402`, `wyrd-sql/src/queries/short_links.rs:122–132,164–184`, `short_links/service.rs:35,260`, `spec.md:202`. |

## Remediation boundary

Retain the two closed findings. Restrict the next remediation to the seven remaining implementation defects and three evidence groups above. Prioritize the chart overwrite path, incorrect producer selection, and analytical read-budget regressions. Correct the corresponding closure claims in `TASK-004-investigation.md:122–134` and `acceptance.md`.

The supplied green runs establish execution success. The remaining assertions and production paths prevent acceptance.

VERDICT: FIX_REQUIRED