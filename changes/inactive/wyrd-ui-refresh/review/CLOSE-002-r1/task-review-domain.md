# CLOSE-002 r1 — Specialist Review: Persistent Data, Bifrost/Oracle, Tenancy & Cross-Tier Contracts (`domain-rev`)

- **Review subject:** `40fbc7387d50c9bb1c5e9a9369b3079623f65acc...5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691`
- **Spec:** `SPEC-wyrd-ui-refresh` rev 7 (`REQ-007–011`, `REQ-030`, `REQ-032–034`)
- **Design & decision owners:** `changes/active/wyrd-ui-refresh/review/close-002-row-identity/proposal.md` (approved 2026-12-01), `changes/active/wyrd-ui-refresh/design/closeout-001-sql/observe/dashboards.md`, `architecture/bifrost-design.md`, `architecture/wyrd-design.md`, `AGENTS.md`

---

## Coverage Summary

### 1. Universal server-stamped `wyrd_row_id` (UUIDv7) managed column
- **Spec & purity (`crates/wyrd-spec/src/vala/{managed_columns.rs,api.rs,mod.rs}`):** Verified `WYRD_ROW_ID = "wyrd_row_id"` added as a pure constant with rustdoc, re-exported in `wyrd_spec::vala`, and documented on `BifrostTableDescription.envelope_fields`. `wyrd-spec` remains IO-free, async-free, and PyO3-free.
- **Managed envelope & stamping (`crates/vala/vala-bifrost-redux/Cargo.toml`, `src/tables/managed_columns.rs`, `src/scribe/execution_lanes.rs`):**
  - `Cargo.toml` enables `v7` on workspace `uuid` without adding new dependencies or splitting Cargo features.
  - `MANAGED_COLUMNS` appends `ManagedColumn::row_id(WYRD_ROW_ID)` (`FixedSizeBinary(16)`, `nullable = false`, `ManagedScope::Row`) as the 8th managed column in physical order.
  - `stamp_row_ids` uses a per-batch `uuid::ContextV7` with `Uuid::new_v7(Timestamp::now(&context))`, guaranteeing strictly monotonic, unique 16-byte UUIDv7 values across byte-identical rows in one batch, with proper `# Errors` rustdoc and no `unwrap()`.
  - Caller-supplied `wyrd_row_id` is unconditionally refused with `ScribeError::InvalidFrame` via `is_reserved_column` (`RESERVED_PREFIX = "wyrd_"`), including on `StampedAttribution::Rows` frames (`execution_lanes.rs:744-752`), and covered by `stamping_mints_unique_monotonic_row_ids_and_refuses_caller_supplied`.
- **Retry/dedup, meter-v1 exclusion, and schema evolution:**
  - `is_volatile_column(WYRD_ROW_ID)` is `true` (`ManagedScope::Row` is non-`Correlation`), so `logical_data_identity` skips `wyrd_row_id` (verified in `preprocess.rs:488-501` and unit test `logical_identity_ignores_server_receipt_columns_only`). OTLP and native retries preserve batch deduplication.
  - `usage.rs::meter_rows` (`usage.rs:218-223`) skips every column in `MANAGED_COLUMNS`, so `wyrd_row_id` contributes zero billable ingress under meter-v1.
  - Per `bifrost-design.md` and the 2026-12-01 approved `proposal.md`, built-in schemas are creation-only with rebuild and no migration/backfill; non-null `FixedSizeBinary(16)` matches the approved contract.
- **Defect found (`DOM-1`):** `crates/vala/vala-bifrost-redux/src/tables/mod.rs:2038-2091` (`verification_managed_envelope` / `verification_tables_match_their_approved_schemas`) still hardcodes the old 7-column managed envelope and was not updated or executed (`CLOSE-002` ran only 5 cherry-picked `vala-bifrost-redux` unit tests rather than the owning `--lib` lane), leaving the crate's unit test suite deterministically red.

### 2. Oracle SQL-owned time & Service population scoping + `ExecutedQuery.range` removal
- **Oracle (`crates/vala/vala-bifrost-redux/src/oracle/{mod.rs,exec.rs}`):**
  - Blanket display-range injection (`restrict_scan_range`, `AuthorizedQueryContext.range`, `AuthorizedQueryContext::bounded_to`, `OracleTableProvider::time_column`) is cleanly removed.
  - `Oracle::plan_logical` (`oracle/mod.rs:3376-3407`) preserves `restrict_verification_rows`, `restrict_service_population` (`workload_card_uid = service_uid OR subject_card_uid IN component_uids` via `transform_up_with_subqueries`, covering CTEs/joins/subqueries and refusing tables without population columns), row limits, parameter binding, and `authorize_payload_columns` in the exact required order.
  - Deadlines, admission, tenant isolation, and cancellation in `BoundedQuery` (`src/query/collect.rs`) and `stream_scoped_query` (`src/query/service.rs`) remain intact.
