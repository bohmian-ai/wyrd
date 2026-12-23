Maintainer decision (2026-12-01): APPROVED as proposed — universal non-null `wyrd_row_id` (FixedSizeBinary(16), UUIDv7) in `MANAGED_COLUMNS`, stamped per row at Scribe admission; built-in rebuild with no migration/backfill; metric points and log records page by it; log detail keys on (time_unix_nano, wyrd_row_id); no Bloom now. This supersedes the "no per-row address" sentence in architecture/bifrost-design.md and the draft Recorded points cursor in closeout-001-sql/observe/sql/metrics/recorded-points{,-next}.sql. Implemented on change/wyrd-ui-refresh to close the CLOSE-002 S4 tie requirement.

### Recommendation

Add one non-null, server-stamped **`wyrd_row_id`** (`FixedSizeBinary(16)`, UUIDv7) column to **`MANAGED_COLUMNS`** in [managed_columns.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/tables/managed_columns.rs#L80-L88), stamped per row at Scribe admission in [execution_lanes.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/scribe/execution_lanes.rs#L1698-L1760). This solves keyset pagination for both `bifrost.metrics.points` and `bifrost.logs.records` (plus log detail lookup) with one shared owner, preserves OTLP and native retry deduplication, and removes the lossy UI tie-trimming workaround.

---

### 1. Existing Owner to Reuse: `MANAGED_COLUMNS` (not `DERIVED_COLUMNS`)

Extend **`MANAGED_COLUMNS`** ([managed_columns.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/tables/managed_columns.rs#L80-L88)) with a new `ManagedScope::Row` variant ([managed_columns.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/tables/managed_columns.rs#L19-L26)).

**Why `DERIVED_COLUMNS` does not fit:**
- `DERIVED_COLUMNS` ([tables/mod.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/tables/mod.rs#L606-L612), [points.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/tables/metrics/points.rs#L190)) runs inside `CANONICAL_VALIDATOR` (`fn(&RecordBatch) -> Result<RecordBatch, BifrostError>`) for deterministic content hashes like `series_id` ([series.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/tables/metrics/series.rs#L107)). A content hash cannot distinguish byte-identical duplicates in one batch.
- `logical_data_identity` ([preprocess.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/scribe/preprocess.rs#L525-L559)) hashes every column except `is_volatile_column(name)` ([preprocess.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/scribe/preprocess.rs#L496-L499)), which skips only `is_managed_column(name) && !is_correlation_column(name)`. Minting random/UUIDv7 IDs in OTLP projection or `CANONICAL_VALIDATOR` would mutate `logical_data_identity`, breaking both `otlp_batch_id` ([gate/mod.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/gate/mod.rs#L1162-L1173)) and native retry recognition.

**What `MANAGED_COLUMNS` gives for free:**
- Physical schema appending on every table via `ensure_managed_columns` / `canonical_physical_fields` ([managed_columns.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/tables/managed_columns.rs#L135-L150)).
- Automatic refusal of caller-declared/supplied values via `RESERVED_PREFIX = "wyrd_"` in [managed_columns.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/tables/managed_columns.rs#L102-L113), [batch_builder.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/shared/wyrd-queue/src/batch_builder.rs#L39-L54), [catalog/wire.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/catalog/wire.rs#L25), [alteration.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/catalog/alteration.rs#L91), and [execution_lanes.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/scribe/execution_lanes.rs#L747).
- Automatic exclusion from `logical_data_identity` ([preprocess.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/scribe/preprocess.rs#L496-L499)) and usage metering ([usage.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/usage.rs#L218-L223)).
- Clean separation in `describe_table` (`envelope_fields`, never `user_fields`, [catalog/wire.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/catalog/wire.rs#L100-L120)). `series_rows` ([series_index.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/scribe/series_index.rs#L170-L185)) is unaffected because `carried` lists explicit columns and `bifrost.metrics.series` stamps its own `wyrd_row_id` on admission.

---

### 2. Column Specification, Assignment & Retry Semantics

- **Name & Type:** `wyrd_row_id`, `FixedSizeBinary(16)`, `nullable = false`. Matches `trace_id`/`series_id` width, uses 16 bytes instead of 36-byte UTF-8 UUIDs, and sorts identically in raw bytes and lowercase `encode(wyrd_row_id, 'hex')`.
- **Assignment:** Stamped once per row in Scribe's `managed_arrays` ([execution_lanes.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/scribe/execution_lanes.rs#L1698-L1760)) using monotonic UUIDv7 generation (e.g., `uuid::Uuid::now_v7()` with a per-batch monotonic context so even 100k rows in one millisecond are strictly unique).
- **Caller-supplied values:** Refused (`ScribeError::InvalidFrame` / `BifrostCatalogError::ReservedColumn`), never replaced.
- **Retry/idempotency & determinism:** Cross-attempt determinism is unnecessary. Because `ManagedScope::Row` is non-`Correlation`, `is_volatile_column("wyrd_row_id")` is `true`:
  - **OTLP retries:** Gate derives UUIDv8 `otlp_batch_id` before Scribe ([gate/mod.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/gate/mod.rs#L1162-L1173)); Scribe deduplicates by `batch_id` ([preprocess.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/scribe/preprocess.rs#L508-L510)) and retains the original rows/IDs.
  - **Native retries:** Scribe stamps fresh `wyrd_row_id`s during preprocess, but `logical_data_identity` skips volatile columns ([preprocess.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/scribe/preprocess.rs#L537)), reproduces the fenced `slice_set_digest`, and drops the retry without writing duplicate rows.
  - **Post-window retries** (after 1h / 10k-batch receipt expiry, [bifrost-design.md](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/architecture/bifrost-design.md#L275-L282)): accepted as new ledger rows with fresh unique IDs, preventing collisions with earlier rows.

---

### 3. Scope

Every Bifrost table receives `wyrd_row_id` via `MANAGED_COLUMNS`, directly fixing the two UI-paged canonical tables that lack a unique key:
1. **`bifrost.metrics.points`** ([points.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/tables/metrics/points.rs#L112-L169)): currently tied on `(time_unix_nano, series_id)` ([schemas.ts](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/schemas.ts#L408)).
2. **`bifrost.logs.records`** ([records.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/tables/logs/records.rs#L38-L82)): currently tied on `(time_unix_nano, observed_time_unix_nano, wyrd_request_id)` for **both** paging ([schemas.ts](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/schemas.ts#L407)) and single-record inspection (`detailQuery`, [observe.ts](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts#L2082-L2089)). Batch-emitted logs share `wyrd_request_id`, causing both page-boundary loss and multi-row detail results.

Other UI-paged tables already have unique keys: `bifrost.traces.spans` (`trace_id, span_id`, [schemas.ts](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/schemas.ts#L405-L406)), `executions` (`execution_id`, [schemas.ts](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/schemas.ts#L409)), `pull_request_reviews` (`generation, verifier_card_uid, execution_id`, [observe.ts](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts#L1856)), `rum.events` (`event_id`, [events.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/tables/rum/events.rs#L41)), and `gateway.calls` (`call_id`).

---

### 4. Existing Data & Iceberg Schema Evolution

Per [bifrost-design.md](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/architecture/bifrost-design.md#L145-L151) and [L204-L208](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/architecture/bifrost-design.md#L204-L208), built-in schemas are **creation-only**: `BifrostCatalog::ensure_builtin` ([bifrost_catalog.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/catalog/bifrost_catalog.rs#L1355-L1385)) aborts boot on stored built-in schema drift, and warehouses predating a built-in schema change are rebuilt with **no migration, backfill, or alias**. Commit `f2fa555bee` (adding `series_id` to `bifrost.metrics.points`) followed this exact contract. Because no legacy built-in rows exist without `wyrd_row_id`, make `wyrd_row_id` **non-null**, avoiding `NULL` branches in keyset predicates.

---

### 5. Physical Layout, Pruning & Query Cost

- **Sort order:** Keep `attributed_layout` unchanged (`deployment_environment, service_name, service_version, <time_column> DESC`, [tables/mod.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/tables/mod.rs#L267-L272)). No need to sort by `wyrd_row_id`; nanosecond tie groups are small relative to row groups.
- **Blooms:** Omit `wyrd_row_id` from default Blooms on `points` (inequality cursor scans do not use Blooms). For `logs.records`, `time_unix_nano = $1` already prunes to one hour partition + row-group min/max; adding `wyrd_row_id` to `RecordsTable` Blooms ([records.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/tables/logs/records.rs#L114)) is optional and supported (`FixedSizeBinary` is Bloom-eligible, [layout.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/catalog/layout.rs#L1440)).
- **Cost:** ~16 bytes/row raw in Parquet; negligible query CPU (`encode(wyrd_row_id, 'hex')` is only decisive on timestamp ties); zero additional HTTP requests, SQL statements, or waves.

---

### 6. Contract, Doc, Codegen Surfaces & Ownership

- **Architecture:** Update [bifrost-design.md](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/architecture/bifrost-design.md#L63-L68) (7 → 8 managed columns) and [L254-L256](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/architecture/bifrost-design.md#L254-L256) (revise *"Bifrost stamps no per-row position... nothing downstream consumes a server-assigned row address"*).
- **Spec & Server:** Add `WYRD_ROW_ID` in [wyrd-spec/src/vala/managed_columns.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd-spec/src/vala/managed_columns.rs) (re-export in `vala/mod.rs`, update doc in `vala/api.rs:192`), declare in `MANAGED_COLUMNS`, stamp in `managed_arrays`.
- **Codegen & Envelope Tests:** Run `mise run codegen:check` (refreshes doc comment in `sdks/wyrd-sdk-ts/wyrd/src/card-types.ts:1136`). No SDK runtime changes needed; update tests asserting the 7-column envelope (`managed_columns.rs:163`, `scribe_persistence_path.rs:253`, `ui-pages.test.ts:2233,2426`, `ui-pages.integration.test.ts:6307`, and Rust/Python/TS `describe_table` tests).
- **Owning packet:** This is a persisted-contract change; own the server/spec/architecture change in a **focused `CLOSE-001` foundation amendment (or dedicated pre-`CLOSE-002` task)**, not inside `CLOSE-002` (UI reconciliation). `CLOSE-002` then adopts `wyrd_row_id` in `wyrd-ui` and updates `changes/active/wyrd-ui-refresh/design/closeout-001-sql/observe/`.

---

### 7. Cursor SQL & Minimal UI Change

**Metrics first page** (replaces [recorded-points.sql](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/design/closeout-001-sql/observe/sql/metrics/recorded-points.sql#L6-L13)):
```sql
SELECT time_unix_nano, metric_name, metric_type, unit,
       CAST(int_value AS VARCHAR) AS int_value, double_value,
       encode(wyrd_row_id, 'hex') AS wyrd_row_id
FROM bifrost.metrics.points
WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz
ORDER BY time_unix_nano DESC, encode(wyrd_row_id, 'hex') ASC
LIMIT 51;
```
**Metrics next page** (`$3`/`$4` = last displayed `time_unix_nano` / hex `wyrd_row_id`, replaces [recorded-points-next.sql](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/design/closeout-001-sql/observe/sql/metrics/recorded-points-next.sql#L4-L14)):
```sql
SELECT time_unix_nano, metric_name, metric_type, unit,
       CAST(int_value AS VARCHAR) AS int_value, double_value,
       encode(wyrd_row_id, 'hex') AS wyrd_row_id
FROM bifrost.metrics.points
WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz
  AND (time_unix_nano < $3::timestamptz
       OR (time_unix_nano = $3::timestamptz
           AND encode(wyrd_row_id, 'hex') > $4))
ORDER BY time_unix_nano DESC, encode(wyrd_row_id, 'hex') ASC
LIMIT 51;
```

**Minimal UI edits:**
- [schemas.ts](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/schemas.ts#L404-L410): set `TIES.metrics = ['wyrd_row_id']` and `TIES.logs = ['wyrd_row_id']`.
- [observe.ts](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts#L397): add `'wyrd_row_id'` to `HEX`.
- [observe.ts](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts#L2035-L2041): delete the `same(...)` tie-trimming block in `loadRecordTable`.
- [observe.ts](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts#L2082-L2089) & [observe-host.ts](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd/wyrd-server/wyrd-ui/src/lib/observe-host.ts#L39-L43): key `detailQuery` / `HostLogKey` on `(time_unix_nano, wyrd_row_id)` (`WHERE time_unix_nano = $1::timestamptz AND wyrd_row_id = decode($2, 'hex')`).
- [ui-pages.test.ts](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts#L289-L296): replace the `tied`/`filled` workaround cases with unique-cursor paging assertions.

---

### 8. Verification (Cheapest Tiers)

1. **Unit (`vala-bifrost-redux --lib`):**
   - `managed_columns.rs`: assert 8-column envelope, non-null `FixedSizeBinary(16)`, reserved, non-correlation.
   - `execution_lanes.rs`: assert `stamp_correlation_columns` mints unique UUIDv7s across byte-identical rows and refuses caller-supplied `wyrd_row_id`.
   - `preprocess.rs`: extend `logical_identity_ignores_server_receipt_columns_only` ([preprocess.rs](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/vala/vala-bifrost-redux/src/scribe/preprocess.rs#L1400)) to prove differing `wyrd_row_id`s preserve identical `logical_data_identity`.
2. **Native Server/UI Integration (`ui-library.integration.test.ts` via real OTLP → `WyrdTestServer` + Postgres → `loadRecordTable`):**
   - Ingest >1 page of **byte-identical** metric points (same `time_unix_nano`, `series_id`, value) and >1 page of **tied** log records in one OTLP batch; page forward to end and backward to start, asserting exact row count, zero loss, zero duplicates, and 1-row `loadRecordDetail` per tied log.

---

### 9. Risks, Contradictions & Open Decisions

- **Direct doc contradiction:** [bifrost-design.md](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/architecture/bifrost-design.md#L254-L256) currently forbids storing a server-assigned per-row address. Update the architecture doc first.
- **Open decisions (with recommendations):**
  1. **Universal `MANAGED_COLUMNS` vs. signal-only column:** *Recommend `MANAGED_COLUMNS`* — one owner, automatic retry/usage/reserved-name integration, ~16 B/row overhead across tables.
  2. **Storage type (`FixedSizeBinary(16)` vs. `Utf8`):** *Recommend `FixedSizeBinary(16)`* — compact and consistent with `trace_id`/`series_id`.
  3. **Log `detailQuery` key migration:** *Recommend migrating `HostLogKey` to `(time_unix_nano, wyrd_row_id)`* in `CLOSE-002` so log inspection also resolves ties uniquely.
  4. **Bloom on `logs.records.wyrd_row_id`:** *Recommend deferring* unless single-log lookup EXPLAIN shows unacceptable scan within a 1-hour partition.
