# SQL remediation decisions

> Superseded by the maintainer's design reset. Only Bifrost client updates and
> table-schema decisions remain approved. Other decisions/recommendations below
> are historical and must not guide implementation. See the
> [replacement TASK-006–008 proposal](tasks-006-008-proposal.md).


Maintainer-approved decisions only. Implemented before TASK-006 resumes.

Later decisions amend the earlier numbered decisions they identify. The current
write/read scope and remaining questions are consolidated in
[synchronous-bifrost-proposal.md](synchronous-bifrost-proposal.md). Earlier
exploratory recommendations do not override these decisions. This is design
agreement; the approved spec still needs revision before affected implementation.

1. **Browser requests use the existing `AuthorityCache`.** Cookie-authenticated
   requests read grants from `AuthorityCache`, like bearer requests, instead of
   `TenantAuthority::load` per request. The full PostgreSQL check runs once at
   login/issuance. A warm request issues 0 authority statements.

2. **Browser session validity is cached per server for 5 seconds.**
   (Amended: standard short-TTL session cache; no listener, confirmation loop
   or reconnect handling.) Revocation or sign-out deletes the entry on the
   handling server before the request returns; other servers drop it within 5
   seconds. A failed reload refuses the request. Absolute expiry (12 hours)
   and the recent-login window are checked on every request. A warm request
   issues 0 session statements.

3. **The UI server fetches identity only for page renders.** `hooks.server.ts`
   calls `GET /auth/browser/session` only for page loads that render a page.
   Data-only `+server.ts` routes (Experiment reads, thumbnails, downloads,
   panel loads, actions) skip it and forward the tenant's session cookie; the
   Rust server authenticates the data call itself. Verified: those routes use
   only `session.api` and `session.client`, never the tenant name, username or
   permissions. A thumbnail or data request makes 1 server call, not 2.

4. **Every read runs as the signed-in user or service.** Experiment history
   and file-list reads run under the caller's own identity; Bifrost checks each
   read against that caller's RBAC permissions and audits it under that
   caller. The SYSTEM read path for Experiments is deleted. Reads never
   circumvent the permission system; if a read needs SYSTEM to succeed, a
   permission is missing and must be added instead.

   - **Caller-started reads run as the caller.** Execution status, progress
     and publication downloads run as the signed-in user or service, with
     permissions checked on every read, not as SYSTEM after a parent check.
   - **Scheduled and background work runs as its owner.** A Trigger, schedule
     or binding records the owning user or service (the queued run's
     subject). Each run checks that owner's current permissions when it
     starts; if the owner lost access, the run fails with a permission error
     and never falls back to SYSTEM. Long-lived schedules should be owned by
     a Service account.
   - **SYSTEM is limited to internal maintenance** that reads no tenant data
     on anyone's behalf (compaction, startup checks, tenant provisioning).
     It is never used to read for a caller.

5. **Card reads take the `change/wyrd-ui-refresh` changes, plus kind-specific
   checks, and no Card cache.** Reuse the refresh branch's Card read: files
   from the PostgreSQL manifest in the Card's transaction, never Bifrost
   (`2db5590f58`); outbound relationships only (`a71d0e441`); related Cards
   and batch lookups as one bounded statement per page (`92a1d81fe`,
   `da1b9fd9e`, `259525da1`). In addition, Repository status runs only for
   Repository Cards and drift status only for drift Verifiers. Opening a Card
   is about 3 statements in one transaction.

6. **Runs table and Run header read the PostgreSQL Run row.** Status, start
   and end times, parent, name, labels and description come from
   `wyrd.experiment_runs`, updated in place. The Runs table is one indexed page
   query, newest first, on `experiment_runs_by_experiment (data_tenant_id,
   experiment_card_uid, started_at DESC)`; a page of 50 reads 50 rows. The Run
   header is one primary-key lookup. No cache. The caller needs `card:read` on
   the Experiment Card under its own RBAC.

7. **Parameters: no change.** A Run records its parameters; the UI shows a
   Run's parameters with one query for that Run, as today.

