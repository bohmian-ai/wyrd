# Experiment tracking storage and SQL design

Status: finalized — maintainer agreed the TASK-003A proposal and requested its task.
This updates the existing storage handoff with the agreed tracking direction.
Spec revision 8 records the amendment as a draft; owning architecture is updated.
Implementation remains pending explicit approval of the amended spec.

## Problem

Tracking was laid out for append-only writes before its query relationships and
physical layout were designed. Scientists need to discover experiments, find
trials by configuration/result, compare trials, inspect observations and follow
exact outputs. The approved UI and direct Bifrost Query UI are both consumers.
The current search constructs history-wide windows and completeness joins even
where much narrower SQL would suffice.

## Desired outcome

Five understandable relational tables and one composable query contract. Optional
filters determine the scans, joins, aggregation, ordering and pagination required
for a particular request. UI presets are explicit inputs, not hidden backend
constraints. Direct SQL exposes the same underlying facts and meanings.

## Recommendation and deliberate tradeoffs

1. Keep five tenant-local built-ins: runs, parameters, metrics, hardware and
   associations. Separate hardware from user metrics; do not add summary tables,
   a second Experiment registry, a projection framework or a new worker.
2. A user metric belongs to a Run. Its series key is Run plus name. Remove optional
   Model/Data fields from metric writes, observations, predicates and ordering;
   Model/Data remain exact Run associations. Use names such as train_loss and
   val_loss to distinguish measurements.
3. Store filterable parameter scalars in native typed columns. Keep labels as the
   existing Variant map, with existing nested projection/pruning support.
4. Store readable Experiment identity on Run rows and readable associated Card
   identity on association rows. UIDs remain exact join identities.
5. Preserve append-only accepted facts and lifecycle revisions. Express current
   state and latest values in SQL, without claiming an upsert facility exists.
6. Make Run dates and observation dates independently optional. Build only the
   requested SQL dependencies and use existing Oracle binds and execution.
7. Use filtered ordered aggregation for latest metric selection. Do not rank
   every observation with row_number on every Run search.
8. Keep visible-count completeness, scoped to eligible Runs or the returned page.
   Do not introduce a stored complete flag or a new completeness-proof system.

Intentional limits: absent date filters, searches may span retained history.
Latest-value aggregation still reads qualifying observations; complete-only
queries still count qualifying Runs' child history. This recommendation chooses
bounded scans when bounds are supplied, selective joins, native values and
ordinary OLAP operations rather than maintained current-value indexes. It does
not promise page-proportional work, constant-time ranking, numerical latency or
elimination of every completed-Run recount. These are chosen limits, not open
implementation decisions or performance claims.

## Queryable table outputs

