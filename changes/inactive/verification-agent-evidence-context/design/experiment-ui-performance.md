# Locked Experiment UI journey and performance requirements

Status: finalized for the page flows, data ownership, reuse, pagination and
verification agreed by the maintainer. This locks the design below; it is not
specification approval or authorization to implement production changes.

## Problem and outcome

A scientist reviews an Experiment's trial Runs, compares promising trials and
inspects their recorded results. The approved mock defines the presentation.
The implementation must make this journey work with both small and large data,
without per-row, per-file or per-chart read loops.

## Locked sources and reuse

- PostgreSQL's Card registry supplies Experiment identity, definition and
  versions. Upload coordination is internal server state, never UI data.
- Bifrost supplies Run metadata, parameters, metrics, hardware, associations,
  native output bindings/rows, verification evidence and stored-object metadata.
- The authoritative Run status is the latest recorded Run revision in
  `bifrost.experiments.runs`, shared by the list and selected Run views.
- `bifrost.storage.objects` is the source of truth for file inventory and object
  metadata used by previews/downloads. No PostgreSQL manifest/upload fallback.
- Actual file bytes come from object storage through existing authorized readers.
- Carry loaded Run identity, name, status, start time and comparison selections
  across tabs. Reuse loaded parameter, association, file and sample data where
  it satisfies the new view. Fetch only missing or explicitly refreshed data.
- Direct links/reloads load required metadata once. Active data uses one shared
  refresh owner. Switching tabs alone does not reread `experiments.runs`.
- Reuse is scoped to the authenticated tenant, exact Experiment version, Run
  and query. A changed selection/filter cannot display an obsolete response.

## Pages, in user order

| Page | User journey | Data source and reuse |
|---|---|---|
| Experiment Runs | Review trial names/status/times, parameter and latest-metric columns; filter/sort/page; select a row; compare trials | Base rows: latest `experiments.runs` revisions. Parameter columns: `experiments.parameters`. Metric columns: `experiments.metrics`. Selected details reuse this data; the selected curve uses metrics and exact Model/Data refs use associations. |
| Metrics | Choose a metric; inspect recorded points as chart/table; compare selected Runs; move through history or follow an active Run | `experiments.metrics` supplies names, values, steps and timestamps. Carry loaded Run metadata and selections forward. Reuse loaded points across presentation changes. |
| Parameters | Inspect names/types/values; filter keys or values; compare Runs side by side; show only differences | `experiments.parameters`, scoped to exact Experiment/Run IDs. Reuse loaded values and fetch additional values needed for the page. Recorded parameters are read-only; authored defaults do not fill missing values. |
| Artifacts | Browse the left directory, select a file, preview it on the right, search/page or download its original | Join current `experiments.associations` Artifact bindings to `storage.objects`. Reuse loaded Run/file metadata. Selecting a file uses the existing authorized reader; acquire bytes only when needed. |
| Plots | Browse recorded image thumbnails; select one to open the same file in Artifacts | Reuse the same association/object inventory and file metadata. Load bounded thumbnails lazily, not all originals. Stored plot files are distinct from the Metrics page's curves. |
| Hardware | Inspect the producing machine/process's recorded CPU, memory, network and disk measurements where available | Enabled state/limitations reuse `experiments.runs` metadata. One bounded `experiments.hardware` sample read supplies all visible charts. Keep producer/resource/scope/unit series separate. Missing is not zero. |
| Lineage | Inspect what the trial consumed/produced and its code provenance; follow exact Card refs; inspect judgments on exact Model versions | Associations: `experiments.associations`. Repository/commit/source details reuse Run metadata. Judgments use Bifrost verification records and the authoritative selected result. Reuse loaded associations; fetch further associations/evidence only when needed. |

All Bifrost names above are under `bifrost`. All pages preserve the approved
mock's layout, accessible row selection, comparison interactions and previews.
Native table outputs belong within selected-Run output inspection, not an extra
top-level page. Bindings come from the recorded Run and only the selected output
table is queried through the existing Bifrost query owner.

## Shared listing pagination

Reuse the repository's existing server/client pagination contracts and UI
listing controls. Do not add a separate pagination framework or implement an
independent paginator for every Experiment tab.

- Every listing is bounded at its source: Run rows, parameter names, metric-name
  choices, Artifact/file search, plot entries, associations/evidence, output
  bindings and registry versions use the applicable existing owner.