8. **Latest metric value is one sorted, limited query per series.**
   `SELECT ... FROM bifrost.experiments.metrics WHERE run_id = ? AND name = ?
   ORDER BY step DESC, observed_at DESC, run_sequence DESC, record_ordinal DESC
   LIMIT 1`, per metric name shown. The metrics table's within-file sort adds
   `observed_at DESC` after `step DESC`, so the newest point is first whether
   or not the producer sets step (step defaults to 0, as in MLflow). The
   `GROUP BY` aggregation over every point is deleted. No new table.

9. **Run completeness is the PostgreSQL Run row's status.** The UI and reads
   use `wyrd.experiment_runs.status` (and `ended_at`). `complete_cte`,
   `output_sql`, `settle_outputs` and the per-read row counting across the
   parameters, metrics, hardware, associations and output tables are deleted.

10. **`state` is removed from `wyrd.experiment_runs`.** The JSONB `state`
    column is deleted. Parameter digests are not kept in the Run table.

11. **Parameters stay in Bifrost; first value wins.** A parameter is immutable,
    so append-only `bifrost.experiments.parameters` is its home. The Parameters
    read takes the earliest row per name (lowest `run_sequence`); later rows
    for the same name are ignored. The server no longer refuses a second value,
    and `ExperimentParameterConflict` is removed from the spec.

12. **`log_card` links to existing Cards are dropped.** Links to Cards that
    existed before the Run are not recorded (Cards the Run registers are; see
    decision 16). REQ-006 `log_card`, the
    `input|output` role, and the Model/Data association search filters are
    removed from the spec. `bifrost.experiments.associations` is deleted.

13. **An artifact path is logged once per Run.** Re-logging the same
    `(run_id, path)` is refused, so each Run path is unique in
    `bifrost.experiments.artifacts`.

14. **Files read `storage.objects` under its existing event-log contract.**
    The Files query collapses repeated `storage_path` rows from upload retries
    and hides Cards that have a `deleted` row.

15. **Every Bifrost read filters on its partition time and `run_id`.** The
    Run's `started_at` and `ended_at` come from the PostgreSQL Run row and bound
    each query: `run_started_at = ?` on parameters and artifacts,
    `observed_at BETWEEN started_at AND coalesce(ended_at, now)` on metrics and
    hardware, and `recorded_at >= started_at` on `storage.objects`.

16. **Three separate tables for what a Run saves and registers.**
    - `bifrost.experiments.artifacts (run_id, run_started_at, path,
      storage_path, recorded_at)`: one row per file the Run saved (plot, PNG,
      TIFF, PDF, ...). `path` is unique per Run (decision 13). Files are the
      Run's own objects; `log_artifact` and `log_plot` create no Artifact Card
      per file. Joins `storage.objects` on `storage_path`.
    - `bifrost.experiments.run_cards (run_id, run_started_at, card_uid,
      card_kind, card_name, card_version, recorded_at)`: one row per Card the
      Run registered (for example a Model Card from `log_model`). Carries the
      Card reference so Lineage needs no registry lookup. No role or path.
    - `bifrost.storage.objects`: the stored bytes, unchanged.

17. **`bifrost.experiments.runs` is kept as the Run row's history.** It is
    append-only and never read by the UI's current-state views. A row is
    staged through the process Scribe outbox after the PostgreSQL commit
    whenever the Run row's metadata changes: start, label, description or
    hardware update, bound output, and end (`service.rs:730`, `:806`, `:955`,
    `:1149`). Accepted metric, parameter and hardware batches update the
    PostgreSQL row's counters but write no history row. The `expected_*`
    completeness columns are removed (decision 9).

18. **`bifrost.experiments.hardware` is a plain sample table.** Columns:
    `experiment_card_uid`, `run_id`, `name`, `value`, `observed_at`; daily
    partitions on `observed_at`, sorted `run_id, observed_at`. `producer_id`,
    `scope`, `resource_key`, `unit`, `sample_interval_ms` and `record_ordinal`
    are removed; per-core CPU, if kept, is another name (`cpu.core.N`). The
    Hardware tab is one query: `SELECT name, value, observed_at FROM
    bifrost.experiments.hardware WHERE run_id = ? AND observed_at BETWEEN S AND
    E ORDER BY observed_at`. `hardware_sql` and its `SELECT DISTINCT` are
    deleted. (OpsML: one row per sample, one query by run ordered by time;
    MLflow: system metrics as ordinary metrics.)

