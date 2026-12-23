# Experiment table design

> Retained by the maintainer for table schemas only. Earlier linked decisions
> do not authorize additional policy, coordination or read-path changes. The
> [replacement proposal](tasks-006-008-proposal.md) governs the current design.

Status: schemas for maintainer-approved decisions in
[sql-remediation-decisions.md](sql-remediation-decisions.md) (10-18, 20, 21).
The decisions file wins on any difference. Items under "Open questions" are
not decided. Current definitions:
`crates/wyrd/wyrd-sql/migrations/20261117000000_experiment_runs.sql` and
`crates/vala/vala-bifrost-redux/src/tables/experiments.rs`.

Model: MLflow. One row per Run updated in place; one table per kind of thing a
Run records; tables join on shared keys.

## Today: 7 tables

| Table | Store | Holds | Source |
|---|---|---|---|
| `wyrd.experiment_runs` | PostgreSQL | One row per Run, updated in place: status, times, parent, sequences, accepted counts, `state` JSONB (name, description, labels, source, hardware state, parameter digests, bound table outputs) | `crates/wyrd/wyrd-sql/migrations/20261117000000_experiment_runs.sql` |
| `bifrost.experiments.runs` | Bifrost | One row per Run **revision**: the whole Run state again, plus `expected_*` counts for completeness | `tables/experiments.rs:44-160` |
| `bifrost.experiments.parameters` | Bifrost | One row per parameter | `tables/experiments.rs:163-205` |
| `bifrost.experiments.metrics` | Bifrost | One row per metric point | `tables/experiments.rs:207-250` |
| `bifrost.experiments.hardware` | Bifrost | One row per hardware sample | `tables/experiments.rs:252-302` |
| `bifrost.experiments.associations` | Bifrost | One row per Card link: used (`input`), produced (`output`), with optional artifact `logical_path` | `tables/experiments.rs:305-360` |
| `bifrost.storage.objects` | Bifrost | One row per stored-object event (completion, retry, deletion), keyed to its Card by `subject_card_uid` | `tables/storage/objects.rs` |

Problems:

- The Run exists twice (`wyrd.experiment_runs` and `experiments.runs`), and
  reads rebuilt it from the Bifrost revision log.
- `expected_*` columns exist only for the completeness check deleted by
  decision 9.
- `associations` mixes three relationships behind a `role` column.

## Proposed tables

| Table | Action | MLflow equivalent |
|---|---|---|
| `wyrd.experiment_runs` | **Keep**; `state` JSONB column removed (decision 10) | `runs` |
| `bifrost.experiments.runs` | **Keep** as the Run row's history (decision 17) | none (MLflow has no Run revision log) |
| `bifrost.experiments.parameters` | **Keep**, unchanged | `params` |
| `bifrost.experiments.metrics` | **Keep**; sort adds `observed_at DESC` (decision 8) | `metrics` |
| `bifrost.experiments.hardware` | **Keep**, simplified (decision 18) | system metrics (MLflow stores them as `system/*` metrics) |
| `bifrost.experiments.associations` | **Delete** | none |
| `bifrost.experiments.artifacts` | **New**: files, plots and native table references the Run saved (decision 33) | the Run's artifact references; native table data remains in Bifrost |
| `bifrost.experiments.run_cards` | **New**: Cards the Run registered (decision 16) | `logged_models.source_run_id` |
| `bifrost.storage.objects` | **Keep**, unchanged | the artifact store |

### Columns

Shared columns. `with_shared_dimensions` appends the attribution dimensions
(including `run_id`) and the catalog appends managed ingest columns to every
Bifrost table. Child tables (`parameters`, `metrics`, `artifacts`,
`run_cards`) also lead with `experiment_card_uid`, `run_started_at`,
`run_sequence` (`child_fields`). Hardware keeps decision 18's sample fields
plus the sequence/ordinal pagination ties retained by decision 36.

**`wyrd.experiment_runs`** (PostgreSQL; write-path gate, never read by the UI,
decision 21). Migration delta from today:

| Column | Type | Today | Target |
|---|---|---|---|
| `data_tenant_id`, `run_id` | UUID | primary key | keep |
| `start_key` | UUID | unique per tenant | keep |
| `experiment_card_uid` | TEXT | | keep |
| `parent_run_id` | UUID | self-reference | keep |
| `status` | TEXT | `running`/`finished`/`failed`/`killed` | keep |
| `started_at`, `ended_at` | TIMESTAMPTZ | | keep |
| `run_sequence`, `closed_sequence` | BIGINT | | keep |
| `last_request_key`, `last_request_hash` | UUID, TEXT | | keep |
| `state` | JSONB | name, description, labels, source, hardware, parameter digests, bound outputs | **drop** (decision 10) |
| `metric_rows`, `hardware_rows` | BIGINT | accepted counts | **drop** (decision 35) |
| `association_rows` | BIGINT | accepted count | **drop** (decision 12) |
| `run_name`, `description` | TEXT NULL | in `state` | **add** (decision 20) |
| `labels` | JSONB NOT NULL, object | in `state` | **add** |
| `source_repository_uid`, `source_commit`, `source_uri` | TEXT NULL | in `state` | **add** |
| `source_dirty` | BOOLEAN NULL | in `state` | **add** |
| `hardware_enabled` | BOOLEAN NOT NULL | in `state` | **add** |
| `hardware_limitations` | JSONB NOT NULL, array | in `state` | **add** |
| `start_hash` | TEXT NOT NULL | in `state` | **add** |
| index `experiment_runs_by_experiment` | | created by initial migration | already dropped by `20261123000002_experiment_hardware_rows.sql`; do not recreate |