The maintainer locked log_table as append-only queryable bifrost.datasets rows
with automatic initial schema/table registration and no Data Card. The
[public interface](experiment-public-interface.md#warehouse-native-log_table-locked-decisions)
owns input inference, optional schema/layout and reuse of Arrow/Scribe/Forge.
Use one destination per Experiment name/output across versions, with
Experiment UID/name/version and managed Run ID on rows. Repeated calls append;
existing batch identities handle transport retries. No destination override,
publication_id, per-call snapshot or sixth publication metadata table is included.
Native layouts automatically retain Blooms on injected Experiment UID/name/version
and managed Run ID. Optional user layout adds eligible Blooms under existing
limits; other omitted settings use existing Bifrost defaults. These semantics are
locked; remaining integration work must preserve them.
Run metadata carries table_outputs, one logical output name and resolved table
identity per output. Its terminal revision includes accepted row totals per output.
Stamp internal run_sequence on dataset batches and count visible rows by exact
Experiment/Run through closed_sequence. Repeated calls reuse the entry; a typed
empty output retains an entry with zero expected rows at close. Existing coordination and
acknowledgements fence close against accepted writes, without storing dataframe
values. Partial delivery remains explicit and cannot silently finish successfully;
missing/degraded output reads cannot establish completeness.
The five schemas below remain tracking facts,
not the schemas of caller result tables. Actual supplied files remain Artifacts.

## Constraints and non-goals

Bifrost owns all recorded results. PostgreSQL tracking rows remain write
coordination only. Reuse tenant-bound Scribe fences, Oracle planning/read terminals,
Forge and canonical schema/layout owners. Preserve ordinary retries, single-writer
lifecycle, exact version selection and cursor binding. No benchmarks, production
edits, arbitrary filter-language parser, public DML, per-Run physical table,
compatibility aliases or automatic data reset are proposed.

## Schema and relationships

Types below: text = Utf8; int = Int64; float = Float64; instant = Timestamp(us, UTC).
`?` is nullable. All other fields are required. IDs keep existing domain validation;
sequences/ordinals/steps are nonnegative; metric values are finite.

All five tables inherit the existing managed columns once: run_id,
workload_card_uid, subject_card_uid, sub_principal_id, act_principal_id,
wyrd_request_id and wyrd_ingested_at, plus the six existing Service/subject
attribution dimensions. Tracking requires managed run_id. Tenant identity is the
physical authenticated binding, never a caller-authored column. Physical nullability
of the shared run_id remains unchanged.

All child tables additionally contain:

```text
experiment_card_uid text
run_started_at      instant
run_sequence        int
```

Run identity and run_started_at are stamped from accepted Run state. Duplicating
Run start allows safe cohort predicates on children without treating observation
or ingest time as equivalent to Run start.

```mermaid
erDiagram
    RUNS ||--o{ PARAMETERS : "experiment_card_uid + run_id"
    RUNS ||--o{ METRICS : "experiment_card_uid + run_id"
    RUNS ||--o{ HARDWARE : "experiment_card_uid + run_id"
    RUNS ||--o{ ASSOCIATIONS : "experiment_card_uid + run_id"
```

RUNS here means each logical Run after current-revision selection. These are
logical keys enforced by admission, not Iceberg foreign-key constraints. Joins
use Experiment UID and Run ID. Do not join every raw Run revision to its children
and multiply their row counts.

### runs

One accepted lifecycle/metadata revision per
(experiment_card_uid, run_id, run_sequence).

```text
experiment_card_uid          text
experiment_name              text
experiment_version           text
run_sequence                 int
run_name                     text?
parent_run_id                text?
status                       text
started_at                   instant
ended_at                     instant?
description                  text?
labels                       Variant
source_repository_uid        text?
source_repository_name       text?
source_repository_version    text?
source_commit                text?
source_uri                   text?
source_dirty                 bool?
hardware_enabled             bool
hardware_limitations         List<Struct<producer_id:text?, measurement:text,
                               reason:text, observed_at:instant>>
closed_sequence              int?
expected_parameter_count     int?
expected_metric_rows         int?
expected_hardware_rows       int?
expected_association_rows    int?
table_outputs                List<Struct<name:text, table_uid:text,
                               table_name:text, expected_rows:int?>>
+ inherited managed columns and attribution
```

Current state is the greatest sequence. Emit revisions on start, actual metadata
or hardware-state changes, and end; not on metric-only/parameter-only delivery.
Sequence gaps are valid. Labels are the complete current map in each revision;
updates/description clearing preserve existing supported operations. No new label
removal API is introduced.

Experiment/source descriptors come from exact resolved Cards and must agree with
UIDs. Do not copy Card specs. Name/version fields are immutable identity labels,
not lexicographic latest-version selectors. Parent belongs to the same exact
Experiment and is validated at creation under existing lifecycle rules.

Terminal revisions require all four nonnegative expected totals and a closed
sequence; running revisions leave them null. User metrics and hardware now have
separate totals. Same-status end replay preserves the accepted terminal snapshot.
table_outputs is empty before any output is bound. Entries persist across resume;
expected_rows is null while running and a nonnegative accepted row total at close.
Table identity uses the existing resolved Bifrost identity, not a Card reference
or a data snapshot. Completeness additionally checks each listed output's visible
row total through closed_sequence, independently of query observation-date bounds.

### parameters

One fixed setting per (experiment_card_uid, run_id, name).

```text
+ common child columns
name          text
value_type    text          # int | float | str | bool | json
value_int     int?
value_float   float?
value_string  text?
value_bool    bool?
value_json    Variant?
```

Exactly the slot selected by value_type is present. Type names retain existing
ParameterValue discriminators. Preserve existing normalization and equality;
integers never pass through Float64. JSON null is present inside Variant with
value_type=json; missing parameter means no row. JSON stays structured and uses
the existing JSON equality path; it does not acquire an alternate text-only value
contract. Scalar filters need neither Variant extraction nor numeric casts.
Same-value replay adds no new setting; different-value replay conflicts.
No physical column per user-chosen parameter and no redundant full tagged copy.

### metrics

One user observation per
(experiment_card_uid, run_id, run_sequence, record_ordinal).

```text
+ common child columns
record_ordinal int
name           text
value          float
step           int
observed_at    instant
```

Series identity is (experiment_card_uid, run_id, name). Repeated steps remain
observations, not overwrites. Latest is greatest (step, observed_at, run_sequence,
record_ordinal). No Model/Data context fields and no hardware columns.
A metric can be logged before any Model or Data Card has been associated.
If one Run evaluates several datasets, use distinct metric names or separate
Runs. A Run-level Data association alone does not prove which metric measured
that Data; the system must not infer that relationship.

### hardware

One measurement per
(experiment_card_uid, run_id, run_sequence, record_ordinal) within this table.

```text
+ common child columns
record_ordinal     int
producer_id        text
name               text
value              float
observed_at        instant
unit               text
scope              text
resource_key       text?
sample_interval_ms int?
```

A series includes producer, name, scope, resource and unit. Preserve existing
measurement names/meaning, explicit host/process/core/interface scope, positive
intervals where required, portable sampling and limitations. Resume on another
host creates a different producer series. There is no artificial training step.
Missing baselines produce limitations/gaps, not zero samples.

### associations

One accepted input/output fact per
(experiment_card_uid, run_id, run_sequence, record_ordinal).

```text
+ common child columns
record_ordinal int
card_uid       text
card_kind      text
card_name      text
card_version   text
role           text          # input | output
context        text?
logical_path   text?
```

Readable descriptors are server-resolved and must agree with exact Card UID.
Context is the existing purpose label, such as training/evaluation/candidate.
A metric does not reference this row; it references the Run.

For named Artifact outputs, greatest (run_sequence, record_ordinal) per Run/path
selects current output. Preserve prior exact associations for history. A path may
name a collection; existing manifests resolve its files. Bytes, previews, full
inventories and Verifier judgments are not copied into tracking tables. A single
output Model is a mock fixture shape, not a table uniqueness constraint.

## Existing completed-object schema (reused, not new)

From crates/vala/vala-bifrost-redux/src/tables/storage/objects.rs:

```text
bifrost.storage.objects
  storage_path: Utf8
  upload_id: Utf8?
  backend: Utf8
  sha256: Utf8?
  size_bytes: Int64
  content_type: Utf8?
  sse_marker: Utf8?
  origin: Utf8
  relative_path: Utf8?
  state: Utf8
  recorded_at: Timestamp(us, UTC)
  + shared system dimensions and managed columns
```

origin is card_file, file_upload or card_envelope; state is completed or deleted. subject_card_uid binds Card objects and relative_path names their file; storage_path identifies the object. The table is append-only; a Card deletion dominates its completion rows. PostgreSQL upload sessions/manifests coordinate registration and transfer recovery; shared Card file listing/hydration/preview/download metadata reads Bifrost object facts after authorization, without a PostgreSQL object-read fallback (approved specification revision 19). Completion waits for its own inventory-row admission; admission and query visibility remain distinct. The present change neither duplicates nor replaces this table.

Authority: architecture/bifrost-design.md completed-object inventory and architecture/wyrd-design.md Heavy artifacts. Verified by reading those owners and existing ObjectsTable/managed-column definitions; no runtime test or schema migration performed.

## Physical layouts and how scans use them

Use Bifrost's existing daily partition, explicit sort and targeted Bloom facilities.
Do not add Experiment/Run identity partitions or bucket partitions for this change.
The earlier 16-bucket default had no demonstrated requirement and is withdrawn.
Sorting and Blooms already support the stated Experiment/Run equality predicates
without multiplying the partitions and small-file boundaries of each day.

| Table | Partition and canonical time column | Physical sort keys in priority order |
|---|---|---|
| runs | day(started_at) | experiment_card_uid ASC, started_at DESC, run_id ASC, run_sequence DESC |
| parameters | day(run_started_at) | experiment_card_uid ASC, name ASC, run_id ASC |
| metrics | day(observed_at) | experiment_card_uid ASC, name ASC, run_id ASC, step DESC |
| hardware | day(observed_at) | experiment_card_uid ASC, run_id ASC, producer_id ASC, observed_at ASC |
| associations | day(run_started_at) | experiment_card_uid ASC, run_id ASC, logical_path ASC, run_sequence DESC |

Nullable sort fields use NULLS LAST. These are physical clustering keys, not the
rows' user-visible order. The UI/direct SQL still requests its desired ORDER BY.
Service attribution stays stored/queryable but does not lead tracking's layout.

An Experiment UID is a valid clustering column because equality defines the
comparison group; the numeric/lexicographic order of different UIDs has no product
meaning. Inside a sorted object, equal Experiment UIDs are adjacent, which can
narrow row-group/page min/max ranges. Metrics additionally group a named series
across Runs; parameters group a named setting; hardware groups a Run/producer;
associations group a Run/output path. This favors Experiment-scoped queries. A
cross-Experiment newest-first query trades that locality for broader scanning;
there is no claim that one layout is optimal for every optional query shape.

Complete proposed Bloom lists, replacing the generic tracking creation defaults:

- runs: experiment_card_uid, experiment_name, run_id, parent_run_id,
  source_repository_uid.
- parameters: experiment_card_uid, run_id, name, value_string.
- metrics: experiment_card_uid, run_id, name.
- hardware: experiment_card_uid, run_id, name, producer_id, resource_key.
- associations: experiment_card_uid, run_id, card_uid, card_name, logical_path.

A Bloom answers whether an equality/IN lookup value can be present in a row
group. A negative skips that group; a positive still needs normal evaluation.
It neither orders rows nor accelerates arbitrary ranges. Leading-column statistics
may already exclude a group before Bloom evaluation; do not equate enabled Blooms
with additional pruning on every query. Preserve Wyrd's existing Bloom writer
policy (currently 1 percent false-positive probability), encodings and row-group
geometry. Do not enable Blooms on every column or add writer tuning knobs.

For an illustrative request for val_auc in Experiment E over two observation days:

1. The explicit observed_at lower/upper predicates let the native partition/file
   pruning path exclude unrelated days; a partial-day boundary is still a row filter.
2. Projection reads only identity, ordering and value columns required by the query.
3. The Experiment UID/name predicates reach Parquet statistics and applicable
   Blooms. A selected-Run query additionally supplies run_id equality/IN. Physical
   clustering can reduce groups/pages containing the selected Experiment/series;
   Bloom negatives can reject other groups that min/max did not exclude.
4. Remaining rows are filtered, grouped and ordered by the requested SQL. A
   LIMIT after latest-value aggregation is not permission to skip qualifying
   observations arbitrarily.

This is a mechanism explanation, not an asserted execution plan or benchmark.
Scribe's bounded staging sorts within its output objects, and Forge rewrites
honor the retained table layout. Objects can overlap in key ranges: there is no
B-tree, globally sorted file sequence or guaranteed sort elimination. Active
memtables use existing batch-bound pruning, not Parquet Bloom filters.

Run-start bounds prune Run/parameter/association days. Observation bounds prune
metric/hardware days. run_started_at on observation rows also supports cohort
filtering/statistics, but is not their partition time. Never infer observation
bounds from server Run times, because producer timestamps need not lie inside
those times. Missing optional bounds mean no corresponding pruning promise.

PhysicalLayout::resolve remains the only validator/definition owner. Scribe and
Forge writers honor its declared Blooms/sort; Oracle uses existing file/row-group/
page pruning and records the separate statistics/Bloom outcomes. Source evidence
and DataFusion guidance are linked below.

## Read contract owner

The [public interface](experiment-public-interface.md#composable-read-contract)
owns optional bounds, metric semantics, history ordering, UI range inputs and
cursors. The SQL below composes those inputs; it is not a per-screen API.

### Shared hardware sample reads

RunRecord.hardware is enabled/measurement/limitation metadata, not sample history.
Charts, SDK users and Query UI read bifrost.experiments.hardware through the
existing authenticated Bifrost query API and UI server executor: Oracle, typed
QueryParam binds, cancellation and query limits are shared. No hardware-only
endpoint or browser tracking store is added. Chart requests use the selected exact Experiment UID/Run ID;
optional observed_from/observed_before and name/producer/scope/resource/unit
predicates use binds. Project required series/value fields and read bounded pages
in observed_at, run_sequence, record_ordinal ascending order, continuing with a
keyset predicate after the last tuple. Retain producer/resource series, gaps and
loaded ranges. Chart bounds do not change recording completeness. Native outputs
use the same query machinery for their discovered table and exact Experiment/Run.

## SQL construction and execution

Extend HistoryReader and existing tracking owners. No new query engine or builder
framework. Collect provided clauses and QueryParam binds through the existing
BifrostQueryRequest. Operators, column names and sort directions come from closed
typed inputs; values use $1..$n, with timestamp casts on bound values only.
Do not interpolate user values or emit ($n IS NULL OR column >= $n).

Construct only necessary dependencies:

1. Scan runs with immutable Experiment/Run/start bounds, projecting required
   columns; select current revisions. Apply mutable status/labels/end predicates
   to current state. Filtering obsolete statuses before revision selection is wrong.
2. Apply only requested parameter/Card/source/parent filters. Use filtered
   semijoins/EXISTS for one-to-many relationships, avoiding duplicate Run rows.
3. Only when requested, scan the named user metrics for candidate Runs, applying
   explicit observation/cohort bounds directly to those scans. Combine repeated
   uses of the same needed names into a shared latest-metric relation.
4. Aggregate latest values with ordered first_value per Experiment/Run/name.
   Use identical ordering for returned value/step/time, or one ordered Struct
   when several fields are needed. Do not use max(value) for latest.
5. Apply latest-value predicates after aggregation. If complete-only, independently
   count required child histories for remaining eligible Runs before pagination.
6. Apply explicit order, cursor and LIMIT n+1. Load returned Runs' parameter and
   metric summaries in bulk, with the same supplied observation interval. Counts,
   facets and tracked identities are separate requested queries over the same
   filtered population, not computed from the page and not loaded unconditionally.

Use projections before wide joins, direct column comparisons, static name/ID
predicates and filtered aggregation. DataFusion owns join selection, pushdown,
Top-K, spilling and distribution. Do not force join algorithms or promise a CTE is
materialized/an optimization barrier. Oracle's current providers already support
Parquet/Bloom/statistics pruning, live batch bounds and dynamic filtering.
Push a Run-start cohort predicate to child run_started_at only when it is
logically implied; never propagate ended_at or observation bounds as if equivalent.
There is no LIMIT inside metric history before latest aggregation for a leaderboard.
A legitimate page-first read is only hydration after all selection filters/order.

## Table relationships for the six user journeys

The SQL below illustrates supplied filters; the builder omits unsupplied clauses.
It does not hardcode a screen-specific query. Common current_runs selects the
highest Run revision, optionally scoped before selection by immutable predicates:

```sql
WITH ranked_runs AS (
  SELECT experiment_card_uid, run_id, run_name, status, started_at, ended_at,
         row_number() OVER (
           PARTITION BY experiment_card_uid, run_id
           ORDER BY run_sequence DESC
         ) AS revision_position
  FROM bifrost.experiments.runs
  WHERE experiment_card_uid = $1
    AND started_at >= $2::timestamptz
    AND started_at < $3::timestamptz
), current_runs AS (
  SELECT experiment_card_uid, run_id, run_name, status, started_at, ended_at
  FROM ranked_runs WHERE revision_position = 1
)
```

### Search Experiments

```sql
SELECT DISTINCT experiment_card_uid, experiment_name, experiment_version
FROM bifrost.experiments.runs
WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz
  AND experiment_name LIKE $3
ORDER BY experiment_name, experiment_version;
```

This is discovery of recorded Experiments. All declared definitions, including
Experiments with zero Runs, remain ordinary Card listing/search. No new registry
mirror is needed. Version text is identity/display, not semantic version sorting.
Run counts/status facets select current Runs and aggregate over the selected
population, never raw revision counts or just the returned page.

### Search Runs for an Experiment

Using current_runs above, optionally add a typed parameter filter:

```sql
SELECT r.run_id, r.run_name, r.status, r.started_at
FROM current_runs r
WHERE r.status = 'finished'
  AND EXISTS (
    SELECT 1 FROM bifrost.experiments.parameters p
    WHERE p.experiment_card_uid = $1
      AND p.run_started_at >= $2::timestamptz
      AND p.run_started_at < $3::timestamptz
      AND p.run_id = r.run_id
      AND p.name = $4 AND p.value_type = 'int' AND p.value_int = $5
  )
ORDER BY r.started_at DESC, r.run_id ASC
LIMIT 51;
```

An association filter is another EXISTS against associations, restricted by Run
and Experiment, exact card_uid and any requested role/context. Labels filter the
current revision's Variant using the existing supported path operators.

### Search metrics

```sql
SELECT DISTINCT name
FROM bifrost.experiments.metrics
WHERE experiment_card_uid = $1
  AND observed_at >= $2::timestamptz AND observed_at < $3::timestamptz
ORDER BY name;
```

One Run's observations add run_id/name filters and select step, observed_at,
value, sequence and ordinal, ordered/paged as requested. No Run join is needed
unless Run attributes/elapsed-time origin are requested. Elapsed time is
observed_at minus Run.started_at; never silently clamp producer clock offsets.

### Search parameters

```sql
SELECT run_id, name, value_int
FROM bifrost.experiments.parameters
WHERE experiment_card_uid = $1
  AND run_started_at >= $2::timestamptz AND run_started_at < $3::timestamptz
  AND name = $4 AND value_type = 'int' AND value_int = $5;
```

Distinct name/value_type discovers settings. Join current Runs only to request
Run metadata or lifecycle filters. Native numeric columns also support ordinary
SQL ranges; the existing public parameter-filter API retains equality.

### Compare selected Runs against a metric

Filter current Runs and observations by supplied Run IDs. Aggregate each named
metric to its latest value, then LEFT JOIN on Experiment/Run so missing values
remain missing rather than removing selected Runs. Parameters are another
selected-Run query over their union of keys; UI alignment is presentation, not
an opaque compare service. Curves use filtered observation rows for those same
Runs. Associate exact Model/Data/source identities independently via associations.
Do not join every parameter to every metric observation.

This standalone example compares three selected Runs' lifetime latest value for
the metric bound as $4. It deliberately supplies no date bounds:

```sql
WITH selected_runs AS (
  SELECT experiment_card_uid, run_id,
         first_value(run_name ORDER BY run_sequence DESC) AS run_name
  FROM bifrost.experiments.runs
  WHERE run_id IN ($1, $2, $3)
  GROUP BY experiment_card_uid, run_id
), latest_metric AS (
  SELECT experiment_card_uid, run_id,
         first_value(value ORDER BY step DESC, observed_at DESC,
                     run_sequence DESC, record_ordinal DESC) AS metric_value
  FROM bifrost.experiments.metrics
  WHERE run_id IN ($1, $2, $3) AND name = $4
  GROUP BY experiment_card_uid, run_id
)
SELECT r.experiment_card_uid, r.run_id, r.run_name, m.metric_value
FROM selected_runs r
LEFT JOIN latest_metric m
  ON m.experiment_card_uid = r.experiment_card_uid AND m.run_id = r.run_id
ORDER BY r.run_id;
```

### Return top ten Runs by metric

Append the following CTEs and SELECT to the common current_runs SQL. This example
supplies both a Run-start cohort and an observation interval; either is optional
in the actual contract. $4 is the metric name, $5/$6 its observation interval.

```sql
, eligible_runs AS (
  SELECT experiment_card_uid, run_id, run_name
  FROM current_runs WHERE status = 'finished'
), metric_values AS (
  SELECT m.experiment_card_uid, m.run_id,
         first_value(m.value ORDER BY m.step DESC, m.observed_at DESC,
                     m.run_sequence DESC, m.record_ordinal DESC) AS metric_value
  FROM bifrost.experiments.metrics m
  JOIN eligible_runs r
    ON r.experiment_card_uid = m.experiment_card_uid AND r.run_id = m.run_id
  WHERE m.experiment_card_uid = $1
    AND m.run_started_at >= $2::timestamptz
    AND m.run_started_at < $3::timestamptz
    AND m.name = $4
    AND m.observed_at >= $5::timestamptz
    AND m.observed_at < $6::timestamptz
  GROUP BY m.experiment_card_uid, m.run_id
)
SELECT r.run_id, r.run_name, m.metric_value
FROM eligible_runs r
JOIN metric_values m
  ON m.experiment_card_uid = r.experiment_card_uid AND m.run_id = r.run_id
ORDER BY m.metric_value DESC, r.run_id ASC
LIMIT 10;
```

For val_loss choose ASC. A value predicate goes after metric_values; applying it
before first_value would let an obsolete good observation qualify. Best-ever is
an explicit different aggregation, max/min, not this latest-value ranking.
This inner-join SQL excludes missing metrics. The typed API's sort-only semantics
retain missing values last as approved; adding a metric comparison excludes
missing values. No new implicit metric-presence rule or sentinel comparison is
added to user requests.
Complete-only requests additionally join the completeness relation before LIMIT.

## Completeness, failures and retry flow

Each requested terminal Run is complete only when its latest revision has the
closed boundary and four totals, and separately aggregated visible child counts
through that boundary match: distinct parameter names, user observation rows,
hardware rows and association rows. Each count query joins/scopes candidate Run
and Experiment IDs and respects closed_sequence. Parameter/association scans can
also use known Run-start days. Do not restrict completeness to a metric name,
chart date window or selected observation page. Do not join raw child tables to
each other before counting. Coalesce a missing count to zero only under successful
source visibility; an expected zero does not excuse a degraded read.

include_pending=true does not compute completeness for the whole search: select
the page first and establish its reported recording state. include_pending=false
must establish complete eligibility before order/LIMIT; filtering only after
selecting a page is incorrect. Failed/truncated queries fail normally. Known
degraded sources cannot yield recording=complete; complete-only selection fails
with existing visibility-unavailable behavior. The shared tracking reader owns
this terminal handling. Direct Query UI SQL can show count agreement but must
also expose its existing out-of-band query-terminal limitations.

Write flow remains the current Tracking owner and Scribe outbox:

1. Start resolves exact Experiment/source once; coordination assigns Run identity
   and accepted start. Publish the initial revision with readable descriptors.
2. Parameter admission validates immutable settings and publishes typed rows.
   A user metric batch appends observations without requiring Model/Data links.
   Split hardware samples using deterministic ordinals, and increment separate
   user/hardware accepted counters. Do not mirror values into PostgreSQL.
3. Card/Artifact logging resolves/authorizes exact references once and writes
   associations with descriptors/path. Replacing a path retains prior versions.
   Upload success plus failed association preserves the returned Card reference;
   it does not roll back a published Artifact.
4. Periodic shared-client delivery makes active data visible. UI/SDK/MCP/CLI and
   Query UI consume the same facts; no UI-only stream or active-Run cache owns them.
5. End drains, closes coordination and publishes the terminal revision and four
   counts. End does not wait for analytical visibility/compaction. Per-table
   fences do not promise cross-table visibility; terminal-before-child is pending.
6. An acknowledgement loss replays the accepted operation under original batch
   identities/definitions. Stable replay must not duplicate counts or rows.
   Resume preserves Run/Experiment/start/source/parameters; another host gets a
   separate hardware producer. No new lease, ledger or worker is introduced.

Keep authorization, tenant binding and permission audits in their existing owners.
Direct SQL uses existing Bifrost table/column permissions; tracking APIs retain
Experiment/Card checks. Exposing readable columns grants no new permissions.

## Implementation ownership and observable proof

- Canonical schemas/layouts/inventory: vala-bifrost-redux tables/experiments.rs and
  existing built-in provisioning paths. Hardware adds the fifth inventory entry.
- Contracts: wyrd-spec experiment shapes, optional bounds/ordering, result metrics,
  and existing authored ParameterValue; runtime schemas derive from those owners.
- Durable coordination: existing experiment_runs row/counters; add hardware count
  with a forward migration. Drop unused experiment_runs_by_experiment in a new
  migration, not by editing the applied migration. Current coordination queries
  select by run_id/start_key, not this analytical index.
- Server: Tracking and HistoryReader write projections, composable bound SQL,
  exact typed cursors, counts, existing HTTP/MCP/CLI adapters and error handling.
- Clients: shared wyrd-client metric/context removal and new read inputs, thin
  Rust/Python/TypeScript projections, authored stubs and examples. No compatibility
  fields or SDK-owned persistence. Preserve user-journey parity.
- UI: existing Experiment task integrates real reads and shared range controls;
  carries user-selected filters/sort/page state in URLs. The Query UI queries the
  same five tables through existing Oracle. Document runnable direct-SQL recipes
  in the established docs, not another implementation.

Later implementation proof uses existing SDK -> WyrdTestServer -> PostgreSQL +
real Bifrost journeys and direct SQL at their existing owners. Prove:

- optional bounds alone/together/omitted and exact boundary inclusion; no hidden
  date predicate, equivalent UI/API/direct-SQL populations;
- no metric scan for a plain Run selection query (page hydration is separately
  scoped); requested names/IDs/times and narrow projections reach the intended
  scans; partition-pruning behavior on published files and correct hot reads;
- Run-start bounds do not truncate lifetime metrics; explicit observed bounds
  change latest selection intentionally and independently;
- latest repeated-step/timestamp ordering, value filters after latest, selected
  Runs with missing metrics, top-ten ASC/DESC, and exact timestamp cursor ties;
- typed scalars/JSON/null/missing settings, correct association joins and current
  Artifact paths, readable identities and independent hardware producers;
- expected zero/nonzero totals, missing child rows, out-of-order visibility,
  replay, terminal closure and degraded-query refusal; no PostgreSQL read fallback;
- scoped children/joins do not multiply rows; Experiment counts are not page counts;
  cursor pins exact Experiment/version/query while live refresh starts a new one.

Use deterministic correctness/query-plan assertions and existing targeted lanes;
these are not benchmarks or latency targets. No new test names/commands are
invented in design. The proposal SQL has not been executed against the revised
schemas. Existing mock build/browser selfcheck passed; its data is simulated and
only establishes approved interaction reference.

## Evidence and rationale

- Packet main notes, experiment-storage/public-interface, remaining mechanics,
  handoff and observable scenarios were reviewed. The approved mock contract and
  all seven view components were read; Overview/comparison, Metrics, Parameters
  and Hardware screenshots were inspected after a successful browser selfcheck.
- architecture/bifrost-design.md sections Table and row identity, Declared types,
  Durability and visibility, Scribe, Oracle/nested reads and Forge establish the
  retained schema/fence/pruning/compaction mechanisms, not a current-value index.
- catalog/layout.rs caps one hour/day plus two extra dimensions, four scalar
  sort keys and sixteen Bloom columns. PhysicalLayout::resolve is the owner.
- oracle/memtable_source.rs prunes bounds before filtering captured batches;
  oracle/live.rs supports pushed/dynamic pruning. oracle/nested_pushdown.rs uses
  DataFusion's per-file planner; labels need not be split merely to get pruning.
- scribe/series_index.rs establishes per-table durability for existing derived
  telemetry series; it is not a cross-table transaction or tracking summary index.
- wyrd-spec/src/vala/api.rs already defines QueryParam and BifrostQueryRequest.
  Observe packages/ui/src/lib/observe.ts::Binds.over binds half-open timestamp
  predicates; verify-host.ts reuses Observe state. Existing tracking rows() sends
  empty params; existing search casts timestamp sort keys to Float64.
- MLflow SqlAlchemyStore._search_runs conditionally adds filtering/sorting joins,
  applies attribute filters/order/page and loads relationships for returned IDs.
  Its filter/order helpers use SqlLatestMetric. Dates are optional attribute
  filters, not required windows. We copy composability, not its mutable SQL store,
  offset token, string-only parameters or full filter language.
  [SQL store](https://github.com/mlflow/mlflow/blob/master/mlflow/store/tracking/sqlalchemy_store.py),
  [search guide](https://mlflow.org/docs/latest/ml/search/search-runs/).
- The pinned DataFusion fork documents ordered first_value; it selects the first
  value according to the explicit ordering. Use ordinary grouped aggregation,
  with plan/correctness verification during implementation, not an invented
  latest-value operator or assumed index.
  [Pinned aggregate documentation](https://github.com/bohmian-ai/datafusion/blob/5f4b1713af4f0394c7c564b6bc6de42e92640186/docs/source/user-guide/sql/aggregate_functions.md#first_value).
  [Provider pushdown guidance](https://github.com/apache/datafusion/blob/main/docs/source/library-user-guide/custom-table-providers.md),
  [Parquet point-query guidance](https://datafusion.apache.org/blog/2026/10/24/point-queries/),
  [sorting and Top-K guidance](https://datafusion.apache.org/blog/2026/07/20/sort-pushdown/).
  Sorting keys improves locality/statistics; Blooms are complementary equality
  pruning, not a replacement for clustering. Exact ordering across overlapping
  files must not be assumed. Wyrd writer_properties.rs declares Bloom columns;
  oracle/exec.rs records statistics, Bloom and page pruning separately.

## Decisions, standards conflicts and handoff

The recommended decisions are the five-table inventory, Run/name metrics,
typed parameter columns, readable descriptors, explicit layouts, independent
optional time filters, composable bound SQL, ordered latest aggregation,
existing exact count completeness and no new serving subsystem. UI presets remain presentation inputs owned by the public-interface design. The chosen costs and
absence of unbounded-history performance promises are stated above.

This changes approved revision 7's four-table set, schema appendix, metric
Model/Data contexts, terminal totals, and public read inputs. Draft spec revision 8 and owning Experiment/Bifrost authority now record the
maintainer-directed amendment. Explicit approval of revision 8 remains required
before implementation; no spec approval is silently inferred. The generic
Bifrost layout/tenant/fence/Oracle contracts remain intact. Changed built-ins use
the current creation-only rebuild policy; no backfill, migration alias or automatic
warehouse reset is invented. PostgreSQL coordination changes use forward migrations.

Earlier keyed-serving/summary-table proposals are withdrawn. This file owns the
current schemas, physical layouts, SQL journeys and storage flow; the public
interface owns SDK/read inputs and the Python example demonstrates their use. Do not silently
edit historical implementation evidence; TASK-003A planning carries the amended
direction into core, SDK and UI handoffs together, pending specification approval.

The maintainer agreed the combined TASK-003A proposal, including Run-output
discovery and table-write completeness integration. The design is finalized;
draft spec revision 8 awaits approval and owning architecture is updated. Ordinary
private SQL factoring, helper names and implementation test decomposition remain
implementation-owned. No production code, deployed schema, branch, commit or
remote state changed. TASK-003A records the agreed scope against draft revision 8;
planning and authority documentation are not implementation evidence.