19. **The whole UI loads only what the current page or tab shows.** Following
    SvelteKit convention, data loads on demand: a tab's data is prefetched
    when the user hovers its link and loaded when it is clicked. Opening a Run
    reads only the Run row; metrics, hardware, artifacts and other tab data are
    read only when that tab is hovered or opened. No page or server read
    loads data for a page or tab the user is not on. `get` stops loading every
    metric history, Card link and hardware name up front
    (`service.rs:1170-1176`). This applies to every UI page, not only
    Experiments.

20. **Run metadata is columns on `wyrd.experiment_runs`, history in
    `experiments.runs`.** Columns: `run_name`, `description`, `labels` (JSONB
    map, updated in place), `source_repository_uid`, `source_commit`,
    `source_uri`, `source_dirty`, `hardware_enabled`, `hardware_limitations`,
    `start_hash`. `bifrost.experiments.runs` carries the same columns plus
    `recorded_at` (decision 17).

21. **The UI reads Runs only from Bifrost.** No UI page reads
    `wyrd.experiment_runs`; PostgreSQL stays on the write path only (start and
    request retries, sequence numbers, refusing writes to a finished Run,
    building each history row).
    - Runs table and search: the latest record for every Run:
      `SELECT * FROM bifrost.experiments.runs WHERE experiment_card_uid = ?
      AND run_started_at BETWEEN ? AND ? QUALIFY row_number() OVER (PARTITION
      BY run_id ORDER BY recorded_at DESC) = 1 ORDER BY run_started_at DESC
      LIMIT 50`.
    - Run page: the same latest record for one Run: `WHERE run_id = ? AND
      run_started_at = ? ORDER BY recorded_at DESC LIMIT 1`.
    - The Run's start time comes from its UUIDv7 `run_id`; its end time from
      the latest record, or now while running.
    - Revises decisions 6 (no UI read of the PostgreSQL Run row), 9 (status
      from the latest record), 15 (bounds from `run_id` and the latest record)
      and 19 (opening a Run reads its latest record).

22. **Runs search: one operation for the UI and the SDK's `search_runs`,
    with MLflow filter parity.** The base is decision 21's latest record per
    Run in a required start window.
    - The filter uses MLflow syntax, parsed and checked by the existing
      `normalize_predicate` (`query/floor.rs`), with a column resolver that
      accepts `attributes.<col>`, `labels.<key>`, `params.<name>` and
      `metrics.<name>`. Each `params.<name>` named adds one join to
      `experiments.parameters` (first value); each `metrics.<name>` adds one
      join to `experiments.metrics` (latest point per Run).
    - Grammar is Observe's: `=`, `!=`, `<`, `<=`, `>`, `>=`, `IN`, `NOT IN`,
      `LIKE`, `ILIKE`, `BETWEEN`, `IS NULL`, `AND`, `OR`, `NOT`; no functions,
      subqueries or parameters.
    - `order_by` on any of those fields (default start time, newest first),
      `LIMIT` plus a cursor. The free-text box is
      `attributes.run_name ILIKE '%text%'`.
    - Runs as the caller under its RBAC on each table read.
    - New code is only the column resolver and the join builder; the parser,
      grammar check, RBAC check and execution are reused.

23. **Full SQL uses the existing Query page.** Runs search has an "Open as
    SQL" action that opens the Query page with the generated SQL filled in;
    it runs through `bifrost.query` as the caller. SDK users use
    `Bifrost.query`. No new query engine or surface.

24. **UI reads use SvelteKit as is.** Each page or tab's `load` reads only its
    own data; hover prefetch and navigation are SvelteKit's own. No custom
    read memo, shared-promise map, client cache or cancellation layer; any
    existing Experiment read memo of that kind is deleted.