RLS, `tenant_isolation`, `operator_access` and the status/`ended_at`/
`closed_sequence` checks are unchanged.

**`bifrost.experiments.runs`** (keep as Run history, decisions 17, 20). One
row per metadata change; the highest `run_sequence` per `run_id` is the latest
Run state (decision 40).

| Column | Type | Today | Target |
|---|---|---|---|
| `experiment_card_uid`, `experiment_name`, `experiment_version` | utf8 | | keep |
| `run_sequence` | int64 | | keep |
| `run_name` | utf8 null | | keep |
| `parent_run_id` | utf8 null | | keep |
| `status` | utf8 | | keep |
| `started_at` | timestamp | partition column | keep |
| `ended_at` | timestamp null | | keep |
| `description` | utf8 null | | keep |
| `labels` | variant | | keep |
| `source_repository_uid`, `source_repository_name`, `source_repository_version`, `source_commit`, `source_uri` | utf8 null | | keep |
| `source_dirty` | bool null | | keep |
| `hardware_enabled` | bool | | keep |
| `hardware_limitations` | list<struct> | | keep |
| `closed_sequence` | int64 null | | keep |
| `expected_parameter_count`, `expected_metric_rows`, `expected_hardware_rows`, `expected_association_rows` | int64 null | completeness | **drop** (decision 9) |
| `table_outputs` | list<struct name, table_uid, table_name, expected_rows> | | **drop**; output references live in `artifacts` (decision 33) |
| `recorded_at` | timestamp | not present | **add** (decision 20) |

**`bifrost.experiments.parameters`** (unchanged): `name`, `value_type`,
`value_int`, `value_float`, `value_string`, `value_bool`, `value_json`. First
row per name wins (decision 11).

**`bifrost.experiments.metrics`** (layout change only): `record_ordinal`,
`name`, `value`, `step`, `observed_at`.

**`bifrost.experiments.hardware`** (decisions 18, 36). Authored sample columns:
`experiment_card_uid`, `run_id`, `name`, `value`, `observed_at`. Retain
`run_sequence` and `record_ordinal` as stable pagination tie fields (decision
36). Drop `producer_id`, `unit`, `scope`, `resource_key`,
`sample_interval_ms` and `run_started_at`.

**`bifrost.experiments.artifacts`** (new, decision 33): common identity fields
`experiment_card_uid`, `run_id`, `run_started_at`, plus `path` (logical output
name), `kind` (`file` or `table`), `recorded_at`, and nonnegative Int64
`record_ordinal`. File rows populate
`storage_path` (joins `storage.objects.storage_path`); table rows populate
`table_uid` and `table_name`. The other kind's reference fields are null,
validated by the server. Each native table output registers once, even when
empty; later calls append to its existing Bifrost table. No separate
`table_outputs` column or reference table is added. Retain existing request-order
ordinals, select current by greatest (run_sequence, record_ordinal), and preserve
path/sequence/ordinal history pagination. Parameter reads use the first recorded
value per name. PostgreSQL state and server conflict checks stay deleted.
Approved revision 22 adds only shared SDK Run memory: skip identical repeats,
reject changed values locally and restore from ordinary resume reads with the
accepted visibility gap. This adds no schema columns or global enforcement.

**`bifrost.experiments.run_cards`** (new, decision 16): `card_uid`,
`card_kind`, `card_name`, `card_version`, `recorded_at`. The maintainer removed
role/context from Run reads, filters and helper options. Keep Card logging helpers;
add no role/context columns or replacement association store.

**`bifrost.experiments.associations`**: deleted (decision 12).

**`bifrost.storage.objects`** (unchanged): `storage_path`, `upload_id`,
`backend`, `sha256`, `size_bytes`, `content_type`, `sse_marker`, `origin`,
`relative_path`, `state`, `recorded_at`, `subject_card_uid`.

### Layouts

`Day(column) | sort keys | Bloom columns`. "Today" is the current
`tracking_tables_declare_the_approved_layouts` assertion.

