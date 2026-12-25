---
id: TASK-014
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [REG-3, REG-2, Q-1, AC-3]
depends_on: [TASK-013]
---

# Compare recorded Runs and current outputs

Enter from 013’s exact Experiment. Extend `Tracking` and its history reads. Reuse file authorization, the SDK-seeded workspace and shared browser launcher. Keep Run authorization ahead of aggregation.

**[Focused proof](README.md#focused-checks)** — Focus `server_registry/pg_experiment_tracking`. Restore Chromium in `server_platform/pg_experiment_ui_e2e` using only its case from the [Experiment selection](../acceptance.md#experiment-browser-selection). Retain coordination-cleanup and current-path checks. Apply [Experiment limits](../design/product-reads.md#experiments).

## Acceptance

1. **REG-3** — Select Runs in a known order. Compare repeated metrics, parameters, plots and hardware across tabs and refresh. Distinguish provisional, missing and measured zero. Preserve selection across failed sections, navigation and late replies.

2. **REG-3** — Measure initial comparison plus curves at two requests, two browser waves and seven Bifrost statements. Page only missing curves. Batch lineage by up to 20 Model UIDs.

3. **REG-3** — Replace a table with a file at one path. Resolve latest sequence and ordinal before kind. Reject the stale UID. Check empty tables, isolated HTML, exact download bytes, denied Run and table access and foreign tenant refusal. Observe actual output visibility after coordination cleanup.

## Candidate evidence (base `e08e54fa1`)

No migration, dependency, Cargo feature, SDK method, CLI command or MCP tool. Runs is the first tab of an Experiment Card at `/t/{tenantKey}/cards/detail`.

New reads under `/v1/tenants/{tenantKey}/experiments/runs`: `POST compare`, `POST metric-histories`, `POST {run_id}/hardware`, `POST {run_id}/tables`, `POST {run_id}/table-preview`. `GET {run_id}/files` accepts one exact `path`.

**1. Selection and comparison** — `browse Runs, open one Run, …` in `tests/experiment.integration.test.ts`. Two Runs selected in a known order keep it through comparison, reload, a refused curve read, a tab change, another Run and Back. Exact curve points, latest values and parameters are read from the page. A running Run says Provisional, an unrecorded metric says Not recorded, and a measured zero says 0. A Run recorded without hardware says so and sends no hardware request. A refresh shows a newly recorded 0.945. A Run reply and a table reply that arrive after the reader moved on change nothing.

**2. Cost**

| Read | HTTP | Browser waves | Bifrost statements |
| --- | --- | --- | --- |
| Comparison with its first curves | 2 | 2 | 5 + 2 |
| 1 curve, or 12 curves | 1 | 1 | 2 |
| 2 or 3 compared Runs | 1 | 1 | 5 |
| Hardware page; page of tables, or one exact path | 1 | 1 | 2 |
| One exact file path | 1 | 1 | 3 |
| Table preview, 0, 3 or 60 rows | 1 | 1 | 3 |

`pg_experiment_tracking::runs_compare_and_show_current_outputs_at_a_fixed_cost` counts the statements; the browser journey counts requests and waves. More points are read only for the curve that has them (one request). A Run with 21 linked Models asks for judgments of 20, then of 1. Plan tests in `experiments/history/tests.rs` show each new read filtering at its scan and stopping at its page size.

**3. Current outputs** — the same server journey replaces a table with a file at one path: the path leaves the table listing, the file is found there, and the old table UID is refused (422) before any row is read. An empty table keeps its columns. Comparison, tables and previews answer unchanged after `wyrd.experiment_runs` rows are deleted. A caller without Card read gets 403 everywhere; one with Card read but no table read gets 403 for table rows only; another workspace gets 404. In Chromium, stored HTML runs no script and cannot reach the page, and text, binary and replaced-path downloads equal the stored bytes with `nosniff` and `attachment`.

**Found and corrected**

- Table previews showed Wyrd's own `workload_card_uid` column. They now use the server's reserved-column rule.
- Large hardware sizes were cut off at the chart's left edge and read as smaller numbers. Sizes are now drawn in MiB or GiB, and the legend shows each line's pattern.

**Visual check** — list, comparison and all seven Run views captured at 1440, 1280 and 390 in both themes. No page is wider than its viewport. A representative set was inspected against the studies.

**Review round 1 corrections**

- **READ-2, live authorization** — Run reads are answered by SYSTEM queries, so a grant revoked mid-read went unnoticed. `HistoryReader::open_for` now admits the caller's stream authority and `HistoryReader::release` confirms it before any answer leaves. That covers Run detail, search, comparison, both metric reads, hardware, artifacts, files, tables and table preview over HTTP, MCP and hosted tools. `a_read_that_outlives_its_callers_grant_answers_nothing` parks each of the ten reads after its first rows, revokes the grant, and requires 401 `authority_changed`.
- **REG-3, current output** — `RunFile` and `RunTable` now carry the reference's `run_sequence` and `record_ordinal`, and the page opens the later one. Storage time no longer decides. In Chromium, an older stored file takes a table's path between the page's two reads.
- **PERF-1, cancellation** — loading more points is aborted when the view or its curves change. In Chromium, the held request ends as `aborted` after the server answered it, and the points load on return.
- **Assertions** — the request checks count every product request, with no path filter. A full page load also reads its exact Card and the signed-in viewer, which the filter had hidden; actions inside the page read neither.

**Hot paths** — no wait is added or moved on verification, gateway, Scribe append or Oracle. The scheduled query outcome now also returns the schema it already decoded.

**Checks**

- `mise run dev:test -- wyrd-spec 'test(experiment::)'` — 6 passed
- `mise run dev:test -- wyrd-server-registry 'test(experiments::)'` — 12 passed
- `mise run dev:journey -- server_registry 'test(pg_experiment_tracking)'` — 10 passed
- `pg_experiment_ui_e2e::experiment_ui_journey` by the [Experiment browser selection](../acceptance.md#experiment-browser-selection), that case only — passed with its 4 Chromium cases
- `flock /tmp/wyrd-identity-providers.lock env WYRD_UI_BOARD_FILTER='^(Registry exact Card links and version bindings|Registry file previews and downloads)$' mise run test:board:ui` — 2 passed; they cover the shared Card page and file viewer; not rerun for the review corrections, which do not touch either
- `mise run ui:check` — 140 passed
- `mise run codegen:check`, `mise run fmt:check`, `git diff --check` — clean
- `mise run dev:lint --` `wyrd-spec`, `wyrd-server-auth`, `wyrd-server-bifrost`, `wyrd-server-registry`; Clippy with `-D warnings` on the `server_platform` and `server_registry` test targets and the `gen_schemas` example — clean

**Not clean**

- `lint:workspace:governance`, an optional check here, already fails on the base. `history.rs` is back under the line limit after its tests moved to `history/tests.rs`; `identity_ui_e2e.rs`, already over it, grew by four lines.
- One `test:board:ui` run was started with the wrong filter variable, so Account cases ran unfiltered until it was stopped. It showed `Account cold load overlaps session and route module, …` failing, and it fails alone too: it expects opening Registry to read nothing, while Registry lists Cards (`GET cards?limit=50`). This change does not touch that page or read. The base was not run to confirm it.