25. **Plot thumbnails use the browser's own lazy loading.** Each thumbnail is
    a plain `<img src=".../runs/{run_id}/files/{path}" loading="lazy">`; only
    thumbnails in view load. Each is one server call (decision 3): one
    `artifacts` lookup bounded by `run_id` and `path`, then the bytes. The
    response sends `Cache-Control: private, immutable` with the `sha256` as
    ETag, since a Run path never changes (decision 13). Formats a browser
    cannot show inline show a file icon and load on click.

26. **Read counts are proven by extending the existing journey test**
    (`ui-pages.integration.test.ts`, commit `d0ce41f43`), not a new one.
    - `WyrdTestServer` counts the `sqlx::query` tracing events per request
      with a test-only tracing layer; no production code. A warm page or data
      request runs 0 PostgreSQL statements (decisions 1, 2, 21); opening a
      Card runs about 3 (decision 5).
    - Each interaction asserts its Bifrost query count: Run page 1, each tab 1
      per series or file list, each thumbnail 1.
    - The test asserts every Experiment Bifrost query filters on `run_id` and
      its partition time (decision 15), from the SQL text the server ran.
    - The existing small and large sizes give identical counts.

27. **Spec and architecture text change in one revision.**
    `spec-revisions/revision-19.md`, written through `$wyrd-spec` from this
    file and approved by the maintainer, replaces: the revision 8 read model
    (`spec.md` 118-119, 361-372, 413-437); REQ-006 `log_card`, roles and
    associations (85, 216, 232, 257-266, 381-384, 945); the parameter
    conflict; `search_runs`/`RunQuery` (347, 966, 1013); hardware (638, 1028,
    1076); the schema appendix (404, 1122-1187) from `experiment-tables.md`;
    and proof (659-667) with decision 26. The same pass updates
    `wyrd-security-posture.md` (decisions 1, 2, 4), `bifrost-design.md`
    (Experiment tables) and `wyrd-design.md` (Experiment section; decisions
    19, 24).

28. **Browser session cache key and shared misses.** The cache lives in Rust
    (`wyrd-auth`), keyed by tenant plus the SHA-256 digest of the session
    token; the raw cookie is never a key and never logged. Concurrent misses
    for one session share one PostgreSQL load through the existing `Flights`
    (`wyrd-runtime/src/flights.rs`, from `change/wyrd-ui-refresh`), which
    keeps no results.

29. **Browser session cache entries (decision 2) follow standard practice.**
    The reload is the existing session lookup with its anchor predicates
    (`queries/auth/browser_sessions.rs:69-81`).
    - **Expiry:** the entry holds the absolute 12-hour expiry, compared on
      every request; no sliding renewal.
    - **Recent login:** the entry holds the sign-in time, never a `recent`
      flag; the 5-minute window is computed per request. An API-key-started
      session never counts as a recent human sign-in.
    - **Invalidation:** password, provider, identity and API-key changes take
      effect at the next reload (within 5 seconds) and immediately on the
      handling server. No session revision counter or migration.
    - **API-key sessions:** key validity comes from the reload; permissions
      are current `AuthorityCache` grants limited by the key's ceiling on
      every request.
    - **Page-render identity:** the reload joins the tenant name and username,
      so `/auth/browser/session` runs 0 statements warm; permissions come from
      current authority. No separate label caches.

31. **Concurrent Oracle cut misses share one load.** `read_cut_cached`
    (`vala-bifrost-redux/src/catalog/bifrost_catalog.rs`) wraps its miss in
    the existing `Flights` (decision 28), as the hot-path rule requires. A
    Bifrost read costs at most 1 PostgreSQL statement per table per commit
    to that table, per server; otherwise 0.

32. **UI Runs search and the Run page take the Experiment's `card_uid`.** The
    UI sends the id it already has from the Card page; `card:read` is checked
    on that uid through `AuthorityCache` and Bifrost filters on
    `experiment_card_uid`: 0 PostgreSQL statements. The registry lookup by
    name and version (`get_card_by_ref`, `experiments/service.rs`) runs only
    when an SDK caller passes a Card reference, once per call.

