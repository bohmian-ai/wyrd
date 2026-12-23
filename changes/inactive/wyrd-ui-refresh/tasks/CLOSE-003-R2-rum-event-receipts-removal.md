---
id: CLOSE-003-R2
kind: remediation
status: complete
spec: SPEC-wyrd-ui-refresh
spec_revision: 9
obligations: [REQ-028, REQ-030]
parent_task: CLOSE-003
remediates: [RUM-PG-RECEIPTS]
start_after: [CLOSE-003]
---

# Remediate CLOSE-003 RUM ingest by removing `wyrd.rum_event_receipts` per-event Postgres writes

> Governed by approved [`spec.md`](../spec.md) **revision 9** (approved 2026-12-02). This task also synchronizes [`architecture/wyrd-design.md`](../../../../architecture/wyrd-design.md#L3037-L3040) alongside the code changes.

## Outcome and scope

Remove `wyrd.rum_event_receipts` and all per-event PostgreSQL writes from the browser RUM ingest hot path (`POST /v1/rum/events` / `RumService::ingest`), relying instead on Scribe's existing deterministic batch-id fence (`Uuid::new_v5(&application.application_id, batch.batch_id.as_bytes())`)—matching every other Scribe ingest path in Wyrd (OTLP traces, logs, metrics, Gate, and Gateway calls, none of which write per-event receipt rows to Postgres).

### Exclusions
- Keep `wyrd.rum_applications` (app config metadata) and `wyrd.rum_source_artifacts` (sourcemap index metadata) unchanged.
- Keep `bifrost.rum.events` schema, RUM exploration reads, sessions/errors/performance queries, and browser SDK / relay wire contracts (`RumBatchReceipt`) unchanged.
- Do not add a new in-memory or Redis dedup cache, or a new Postgres table.

## Existing owners, diagnosed defect, and implementation flow

- **Diagnosed defect:** [`RumService::ingest`](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd/wyrd-server/src/components/rum/service.rs#L513-L550) calls [`rum::claim_rum_events`](file:///home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/crates/wyrd/wyrd-sql/src/queries/rum.rs#L235-L270), executing a `DELETE` + `INSERT` + `SELECT` against `wyrd.rum_event_receipts` on every RUM ingest batch—writing one Postgres row per browser event—even though line 543 already stages the batch through Scribe under the deterministic batch-id fence `Uuid::new_v5(&application.application_id, batch.batch_id.as_bytes())`.
- **Agreed change:**
  1. Nothing has shipped yet—do **not** add a new `DROP TABLE` migration. Remove `wyrd.rum_event_receipts` directly from `crates/wyrd/wyrd-sql/migrations/20261125008000_rum.sql` and remove `claim_rum_events` from `crates/wyrd/wyrd-sql/src/queries/rum.rs`.
  2. In `RumService::ingest` (`crates/wyrd/wyrd-server/src/components/rum/service.rs`), rely on `RumBatch::validate()` to reject duplicate `event_id`s within a single batch and stage directly to Scribe under the existing deterministic batch-id fence `Uuid::new_v5(&application.application_id, batch.batch_id.as_bytes())`, partitioning `bifrost.rum.events` on managed `wyrd_ingested_at` so retries are byte-identical.
  3. Update `architecture/wyrd-design.md:3039-3044` and `spec.md` (rev 9) to state that RUM batch retries are deduplicated by Scribe's existing batch-id fence (and duplicate `event_id`s within a single batch are rejected by request validation), with no per-event Postgres receipt table.

## Ordered acceptance scenarios and evidence record

> Implementers record actual test locations, exact focused commands, execution results, and any material limitations inline under each scenario.

1. **S1 — RUM ingest executes zero Postgres writes (`REQ-028`, `RUM-PG-RECEIPTS`)**
   - **Starting state:** Registered RUM application (`wyrd.rum_applications`) and registered Service version Card.
   - **Input / trigger:** Submit a valid `RumBatch` via `POST /v1/rum/events` under `StatementCapture`.
   - **Expected transition:** Events are accepted into `bifrost.rum.events` and return `RumBatchReceipt { batch_id, accepted, duplicates: 0 }`; `StatementCapture` records **zero** `INSERT`, `UPDATE`, or `DELETE` statements against PostgreSQL (read-only app/Card lookup only).
   - **Required absence of side effects:** `wyrd.rum_event_receipts` does not exist; authorization, environment, release Card, and `BifrostIngress` budget checks remain enforced.
   - **Evidence:** PASS. Verified in `crates/wyrd/wyrd-server/tests/integration/pg_rum_admission.rs` (`rum_ingest_writes_no_postgres_rows_and_deduplicates_within_batch`) via `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-server --test integration -E "test(=pg_rum_admission::rum_ingest_writes_no_postgres_rows_and_deduplicates_within_batch)"'` (exit 0). Confirms `StatementCapture` records zero Postgres `INSERT`/`UPDATE`/`DELETE` statements on `POST /v1/rum/events` and `wyrd.rum_event_receipts` is absent from `20261125008000_rum.sql`.

2. **S2 — Retried RUM batch is deduplicated by Scribe's batch-id fence, and intra-batch duplicate `event_id`s are rejected (`REQ-028`)**
   - **Starting state:** Registered RUM application and Service version Card.
   - **Input / trigger:**
     1. Submit a batch containing a duplicate `event_id` within the same batch.
     2. Submit a valid batch of 2 distinct `event_id`s, then resubmit the identical `(application_id, batch_id)` payload (simulating a browser/relay retry).
   - **Expected transition:**
     1. The intra-batch duplicate payload is rejected at validation (`400`).
     2. The valid submission and its retry with the same `batch_id` succeed idempotently and Scribe's batch-id fence stores no duplicate rows in `bifrost.rum.events` (total rows remain 2).
   - **Tier & consumer:** `wyrd-server` RUM journey (`test:rum:journey`) + Python/TS RUM journeys.
   - **Evidence:** PASS (Rust). Verified in `crates/wyrd/wyrd-server/tests/integration/pg_rum_admission.rs` (`rum_ingest_writes_no_postgres_rows_and_deduplicates_within_batch`) and `sdks/wyrd-sdk-rust/tests/integration/rum.rs` via `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-server --test integration -E "test(=pg_rum_admission::rum_ingest_writes_no_postgres_rows_and_deduplicates_within_batch)" && mise run test:rum:journey:inner'` (exit 0). Note: `wyrd_spec::RumBatch::validate()` already rejects intra-batch duplicate `event_id`s at validation before ingest, and retried identical `(application_id, batch_id)` batches are deduplicated by Scribe's deterministic batch-id fence (`Uuid::new_v5(&application.application_id, batch.batch_id.as_bytes())`) because `bifrost.rum.events` now partitions on managed `wyrd_ingested_at` so retries are byte-identical. Updated Python (`sdks/wyrd-sdk-python/tests/integration/test_rum.py`) and TypeScript (`sdks/wyrd-sdk-ts/wyrd/tests/integration/rum.test.ts`) RUM journey tests to match; Python and TS journey runners were not executed in this session.

3. **S3 — Existing RUM exploration & sourcemap journeys remain green (`REQ-028`, `REQ-030`)**
   - **Starting state:** Ingested RUM events and uploaded sourcemap (`wyrd.rum_source_artifacts`).
   - **Input / trigger:** Query sessions, errors (with stack unminification), and performance endpoints.
   - **Expected transition:** All existing RUM read journeys and UI flows pass unchanged; tenant isolation holds.
   - **Tier & consumer:** `mise run test:rum:journey`, `mise run ts:test:rum:journey`, `mise run py:test:rum:journey`.
   - **Evidence:** PASS (Rust + workspace lints). Verified via `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise run test:rum:journey:inner'` (exit 0) and `mise run fmt && mise run lints` (exit 0). Limitation: `mise run ts:test:rum:journey` and `mise run py:test:rum:journey` were not executed in this session.

## Focused verification

- `mise run fmt && mise run lints`
- `mise run test:sql`
- `mise run test:rum:journey`
- `mise run ts:test:rum:journey`
- `mise run py:test:rum:journey`
- Focused `mise exec -- cargo nextest run --locked -p wyrd-server ...` commands recorded by the implementer under each scenario above.

Completion: task-review PASS; all CLOSE-003 findings closed. See [final review verdict](../review/CLOSE-003-r5-738fed0e86-docs/verdict.md).