- Filtering and sorting happen before selecting a page. Latest Run revision,
  latest metric, current Artifact binding, object retry deduplication and
  deletion semantics are resolved before their display page is selected.
- Preserve stable ordering and the owner's continuation semantics. No automatic
  fetching of all pages, client-side sorting/filtering of an incomplete dataset,
  or per-item read hidden inside one HTTP request.
- Listing filters, sort and cursor/page state use the existing host URL patterns
  so reload and Back/Forward restore the same selection. Reset pagination when
  its population changes; a cursor cannot continue a different query.
- Return explicit continuation; distinguish no results, end of results, loading,
  denied and unavailable states. Do not present a loaded page as the full dataset.
- Charts/history and file-reader pages reuse their existing owner-specific
  continuation/range behavior. Do not force arbitrary native rows into a fake
  stable keyset or create a new result store for this design.

## Query verification at small and large sizes

The UI must test its actual reads through the real server and repository data
owners, not only mock components or SQL-string assertions. Extend existing
integration/browser and query-owner tests; do not add a benchmark requirement.

For every listing and applicable filter/sort/aggregate, cover:

1. Empty and one-item populations, below a page, exactly a page, and one item
   beyond a page. Assert actual values, displayed counts when present, page
   bounds, continuation and exhaustion.
2. A large population spanning many pages, with substantial unrelated data and
   multiple relevant time partitions where the schema uses them. Record fixture
   sizes. Assert exact filtered results/counts and selected identities, including
   items beyond the first page; never derive the expected answer from the query
   under test.
3. Actual PostgreSQL statements and Bifrost SQL statements for full page loads
   and user interactions at both sizes. Record their counts separately and
   include infrastructure/auth/catalog statements in the complete capture.
   Assert that fetching the same-sized page does not introduce additional
   statements per Run, file, parameter, comparison or chart as data grows.
4. Continuation through the complete fixture without duplicate/missing entries,
   including tied sort values, filter changes, different page sizes supported
   by the owner, URL restoration, empty/last pages and selection races.
5. Reuse across tabs: Runs to Metrics/Parameters/Artifacts/Plots/Hardware/Lineage
   does not reread already-available Run metadata merely because navigation
   occurred. Compare one versus multiple selected Runs and one versus multiple
   charts. Reuse loaded parameter/file/sample data when the requested view is
   already satisfied; direct links load their dependencies once.
6. Source correctness: latest revision/metric ordering, typed parameter values,
   exact association identities, completion retry deduplication, deletion
   dominance, selected Verifier outcomes, denied content and degraded sources.
   No wrong counts, fabricated zeros, PG object fallback or stale response wins.
7. Returned rows/bytes and rendered rows/points remain bounded. Inspect physical
   plans and actual scan metrics for projection, source predicates and pruning;
   record relevant timing at both sizes. A fixed statement count alone is not
   sufficient evidence of an efficient or correct query.

The final query plan sets and tests concrete per-interaction statement counts
against these journeys. No arbitrary numerical budgets, latency claims or test
population sizes from the rejected proposal are adopted by this agreement.
Existing owner page sizes/limits and testing lanes are reused unless the
maintainer agrees a concrete need to change them.

## Reuse evidence and authority updates

The sibling UI-refresh audit showed version crawling, per-row full-Card reads,
unbounded parent payloads and repeated source scans. These are the failure modes
this design's set reads, reuse and real count/scan tests must prevent. Existing
owners are `Tracking`/`HistoryReader`, `ObjectInventory`, the Card registry,
authorized storage/readers, Oracle and shared UI loaders/listing controls.
Extend the appropriate owner; do not build a parallel Experiment read engine.

The maintainer explicitly approved alignment of the stale manifest-serving
contract with Bifrost object truth. Approved spec revision 19 and the owning
architecture now record the shared source, not an Experiment-only exception.
Implementation must correct and verify shared Card/storage readers accordingly;
the documentation update is not evidence that those readers have changed.

## Removed proposals and handoff

The previous separate UI recording-completeness workflow, 16-output-table
cutoff, proposed query-count/latency numbers and new read API are withdrawn from
this design. They must not be copied into TASK-006 or a specification as agreed
requirements.

These page flows, sources, reuse, shared pagination and small/large-data query
verification are locked and incorporated into approved spec revision 19 and
TASK-006. Exact SQL factoring and endpoint choices remain implementation-owned
within that contract. No production implementation, commit or push is performed
by recording this approval.