33. **Files, plots and native table references share `experiments.artifacts`.**
    Maintainer-approved: one output table, not a separate `table_outputs`
    column or reference table. Revises decision 16's file-only artifact shape.
    - Common fields: `experiment_card_uid`, `run_id`, `run_started_at`, `path`
      (the logical output name), `kind` (`file` or `table`), `recorded_at`.
    - File rows set `storage_path`; table rows set `table_uid` and
      `table_name`. The server validates that exactly the fields for the
      selected kind are populated.
    - Files and plots register file references. The first `log_table` for a
      logical output registers its table reference; later calls append data
      to that same Bifrost table without registering another logical output.
      Typed zero-row tables remain discoverable.
    - UI and Agent output listing use this one table. Actual file bytes stay
      in object storage; actual native table rows stay in their Bifrost tables.
    - Remove `experiments.runs.table_outputs`; do not introduce a replacement
      PostgreSQL `table_outputs` column. Write-side binding, retry and close
      enforcement must still be resolved through their owning workflow; this
      decision does not authorize removing those safeguards.

34. **Keep readable names and versions in `experiments.runs`.**
    Maintainer-approved: retain `experiment_name`, `experiment_version`,
    `source_repository_name` and `source_repository_version` alongside their
    exact IDs. Capture them on the recording path so Run display and search
    can return them from Bifrost without per-result PostgreSQL lookups.

35. **Remove metric and hardware row counters from PostgreSQL.**
    Maintainer-approved: remove `metric_rows` and `hardware_rows` from
    `wyrd.experiment_runs` with their completeness consumers. This amends
    decision 17's instruction to retain those counters. Keep the sequence
    numbers and retry/close fencing that prevent duplicate writes and refuse
    writes after a Run closes. This decision does not settle native table
    output row totals.

36. **Keep hardware pagination tie fields.** Maintainer-approved: retain
    `run_sequence` and `record_ordinal` in `bifrost.experiments.hardware`
    alongside decision 18's five authored sample fields. They distinguish
    samples sharing `observed_at` so bounded pages can continue without
    skipping or repeating samples. This amends decision 18's removal of
    `record_ordinal`; other removed hardware metadata stays removed. Chart
    display remains measurement name, value and time.

37. **Remove native table output expected row counts.** Maintainer-approved:
    remove `expected_rows` and the accepted per-output totals retained to
    support completeness checks. Table references in `experiments.artifacts`
    retain the logical output name and table identity, not an expected row
    count. An explicitly requested row count queries actual Bifrost data.
    Preserve output binding integrity and retry/close fencing.

38. **Metric reads anchor on Run ID and metric name.** Maintainer-approved:
    metric history and latest-value reads select `run_id` and `name`.
    Observation-time predicates apply only when explicitly requested; never
    infer them from Run start/end dates. Without an explicit observation
    window, latest-value reads consider the Run's lifetime samples under the
    existing latest-point ordering. This revises decision 15's mandatory
    Run-date bounds for metrics and the corresponding proof in decision 26.
    Physical partitioning must not hide accepted samples outside lifecycle
    dates. Hardware time semantics remain a separate open question.

39. **Hardware reads anchor on Run ID.** Maintainer-approved: select hardware
    samples by `run_id`, optionally narrowed by measurement `name`.
    Observation-time predicates apply only when explicitly requested; never
    infer them from Run start/end dates. Keep bounded pages ordered by
    `observed_at`, `run_sequence`, `record_ordinal`, using the retained tie
    fields from decision 36. This revises decisions 15/18's implicit hardware
    lifecycle bounds and the corresponding proof in decision 26.

40. **Open a Run directly by ID in Bifrost.** Maintainer-approved: query
    `experiments.runs` by `run_id` and select the highest `run_sequence` for
    its latest state. Keep the actual recorded `started_at`; never substitute
    a timestamp decoded from UUIDv7. Callers need not supply a timestamp, and
    lookup performs no preliminary PostgreSQL Run read. This revises
    decision 21's ID-derived start-time equality and `recorded_at`-only latest
    ordering, and decision 15/26's mandatory time predicate for this lookup.
    An ID-only lookup may search across date partitions; existing Run-ID
    Blooms can skip unrelated files but do not guarantee time pruning.