- **Analytics service & wire contract (`crates/wyrd-spec/src/analytics.rs`, `crates/wyrd/wyrd-server/src/components/analytics/service.rs`, `tests/integration/pg_analytics.rs`):**
  - `ExecutedQuery.range` is removed cleanly across Rust, TS (`card-types.ts`), and Python (`analytics/__init__.pyi`), with zero stale references remaining repo-wide.
  - `Analytics::prepare` still resolves the range once and passes it only via typed `range_start`/`range_end`/`bucket` bindings.
  - `pg_analytics.rs::a_dashboard_range_reaches_a_chart_only_through_its_range_bindings` proves with real spans across partitions that bound plain/CTE charts prune 1 file and count `(1, 2)`, while an unbound chart is not narrowed by the executor and counts `(2, 2)` with 0 files pruned.

### 3. Cross-tier projections, codegen, and architecture authority
- **Codegen & SDK projections:**
  - `mise run codegen:check` was executed and passed after every commit touching `wyrd-spec`, `schemas.ts`, `catalog.json`, `components.json`, or `card-types.ts` (most recently after `2d2c1a5ff`, recorded at task doc line 535). The "codegen:check not applicable" notes at lines 1283/1290 apply only to the final Scenario 10 / decisions A–D commits (`53b1ea3924..5b08e84fa`), which `git diff` confirms touched zero codegen-monitored files.
  - `sdks/wyrd-sdk-python/python/wyrd/analytics/__init__.pyi` cleanly removes `range: NotRequired[ResolvedRange]` from `ExecutedQuery` (`ResolvedRange` remains used on lines 368 and 389). Rust (`sdk_client_instantiation.rs`), Python (`test_register_a_table_from_a_model.py`), TypeScript (`register-a-table-from-a-model.test.ts`), and MCP (`discovery.rs`) `describe_table` envelope tests were updated to the 8-column envelope and recorded passing.
- **Architecture authority (`architecture/{bifrost-design.md,wyrd-design.md}`):**
  - `wyrd-design.md` accurately updates both the `wyrd_row_id` managed column contract (§1635) and Saved analytics SQL-owned time (§3092).
  - `bifrost-design.md` updates § Table and row identity (lines 63–81) and § Batch identity (lines 258–264), **but** leaves a contradictory "seven managed columns" statement at line 2362 (`DOM-2`).