| Table | Today | Target |
|---|---|---|
| `runs` | `Day(started_at) \| experiment_card_uid, started_at DESC, run_id, run_sequence DESC \| experiment_card_uid, experiment_name, run_id, parent_run_id, source_repository_uid` | unchanged |
| `parameters` | `Day(run_started_at) \| experiment_card_uid, name, run_id \| experiment_card_uid, run_id, name, value_string` | unchanged |
| `metrics` | `Day(observed_at) \| experiment_card_uid, name, run_id, step DESC \| experiment_card_uid, run_id, name` | sort adds `observed_at DESC` after `step DESC` (decision 8) |
| `hardware` | `Day(observed_at) \| experiment_card_uid, run_id, producer_id, observed_at \| experiment_card_uid, run_id, name, producer_id, resource_key` | `Day(observed_at) \| run_id, observed_at \|` Blooms: see Open questions |
| `artifacts` | new | `Day(run_started_at) \| experiment_card_uid, run_id, path \| run_id, storage_path` |
| `run_cards` | new | `Day(run_started_at) \| experiment_card_uid, run_id \| run_id, card_uid` |
| `associations` | `Day(run_started_at) \| ...` | deleted |

## How they relate

```
Experiment Card (registry)
  └─< wyrd.experiment_runs            experiment_card_uid
        ├─< experiments.parameters    run_id
        ├─< experiments.metrics       run_id
        ├─< experiments.hardware      run_id
        ├─< experiments.artifacts     run_id
        │     ├── storage.objects     storage_path (file)
        │     └── native Bifrost table table_uid/table_name (table reference)
        └─< experiments.run_cards     run_id
              └── Card (registry)     card_uid
```

## Reads

Every UI read is Bifrost (decision 21). Metric and hardware observation bounds
are explicit (decisions 38–39). Run lookup needs only Run ID (decision 40).
Where child rows use `run_started_at`, `S` is the actual recorded `started_at`
from the selected Bifrost Run revision, never a timestamp inferred from UUIDv7.
Search start bounds are optional (decision 44).

| UI | Query |
|---|---|
| Runs table, search | highest-sequence `experiments.runs` record per Run, optional start bounds, then agreed filter joins and ordering/cursor (decisions 40, 44); full SQL on the Query page (decision 23) |
| Run page, status | `experiments.runs WHERE run_id = ? ORDER BY run_sequence DESC LIMIT 1`; no required timestamp or preliminary PostgreSQL Run lookup (decision 40) |
| Parameters | `parameters WHERE run_id = ? AND run_started_at = S`, earliest row per name (decision 11) |
| Latest metric | `metrics WHERE run_id = ? AND name = ? ORDER BY step DESC, observed_at DESC, run_sequence DESC, record_ordinal DESC LIMIT 1`; observation bounds only when requested (decisions 8, 38) |
| Metric chart | `metrics WHERE run_id = ? AND name = ?`, explicit observation bounds only when requested, with bounded pages and cursor (decision 38) |
| Hardware | `hardware WHERE run_id = ?`, optional measurement name and explicitly requested observation bounds; bounded pages ordered by `observed_at, run_sequence, record_ordinal` (decision 39) |
| Outputs | `artifacts WHERE run_id = ? AND run_started_at = S`, bounded by path/cursor; includes file and native-table references (decision 33) |
| Files, plot preview | File-kind artifacts join `storage.objects` by `storage_path`, scoped by Run and actual start time, folding storage events under decision 14; preview additionally selects the logical file path. Table references do not join object inventory. |
| Lineage | `run_cards WHERE run_id = ? AND run_started_at = S` |

## Decided

- The `associations` table is replaced by `artifacts` and `run_cards`. The
  earlier proposal to remove public Card helpers is not retained.
- Historical path-uniqueness policy is withdrawn. Current duplicate avoidance
  uses client Run state and ordinary reads; it is not a schema uniqueness guard.
- `storage.objects` read under its event-log contract (decision 14).

## Remaining questions

The original schema questions are resolved by decisions 33–40 or repository
evidence: keep `started_at`, keep readable names/versions, move native output
references to `artifacts`, remove the counters and retain hardware pagination
ties. The Runs-by-Experiment index is already dropped. Hardware Bloom selection
is an implementation-owned layout choice under existing shared requirements,
not another product decision.

The current [replacement proposal](tasks-006-008-proposal.md) withdraws
server duplicate guards, strict read coverage and extra close coordination.
Only the existing Scribe ACK is used. Client Run state avoids ordinary repeated
uploads. The earlier decisions file is historical except retained schemas/client
scope; it is not approval to restore those withdrawn mechanisms.

## Spec impact

Revises approved spec text on Bifrost-only reads (`spec.md:368-369`,
`413-419`), the five-table appendix (`spec.md:404`), REQ-006 associations
(`spec.md:255-266`), and search filters (`spec.md:350`). Wording follows the
user's decisions.