41. **Statement targets distinguish warm reads from necessary reloads.**
    Maintainer-approved: warm data requests use zero PostgreSQL statements;
    opening a Card uses about three. Warm means the session, authority and
    Oracle cuts are cached and valid, without invalidation or recovery.
    Session-cache expiry, invalidation and recovery permit the necessary
    reloads, counted separately. This qualifies decisions 26/31's statement
    targets; authentication, freshness and safety rereads must not be weakened
    to meet an unconditional zero-read or per-commit ceiling.

42. **File and plot logging returns a Run file reference.**
    Maintainer-approved: `log_artifact` and `log_plot` return a reference
    identified by `run_id` and logical `path`, instead of an Artifact Card
    reference. Saving a Run file creates no Artifact Card. Downloads, previews
    and Agent inspection use the Run file reference and metadata from
    `experiments.artifacts`, without an additional Card registry lookup.
    Original bytes remain in the shared object store and use existing
    storage, integrity and caller-authorization owners.

43. **File logging accepts local files and directories only.**
    Maintainer-approved: remove existing Artifact Card references as inputs
    to `log_artifact`. Refuse such inputs clearly rather than silently copying
    or linking Card contents. Files become Run-owned outputs; existing
    Artifact Cards remain accessible through their own inspection APIs.

44. **Run search follows the agreed MLflow-style conventions.**
    Maintainer-approved: search Run attributes, parameters, metrics and Wyrd
    labels, with explicit ordering and cursor pagination. Start-time bounds
    are optional; the UI may pass the range the user selects. This removes
    decisions 21/22's mandatory start window. Default order is `started_at`
    descending with `run_id` as the stable tie-breaker. Preserve the agreed
    Wyrd predicate grammar, including OR, rather than promise exact MLflow
    grammar compatibility or introduce another parser. Public terminology
    remains labels, not tags. Select latest Run revisions by accepted sequence
    before filtering mutable metadata and ordering results.

45. **Directory uploads preserve Run-relative file structure.**
    Maintainer-approved: upload local directory files beneath the chosen
    Run-relative output directory, preserving their relative paths. Each file
    is recorded in `experiments.artifacts` and listed/downloaded by its Run
    and logical path. This uses the shared file storage workflow; no archive
    or Artifact Card is created merely to represent the directory. Existing
    duplicate-path refusal and safe retry decisions remain in force.

46. **Defer general Bifrost update/delete from Experiment remediation.**
    Keep the current work focused on existing acknowledged writes, verified
    complete reads, client output tracking and sequential-resume restoration,
    and existing upload/retry machinery. Design general update/delete in a
    separate Bifrost change; no file-rewrite strategy, deletion-vector engine
    or table-wide write pause is selected here. No generic retained-key fence
    extension or new PostgreSQL output-coordination table is approved.
    Client-side checks do not silently replace decision 13's server guarantee;
    the duplicate-path policy remains to be reconciled explicitly.

47. **Use the existing Bifrost SDK as the single OLAP client.**
    Reuse `wyrd_client::Bifrost` for buffered/acknowledged writes, SQL/typed/
    streaming reads, table management and query lifecycle. Reuse bulk load
    when its source branch is integrated. Extend this facade only for concrete
    missing contracts needed by this change, with thin Rust/Python/TypeScript
    projections. Experiment lifecycle and domain methods remain in their
    existing Experiment handle. Server handlers use the owning Gate/Scribe/
    Oracle services directly, without HTTP loopbacks or SDK-owned durability.
    No second OLAP client, broad SDK rewrite or update/delete stubs.

48. **No duplicates; reuse existing paths; finish recording before close.**
    Maintainer-approved: no duplicate logical output registrations or
    retry-created duplicate records. Reuse the existing Experiment, upload,
    Gate/Scribe and Oracle paths. Complete uploads, register output references
    and drain/acknowledge pending recording before closing the Run. Failed
    recording must not report successful closure. Preserve native table append
    behavior: additional calls append new data to the same output rather than
    register it twice. This settles the duplicate-policy question retained in
    decision 46; it does not approve a generic fence extension, new output
    coordination table or the speculative upload-record extension.