### 4. Server-side `StatementCapture` tests
- **`crates/wyrd/wyrd-testing/tests/bifrost/server/query.rs` (`an_http_read_runs_the_same_postgres_statements_at_one_and_fifty_rows`):** Uses real `WyrdTestServer::start_bound()` + Postgres + `StatementCapture` over `ui.read`, sends real `POST /v1/query` requests returning 1, 1, and 50 rows while scanning `bifrost.traces.spans`, verifies HTTP 200 and `terminal.row_count == rows`, and proves later reads at 1 and 50 rows execute no new Postgres statements beyond the first read's authority/cut load.
- **`crates/wyrd/wyrd-testing/tests/bifrost/server/verification_runtime.rs` (`an_execution_read_runs_the_same_postgres_statements_at_one_and_fifty_members`):** Seeds a real 1-turn and 50-turn session through the production runtime, calls `GET /v1/verification/executions/{id}` under `StatementCapture`, verifies exact returned member lists (1 and 50 IDs under both slots), and proves identical statement counts (4 vs 4) at 1 and 50 members.
- Both tests have complete rustdocs (`# Errors`, `# Panics`), zero `unwrap()`, real dependency boundaries, and honest recorded limitations (`StatementCapture` uses `WyrdTestServer` rather than the cluster's global subscriber; TypeScript counts Bifrost wire statements while server-side tests pin per-read Postgres cost).

---

## Proposed Blocking Findings

### `DOM-1` — Broken `vala-bifrost-redux` unit test still asserts the 7-column managed envelope (`REGRESSION`)

- **Classification:** `REGRESSION`
- **Requirement / authority:** `REQ-030`, `changes/active/wyrd-ui-refresh/review/close-002-row-identity/proposal.md` §6, `AGENTS.md` (Testing: *"Run the narrowest lanes for what you changed"* and *"A red gate is yours to fix whoever turned it red"*)
- **Location:** `crates/vala/vala-bifrost-redux/src/tables/mod.rs:2029-2091` (`tables::tests::verification_managed_envelope` and `tables::tests::verification_tables_match_their_approved_schemas`)
- **Starting conditions and trigger:** Run the owning crate's unit test lane (`mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib`, or `mise run test:vala` / `mise run test:bifrost` / `mise run gate`).
- **Expected behavior:** Every built-in verification table's physical schema matches its authored columns plus the 8-column managed envelope (ending with non-null `wyrd_row_id: FixedSizeBinary(16)`), and `vala-bifrost-redux --lib` passes cleanly.
- **Actual behavior:** `BuiltinTable::schema()` (`tables/mod.rs:638-647`) appends all 8 columns from `MANAGED_COLUMNS` (`managed_columns.rs:93-101`, including `wyrd_row_id`), whereas `verification_managed_envelope()` (`tables/mod.rs:2038-2048`) still returns only the 7 pre-`wyrd_row_id` fields (ending at `WYRD_INGESTED_AT`) and its doc comment (`tables/mod.rs:2032-2037`) still claims *"seven-field envelope"* and *"Bifrost stamps no per-row position"*. Therefore, `assert_eq!((definition.schema)().fields()..., physical)` at `tables/mod.rs:2083-2091` fails deterministically for `bifrost.verification.results` (and all 5 verification tables).
- **Concrete evidence:**
  - `crates/vala/vala-bifrost-redux/src/tables/managed_columns.rs:93-101` declares 8 entries in `MANAGED_COLUMNS` ending with `ManagedColumn::row_id(WYRD_ROW_ID)`.
  - `crates/vala/vala-bifrost-redux/src/tables/mod.rs:643-645` builds every non-canonical built-in table's schema via `managed_columns::ensure_managed_columns(Self::arrow_fields())`.
  - `crates/vala/vala-bifrost-redux/src/tables/mod.rs:2038-2048` constructs a 7-element `Vec<Field>` omitting `WYRD_ROW_ID`, and lines 2081–2091 assert exact vector equality against `(definition.schema)().fields()`.
  - `changes/active/wyrd-ui-refresh/tasks/CLOSE-002-observe-verify-reconciliation.md:532` ran only 5 individual `-E 'test(=...)'` unit tests in `vala-bifrost-redux --lib`, skipping `tables::tests::verification_tables_match_their_approved_schemas`.
- **Consequence:** The `vala-bifrost-redux` unit test suite (`test:vala`, `test:bifrost`, `gate`) is broken on candidate commit `5b08e84fa`.
- **Smallest testable correction:** Append `Field::new(wyrd_spec::vala::WYRD_ROW_ID, DataType::FixedSizeBinary(16), false)` to `verification_managed_envelope()` in `crates/vala/vala-bifrost-redux/src/tables/mod.rs:2038-2048`, update its doc comment (`lines 2032-2037`) to describe the 8-field envelope including `wyrd_row_id`, and verify with `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib`.

---

### `DOM-2` — Internal contradiction in `architecture/bifrost-design.md` on managed envelope column count (`DRIFT`)

- **Classification:** `DRIFT`
- **Requirement / authority:** `REQ-030` (*"Update the owning architecture..."*), `changes/active/wyrd-ui-refresh/review/close-002-row-identity/proposal.md` §6, `AGENTS.md` (*"When documents disagree, the narrowest owner wins. Fix the contradiction in the owner"*)
- **Location:** `architecture/bifrost-design.md:2361-2363`
- **Starting conditions and trigger:** Reading `architecture/bifrost-design.md` as the governing authority for Bifrost `describe_table` (`envelope_fields`).
- **Expected behavior:** `architecture/bifrost-design.md` consistently states that every Bifrost table has eight managed columns (`envelope_fields` returns all eight managed columns in stored order).
- **Actual behavior:** `architecture/bifrost-design.md:63` was updated to *"Every Bifrost table has eight server-owned managed columns: ... wyrd_row_id"*, but line 2361–2362 still states: *"`envelope_fields` all seven managed columns in stored order, so a reader groups the envelope from the answer rather than a client-side list"*.
- **Concrete evidence:** Direct contrast between `architecture/bifrost-design.md:63` (`eight server-owned managed columns`) and `architecture/bifrost-design.md:2361-2362` (`all seven managed columns`), alongside `crates/wyrd-spec/src/vala/api.rs:190-192` and `crates/vala/vala-bifrost-redux/src/tables/managed_columns.rs:93-101` (8 columns).
- **Consequence:** The governing Bifrost architecture document contradicts itself on the wire contract of `/v1/bifrost/tables` describe responses.
- **Smallest testable correction:** Change `seven` to `eight` in `architecture/bifrost-design.md:2362` and run `mise run docs:check`.
