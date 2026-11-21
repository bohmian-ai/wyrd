# Experiment tracking public interface

Status: finalized TASK-003A design and unimplemented Python/TypeScript recording
handoff. Spec revision 8 records this agreement as a draft pending explicit approval;
revision 7 is the last approved baseline. Owning architecture is updated.

This supplement explains the selected public interface. The approved spec owns the contract and its concrete types/defaults. The [design notes](notes.md) own the broader experiment discovery, MLflow, inspection and Agent-context agreement.

## User workflow and identity

An Experiment is the named comparison group (for example, churn prediction). A Run is one concrete training/evaluation attempt within it (for example, depth 8, seed 42), with its own actual parameters, step metrics, outputs and lifecycle. This follows MLflow's model and fits Wyrd's existing Experiment contract. Wyrd's stronger native connection is exact Model/Data/Artifact identity and verification evidence, not another grouping hierarchy.

Naming is agreed: `start_run(experiment=...)` and `resume_run(...)` identify the operation on a Run within an Experiment. TypeScript uses `startRun`, `resumeRun`, and managed `withRun`. No compatibility aliases.

`start_run` selects a named Experiment and starts one fresh Run. The returned `exp` is an experiment-recording handle for that Run. Repeated calls for the same Experiment create comparable Runs. One Experiment Card is the versioned definition/grouping; it is not recreated for each metric or trial.

A name selects the latest Active Experiment version at start; a missing name creates a minimal Experiment through ordinary Card declaration. An exact Experiment CardRef selects that version and never creates or retargets it. The start result always exposes the exact resolved Experiment reference and RunId. Concurrent name creation resolves through ordinary registry conflict/version rules without silently creating a second version for the same get-or-create request.

`run_name`, description, labels, actual parameters and source provenance belong to the Run. A Run name is a display/search field, not its identity. No hidden global active-run stack is required: logging methods are on the returned handle, and concurrent handles cannot redirect each other's writes.

### Proposed Python usage

```python
from wyrd.experiment import Metric, Parameter, start_run

with start_run(
    "churn-training",
    run_name="depth-8",
    labels={"team": "retention"},
    record_hardware=True,
) as exp:
    exp.log_parameters([Parameter("max_depth", 8), Parameter("seed", 42)])
    training_ref = exp.log_data(training_card, role="input", context="training")
    exp.log_data(evaluation_card, role="input", context="evaluation")
    exp.log_metric(Metric("auc", 0.91, step=1))
    exp.log_table(predictions, name="predictions")
    exp.log_plot(residual_figure, path="plots/residuals.png")
    exp.log_artifact("reports/")
    model_ref = exp.log_model(model_card)

run_id = exp.run_id
experiment_ref = exp.experiment_ref
```

`training_card`, `evaluation_card` and `model_card` are Wyrd Cards, or their exact CardRefs. Their authoring and serialization remain with the existing Card interfaces. The user has explicitly chosen Cards/references first; these methods do not construct Cards from arbitrary Python objects.

The top-level convenience uses the normal configured Wyrd client. An optional explicit `client` selects an existing connection without modifying process configuration. Standalone tracking does not require a Service bundle. Rust and TypeScript access the same owner through their client instance.

## Write surface

Python names below are the canonical operation names; Rust keeps snake_case and TypeScript uses camelCase. Shared recording types and runtime behavior are identical across languages; Python-only framework helpers are identified explicitly. Suffixes such as a second `log_artifacts` method are unnecessary because `log_artifact` accepts both files and directories.

| Operation on `ExperimentRun` | Arguments and defaults | Result |
|---|---|---|
| `log_metric` | `metric: Metric | MetricInput` | `None` |
| `log_metrics` | `metrics: Sequence[Metric | MetricInput] | Mapping[str, float]` | `None` |
| `log_parameter` | `parameter: Parameter | ParameterInput` | `None` |
| `log_parameters` | `parameters: Sequence[Parameter | ParameterInput] | Mapping[str, ParameterValue]` | `None` |
| `log_artifact` | `source: PathLike | CardRef`, keyword `path=None` | exact Artifact `CardRef` |
| `log_plot` | `source: rendered image bytes, image file, or a supported language plotting object`, keyword required `path` | exact Artifact `CardRef` |
| `log_table` | tabular `data`, logical `name`, optional `schema`, `layout` | resolved Bifrost table reference (proposed) |
| `log_text` | `text: str`, keyword required `path` | exact Artifact `CardRef` |
| `log_json` | `value: JSON`, keyword required `path` ending in `.json` | exact Artifact `CardRef` |
| `log_model` (Python only) | `card: ModelCard | CardRef`, keyword `role="output"`, `context=None`, existing declaration `version_bump=None`, `save_args=None` where supported | exact Model `CardRef` |
| `log_data` | `card: DataCard | CardRef`, keyword `role="output"`, `context=None`, existing declaration `version_bump=None`, `save_args=None` where supported | exact Data `CardRef` |
| `log_card` | any declarable Wyrd Card or exact CardRef, keyword `role="output"`, `context=None`, existing declaration options | exact `CardRef` |
| `set_label` | `key`, `value` using existing Wyrd label validation | `None` |
| `set_labels` | mapping of label keys/values | `None` |
| `set_description` | `description: str | None` | `None` |
| `end` | keyword `status="finished"`; allowed terminal statuses `finished`, `failed`, `killed` | `RunSummary` |

The Python Model helper and shared Data helper are typed conveniences over the same declaration-and-association operation exposed by `log_card`. Rust and TypeScript have no `log_model` method; they can associate a previously published exact Model reference using `log_card`, without loading or serializing a Python model. `log_artifact(CardRef)` attaches a previously published Artifact without uploading it again. No per-kind Card instance registration methods are added.

### Metrics and parameters

Locked by the maintainer: concrete `Parameter` and `Metric` classes plus dictionary inputs. Python classes are PyO3 projections of the shared Rust values, not a separate Python recording implementation.

- `Parameter(name: str, value: ParameterValue)` is one named Run setting, using the existing value contract.
- `Metric(name: str, value: float, *, step: int = 0, timestamp=None)` is one complete observed sample.
- Singular methods accept the typed object or its field dictionary: `log_parameter({"name": "max_depth", "value": 3})`, `log_metric({"name": "auc", "value": 0.91, "step": 1})`.
- Plural methods accept a sequence of objects/field dictionaries, or a name/value mapping: `log_parameters({"max_depth": 3, "seed": 42})`, `log_metrics({"val_auc": 0.91}, step=1)`. A plural mapping always means name-to-value, never a single record; wrap record dictionaries in a sequence.
- For metric name/value mappings only, keyword `step=0`, `timestamp=None` expand into each record. Sequence inputs carry those fields per record and reject batch options rather than silently overriding records.
- Dictionary forms normalize to the same records and undergo the same shared validation before enqueueing. Unknown record fields, invalid values and wrong reference kinds are refused. Classes provide typed constructors and authored stub signatures; dictionary inputs do not bypass validation.
- Records have immutable fields. No required collection-wrapper class or arbitrary keyword metric names. Rust uses native typed records; Python accepts mappings and TypeScript accepts equivalent typed object literals/name-value objects as thin input conveniences.

- A metric belongs to its Run and has a finite f64 value, name, nonnegative signed-64-bit step and optional observation timestamp. Each sample carries its own options, including within a batch.
- Missing timestamp is captured on the producer when log_metric/log_metrics is called, so delayed batches retain observation time. Supplied timestamps describe observations, never coordination deadlines. Created/recorded times are server-owned. Metric history preserves repeated observations; the latest summary for each Run/name series uses largest step, then observation timestamp, then a stable server ordering tie-breaker.
- Model/Data Cards remain exact Run associations through log_card/log_data/log_model. Metrics carry no Model/Data selectors and can be recorded before any Card is linked. Distinguish measurements with names such as train_loss and val_loss. A Run association alone does not prove which metric measured a particular dataset; use distinct names or separate Runs when needed.
- Parameters use the existing ParameterValue contract: signed-64-bit integer, finite float, string, boolean, or JSON. The first value for a parameter name is fixed for that Run. Same-value replay is accepted; a different value is a parameter conflict, not a silent update. Changed hyperparameters belong to another Run.
- Python/TypeScript convenience values are normalized to that existing contract; booleans remain booleans, JSON null stays explicit, and integers outside the shared range are refused rather than rounded. Rust uses the existing typed ParameterValue. TypeScript accepts bigint for full-width integers, matching established binding rules; ordinary number inputs must be safe integers when interpreted as integers.
- Logging validates before enqueueing. Single-value calls use the same batched recording path. A successful buffered log call means accepted by the bounded local writer, not durable or queryable. Periodic delivery and final end/context exit expose asynchronous delivery failures; queue saturation is explicit and never silently drops experiment measurements.

### Artifacts, plots and tables

`path` is a logical Run-relative path using `/`, never a server filesystem path. Absolute paths, traversal and empty path segments are refused. Omitting it for a local file/directory uses the source basename; omitting it for an existing Artifact uses its Card name. A directory is one Artifact collection whose file paths remain relative to that directory. Attaching an existing Artifact attaches its current exact collection, not an unbounded future collection.

Local uploads reuse ordinary Artifact publication and generate a registry-safe identity from the Run and logical output name, so users need not invent a registry name for every plot. The literal generated spelling is implementation-owned; the returned exact CardRef is the public identity. Success waits for ordinary upload completion/activation and enqueues its Run association. It does not certify that the association is queryable yet. Periodic background delivery and final end/context exit drain it. If upload/declaration succeeds but association fails, the error preserves the exact CardRef so the caller can attach it again without publishing another version. No cross-resource rollback deletes a published Card.

Artifact logging records file snapshots. Reusing a logical path with identical
content can reuse the same Artifact identity; changed content retains another
exact Artifact association. Inventory exposes current selection and optional
history. Warehouse-native log_table has the separate publication semantics below;
it does not write or append an Artifact JSON file.

The portable TableData input retains ordered columns and rows of JSON scalars,
unique names, equal row widths, finite numbers and explicit null cells. Python
also supports its existing dataframe/Arrow conversion boundary. Warehouse inputs
use the resulting Arrow schema and Bifrost's existing supported-type validation;
unsupported object cells require conversion, not automatic opaque serialization.

The portable `log_plot` input is PNG/JPEG bytes or a file; its path extension and decoded content must agree. Python initially supports Matplotlib figures through the existing plotting package when installed; it serializes without adding a server plotting dependency. Rust and TypeScript callers supply rendered bytes/files. This delivers the same recorded artifact and inspection capability; language-local rendering adapters are conveniences, not server behavior. Further chart libraries need an explicit supported adapter before being advertised.

`log_json` accepts JSON-compatible values, and `log_text` accepts text without executing embedded markup. All publication/inspection resource limits and source validation apply; no pickle deserialization is implied.

### Warehouse-native log_table: locked decisions

Status: locked by the maintainer's explicit agreement. log_table appends queryable
Bifrost rows, automatically registers the initial inferred/explicit schema and
table, and stamps Experiment UID/name/version plus managed Run identity. One
physical destination per Experiment name/output is reused across versions/Runs.
Optional schema/layout inputs reuse Bifrost facilities. No Data Card, table routing
override, publication_id, per-call snapshots or publication metadata table.
Existing batch identities handle transport retries. These decisions are settled;
the helper is not implemented; spec revision 8 records the amendment as a draft.

```python
# Designed interface; not implemented. Schema/layout can be inferred/defaulted.
result = run.log_table(predictions_df, name="predictions")

result = run.log_table(
    predictions_df,
    name="predictions",
    schema=explicit_arrow_schema,
    layout=table_layout,
)
```

Derive one destination in bifrost.datasets from Experiment name plus logical
output name, using existing identifier validation and stable collision-safe name
derivation. All versions and Runs of that Experiment reuse it. Do not include
Experiment version, Card UID or Run ID in the physical name. There is no public
table override or automatic per-call/per-schema table fork. The exact generated
identifier spelling is implementation-owned.

An Experiment has no automatic version-update cadence. Republishing its authored
Card definition creates a version under the existing registry lifecycle; starting
trials or changing their actual parameters/Models/Data does not itself bump it.
Run membership still pins an exact version while physical data tables are reused.

On initial creation infer the user schema from Arrow/dataframe dtypes. An explicit
schema is checked against the input. Reject unsupported types and protected-name
collisions; untyped empty/all-null inputs need explicit types. Add the fixed
tracking identity fields, then reuse TableConfig::from_arrow and existing Bifrost
registration. Same destination/definition is idempotent under the catalog lock;
conflicts are reported. Later calls reuse the resolved binding and registered
schema. Supported compatible edits use existing explicit Bifrost alteration;
do not silently alter the table or generate a version-suffixed destination.

Native layouts inherit identity Blooms on experiment_card_uid, experiment_name,
experiment_version and run_id because these injected columns scope dataset reads.
A supplied layout retains this base set and may add eligible Bloom columns;
union/deduplicate the lists and validate existing limits rather than silently drop
the identity set. Other omitted settings use existing Bifrost defaults; sequence
is a range boundary, not a default Bloom column. PhysicalLayoutWire remains the
validator. Supplying options does not silently change an existing definition. Dataframe indexes are omitted
unless explicitly materialized. Portable TableData and supported dataframe/Arrow
inputs use Bifrost's existing supported-type rules, not opaque JSON fallback.

```text
dataframe / Arrow input
  -> existing Arrow schema conversion / validation
  -> existing table registration and resolved table version
  -> bounded Arrow batches through existing Bifrost transport/admission
  -> Scribe WAL + batch fences
  -> Scribe staged/hot Parquet
  -> Forge Iceberg promotion / maintenance
  -> Oracle query
```

The client does not produce a Parquet Artifact or attach files directly to
Iceberg. Bifrost writes its own files with its standard schema/layout, tenant
footer, statistics and Blooms. A future Parquet-file input would feed Arrow
batches through the same path; it is not an implemented/required input here.
The existing bulk Arrow method has no Correlation argument: reuse/extend the
shared batch correlation/stamping owner, rather than assume bare write_batch
stamps Run metadata or serialize the dataframe to per-row JSON.

Rows carry tracking-validated identity alongside user columns:

```text
experiment_card_uid  exact Experiment version UID
experiment_name      readable Experiment name
experiment_version   exact version selected by the Run
run_id               existing managed Run correlation
run_sequence         internal accepted ordering for output close-boundary reads
+ existing Bifrost managed principal/request/ingest-time columns
```

Reject these names in caller data. Derive/validate them against the accepted Run;
name/version must agree with its exact UID. These are dataset tracking columns,
not new universal managed fields. Other Run metadata remains in tracking tables.
Filtering run_id selects one trial; experiment_version/UID selects one version;
omitting them supports analysis across this Experiment's Runs/versions.

Repeated log_table calls append additional rows to this same logical table.
They do not replace earlier rows or create distinct per-call snapshots. Existing
Scribe batch identities deduplicate transport retries of an accepted batch.
Calling log_table again is a new append, not an implicit replay of an earlier
call; do not promise whole-call atomicity for a multi-batch input. Preserve
accepted batches and report failures using existing delivery semantics.

Return the resolved Bifrost table reference, not a new Card or snapshot receipt.
No publication_id column and no table_publications metadata table are required
by this append model. Schema table_version remains a definition version, not a
snapshot of rows. Do not expose private Parquet paths that Forge rewrites.

The maintainer agreed the following TASK-003A integration. Run metadata exposes
table_outputs: one logical name and resolved table identity per output. Terminal
revisions include each output's accepted row total; running totals remain unknown.
Repeated appends reuse that entry and typed empty output remains discoverable with
zero expected rows at close. Existing Run coordination and Bifrost acknowledgements fence
close against accepted writes. Internal run_sequence on output rows applies the
same closed_sequence boundary; output completeness counts exact Experiment/Run
rows through that boundary. Preserve accepted batches on partial delivery, expose
failure and do not silently finish successfully after a failed delivery. Missing
or degraded output reads cannot establish complete recording. No per-call
snapshot/publication system is introduced.

The UI reads table rows through Oracle, filtered by the selected Run/version.
It must not pretend a .json Artifact exists. Actual files use log_artifact;
log_data/log_card remain independent choices for users who want Data Cards.
Table and Run permissions remain enforced by their existing owners.

Grounding: wyrd-client bifrost/table.rs::TableConfig::from_arrow,
bifrost/facade.rs::{register,resolve_table,write_batch},
vala-bifrost-redux catalog/bifrost_catalog.rs::register_dataset,
Python bifrost/mod.rs::{from_arrow_ipc,write_batch}, and Bifrost Scribe/Forge
architecture. The helper reuses these mechanisms; it is not implemented yet.

### Card associations and provenance

`role` is exactly `input` or `output`. `context` is an optional user-chosen purpose such as `training`, `evaluation`, `baseline`, or `candidate`; it does not change Card identity. Existing exact references are read/authorized and linked. An authored Card uses the ordinary Cards declaration/serialization owner and returns the resolved reference, then records the association. The SDK does not mutate an already-versioned Model/Data spec to insert an experiment backpointer; the server projects the recorded relationship.

Creation accepts optional `source: ExperimentSource`. Its optional fields are exact `repository: CardRef<Repository>`, `commit: str`, `uri: str`, and `dirty: bool`. A commit requires repository identity. A URI describes where code/notebook/job came from and is not automatically fetched. Local Git metadata may be filled using the existing explicit/environment/working-directory precedence where applicable; explicit arguments take precedence, missing provenance stays absent. Record the actual producing source independently from any PR using its results. Secrets, unrestricted environment dumps and full source archives are not captured implicitly.

### Metadata

Use Wyrd `labels`, not a parallel `tags` API. Run labels and description may change while active. Repeating a label key updates its current value; the operation history remains recorded. Protected Wyrd-owned label keys cannot be authored. These helpers do not redeclare the Experiment Card or change another Run.

## Starting, nesting and ending

Proposed Python entry points:

```python
start_run(
    experiment: str | CardRef,
    *,
    run_name: str | None = None,
    description: str | None = None,
    labels: Mapping[str, str] | None = None,
    parent_run_id: RunId | None = None,
    source: ExperimentSource | None = None,
    record_hardware: bool = False,
    client: WyrdClient | None = None,
) -> ExperimentRun

resume_run(
    run_id: RunId,
    *,
    record_hardware: bool = False,
    client: WyrdClient | None = None,
) -> ExperimentRun

get_run(run_id: RunId, *, client: WyrdClient | None = None) -> RunRecord
search_runs(query: RunQuery, *, client: WyrdClient | None = None) -> Page[RunSummary]
```

Start resolves/adopts the Experiment and obtains an accepted Run identity through the server. The handle's read-only properties are `run_id`, `experiment_ref`, `run_name` and `status`. `ExperimentRun` is a client recording handle; public read results are `RunRecord`/`RunSummary`, so reading an old Run cannot accidentally open a writer.

States are `running`, `finished`, `failed`, `killed`. Entering a Python context starts no second Run. Clean exit stops hardware sampling, drains buffered tracking records and ends `finished`. An exception attempts the same drain and ends `failed`, then preserves the original exception; a cleanup failure is attached without masking it. Explicit `end(status=...)` supports non-context-managed usage. Ending twice with the same status is idempotent; attempting a different terminal status or logging after end is a conflict. A failed final drain never reports successful completion.

User decision: support `resume_run(run_id)` for unfinished Runs and keep terminal Runs closed. Resume returns a new recording handle for the same RunId and exact Experiment reference; it preserves existing parameters, labels, source, parent and recorded outputs. It accepts only local `record_hardware` and client selection, so it cannot silently replace experiment identity or Run metadata. Continue using the same logging/end methods. Reads return a read-only record; resuming explicitly requests write access. Rust exposes `Experiments::resume_run(run_id, ResumeRun options)` and TypeScript `resumeRun(runId, {recordHardware?})` with the same IO behavior as start.

An abruptly killed client cannot certify `finished`; its unfinished Run remains eligible for explicit resume. Durably accepted records survive; resume does not reconstruct observations that never left the old process buffer or replay training code. Parameters keep their original immutable values. A terminal Run refuses resume with RUN_CLOSED; another trial starts a new Run. A resumed Python context ends finished/failed by the same rules as a new context.

One active recording handle per unique Run is the supported usage model. Resume
continues unfinished work after the previous writer stops; it does not revoke or
take over another live writer. Status is running/finished/failed/killed lifecycle
metadata with start/end times, not a liveness detector or lease. Abrupt client loss
may leave running. Parameter immutability, ordinary delivery retries and refusal
after completion remain, without multi-writer coordination or a separate admission
ledger. End drains logging before completion; Bifrost visibility remains eventual.

For tuning, `parent_run_id` creates an explicit child Run in the same exact Experiment. The parent must exist and be active at child creation. Existing child Runs remain readable independently; the parent does not silently merge their metric histories or decide which child is best. No global nesting flag is required. Ordinary parallel trials use independent child handles.

### Hardware recording

User requirement: optional producer hardware recording includes CPU, memory and I/O, with the same capability across all supported platforms and SDKs. Adapt the predecessor's portable Rust/sysinfo sampling approach and keep it shared behind the Rust client. Hardware recording measures the machine/process running the experiment, not the Wyrd server.

Verified reuse: OpsML's HardwareMetricLogger in crates/opsml_types/src/cards/experiment.rs contains host CPU utilization/per-core utilization, host total/used/free/available memory, and network receive/transmit interval bytes. HardwareQueue samples/publishes in a background loop. Its network counters describe host interfaces, not exclusively this experiment's traffic; its NetworkRates values are bytes over the sampled interval rather than normalized bytes/second. Preserve correct scope/units when adapting it. The inspected sampler contains no disk read/write counters.

Agreed Wyrd hardware scope, adapting the established OpsML sample:
- sample observation timestamp, producer identity, and elapsed interval;
- host CPU utilization percent and per-core utilization;
- host memory total/used/free/available bytes and used percent;
- network receive/send bytes for the interval;
- producer-process resident memory and process disk read/write bytes for the interval.

CPU scope and I/O scope are explicit fields, not inferred from a generic usage number. Adding disk I/O and process memory extends the existing approach; do not claim the predecessor already supplies them. Verify the portable facilities on macOS arm64, Linux x86_64 and Linux arm64 before implementation acceptance. No custom OS-specific code path, /proc parsing, container introspection, or platform-gated feature is proposed.

Record hardware under the reserved system namespace with separate producer identity, so resuming on another host does not merge unrelated host measurements. Reuse the established timestamp, cpu, memory and network field names/meanings; spec revision 5 records their concrete table. Hardware field naming is not an open design item. Process resident memory and process disk I/O are the required additions to that baseline; their collection belongs to the same portable Rust owner.

Sampling and publication run automatically while active. CPU/disk/network deltas need an initial baseline; an insufficient interval is unavailable, never a fabricated zero. Optional sampler failures appear in RunRecord.hardware.limitations and do not fail training. Enabled state, available measurements and limitations are inspectable. Ending or context exit stops the sampler, collects a final meaningful sample and drains its accepted records with the other experiment records. GPU/vendor collectors are not required by the current user request.

### Delivery, live progress and read visibility

User outcome: users can watch an unfinished Run's step metrics, artifacts and hardware progress in the UI without ending it or invoking a flush helper. `step` identifies epoch/iteration; live transport comes from automatic background publication, not from the existence of a step field alone.

Log calls enqueue into the shared bounded writer. Send batches periodically and on size thresholds throughout the active Run, including sparse single-metric updates; do not defer delivery until completion or rely on another log call to wake the writer. Reuse Wyrd's existing read/query and UI refresh patterns to show advancing metric histories and latest steps. Metric history/get_run/search can read running Runs; active data is explicitly incremental. Do not create a second UI-only stream of truth. Exact batch/refresh tuning is implementation-owned and must be measured for normal sparse and dense logging; no unmeasured numerical latency guarantee is asserted here.

Remove public `flush` from the proposed helper interface. Context exit or explicit `end` automatically stops sampling, drains buffered records to durable admission, and records terminal state after accepted records. This is the approved tracking-finalization boundary recorded in architecture. It does not wait for Parquet conversion or compaction. Final-delivery failure is surfaced; successful completion never silently discards pending observations. An abrupt process kill can still lose records never admitted from its buffer; explicit unfinished-Run resume preserves accepted history, not untransmitted samples.

Read visibility remains eventual. Run read results report recording: pending | complete. Active/pending history is usable for progress, with no claim of final completeness. After terminal state, complete means its expected records are visible. Agent selection of the latest completed Run uses terminal status plus complete recording; live UI selection explicitly includes running and pending records. An empty incremental page never establishes that no metric was logged.

## Read, search and comparison surface

Methods on `Experiments` (client-owned; matching top-level Python conveniences):

| Method | Input | Output |
|---|---|---|
| `get_run` | `RunId` | `RunRecord` |
| `search_runs` | `RunQuery` | `Page<RunSummary>` |
| `get_metric_history` | `RunId`, metric name, optional observation bounds/order/direction, `PageRequest` | `Page<MetricPoint>` |
| `list_artifacts` | `RunId`, `path=""`, `history=False`, `PageRequest` | `Page<RunArtifact>` |
| `download_artifact` | `RunId`, logical path, destination; optional exact Artifact ref to select a prior snapshot | existing `DownloadOutcome` |

Experiment definition create/get/list/update remains the ordinary Cards surface. Do not add a second Experiment registry API. Comparison is `search_runs` plus projected parameters/metric summaries; callers compare selected rows without a new opaque `compare` service. Model/Data read/download operations remain their existing Cards operations.

Shared public result shapes:

- `RunSummary`: `run_id`, exact `experiment_ref`, `run_name?`, `parent_run_id?`, `status`, server `started_at`, nullable `ended_at`, `description?`, `labels`, `parameters`, `metrics: list<MetricSummary>`, `source?`, `recording`.
- `RunRecord`: summary plus `cards: list<RunCardAssociation>`, `hardware: HardwareRecording`, `table_outputs: list<RunTableOutput>`. Metric/hardware histories and output rows/files use separate bounded queries.
- `RunTableOutput`: logical name, resolved table_uid/table_name and expected_rows (null while running, accepted nonnegative total at close).
- `RunCardAssociation`: exact `card`, `role`, nullable `context`. Associations are deduplicated by those values.
- `RunArtifact`: logical `path`, exact Artifact `card`, server `recorded_at`, `current: bool`. Resolve its file inventory through existing paged Cards artifact reads, without embedding an unbounded manifest here. It references stored bytes rather than embedding them.
- `MetricPoint`: `name`, finite `value`, `step`, `timestamp`, server `recorded_at`. Run identity comes from its owning read; no per-observation Model/Data fields.
- `MetricSummary`: the same shape as the latest MetricPoint for its Run/name series. History remains retrievable separately.
- `Page<T>`: `items`, `next_cursor?`, `recording`. `recording` describes completeness of the selected tracking source, independently of whether another result page exists. Cursors preserve query and ordering.
- `PageRequest`: optional `cursor`, `limit` (default 50, maximum 200 proposed, matching existing bounded surfaces).
- `RunQuery`: optional Experiment selector and Run IDs; status set; exact Model/Data association filters with optional role/context; label equality map; parameter equality map; metric predicates; exact source repository/commit filters; `parent_run_id`; independent optional Run start/end and metric observation bounds; `include_pending=True`; sort; cursor/limit. Bound semantics are defined below.
- `MetricPredicate`: metric `name`, comparison `eq | ne | lt | le | gt | ge` and finite value. It compares the latest value in the requested observation interval, or lifetime latest when omitted. Dataset/Model filters apply to Run associations separately.
- Query fields combine with AND. The Experiment selector is name or exact Experiment ref, resolved once for the request/cursor. Source commit requires repository. Missing metrics never satisfy a comparison, including `ne`; ambiguous natural language stays with the agent, not a new server query language.
- Sort: latest finished first by default (server `ended_at` descending, then RunId); explicit `started_at asc|desc`, `ended_at asc|desc`, or a metric sort with name and direction. Null/missing sort values come last; RunId is the stable tie-breaker. Default statuses include running and terminal Runs, and default recording eligibility includes pending records for live tracking. A latest-completed agent lookup explicitly requests terminal status and include_pending=False. “Best” is an explicit metric sort, never inferred direction.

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

## Composable read contract

Extend existing RunQuery, rather than adding per-screen endpoints or a new DSL.
Keep current Experiment selector, status, labels, parameter equality, Card
association filters, source, parent, include_pending, sort, cursor and limit.
Add optional run_ids for selected-Run reads and these independent UTC bounds:

```text
started_from?, started_before?
ended_from?, ended_before?
metric_observed_from?, metric_observed_before?
```

All lower bounds are inclusive; all upper bounds exclusive. A supplied pair
requires lower < upper; either endpoint can stand alone. Omission contributes no
predicate. Null ended_at never satisfies an end-time predicate. Filters combine
with AND, while values within status/run_ids sets are alternatives. Empty sets
mean no restriction, matching existing status semantics.

Run bounds select trials. Metric-observed bounds select observations contributing
to metric predicates, metric sorting and metric summaries; latest then means
latest within that explicit observation interval. With no metric-observed bounds,
latest is lifetime latest. If an observation interval is supplied, it also limits
the metric summaries returned in RunSummary; it never changes recording
completeness. RunRecord/get_run without such a query retains lifetime summaries.
MetricPredicate and RunSort::Metric now carry name/value/comparison/direction,
not Model/Data selectors. Existing Model/Data association filters remain.

MetricHistoryQuery gains optional observed_from/observed_before and explicit
order/direction: recorded (default ASC), step or observed_at. Tie-breakers are
sequence/ordinal for recorded; step, observed_at, sequence, ordinal for step;
observed_at, sequence, ordinal for time. These orders support the existing
chart/table views through server ordering rather than fetching all pages to sort.
Existing limits and bounded continuation remain; partial loaded curves report
loaded ranges and do not imply complete lifetime history.

Default Run sort stays ended_at DESC NULLS LAST, then run_id ASC, preserving the
approved API. Overview requests started_at DESC explicitly. A metric sort uses
an explicit direction; missing values sort last, and run_id breaks ties. A metric
predicate never matches a missing value, including ne. Top-N with only a metric
sort can include missing values last if fewer N recorded values exist; require a
metric predicate when requesting only Runs with values. No best direction is
inferred from the metric name.

Resolve a name-only Experiment to latest Active once, preserving current registry
policy. Cursors bind exact Experiment UID, all filters/bounds, sort and last key.
Keep keyset paging and exact timestamp values; remove the existing timestamp-to-
Float64 sort/cursor conversion. Timestamp cursor values use exact UTC instants,
metric cursor values finite Float64, with an explicit null case. Continuations
are not snapshot-isolated across changing live data; no new snapshot guarantee.

The UI reuses Observe/Verify's shared range controls and URL-state pattern.
Recommended Experiment browsing preset is last 7 days, a presentation default
users can change. Resolve the relative preset to absolute bounds on the first
request and preserve them across pages. Browse passes started bounds. A chart
passes observation bounds only when its user selects/zooms an observation
interval; never silently apply the browse interval to lifetime curves or latest
values. Live refresh starts a new query with updated absolute bounds and resets
pagination. Exact selected Runs stay addressable independently of browse dates.
No required range or implicit seven-day filter is added to backend/SDK/direct SQL.

## Rust and TypeScript projections

Locked ownership: `wyrd-client` is the shared Rust client logic owner, re-exported through the Rust SDK. Python wraps it with PyO3 and TypeScript wraps it through the existing napi native bridge. Lifecycle, record validation, batching, retries, hardware sampling and transport live in the shared client; durable state and authorization remain server-owned. Wrapper-specific work is language input conversion, exceptions/results, context/callback management and Python framework adapters. Neither wrapper implements a second tracking client.

The maintainer agreed these shared interfaces, including the `start_run` naming family, typed/dictionary inputs and wrapper ownership. Rust start configuration uses the builder below. These are design contracts, not implemented exports.

Rust (normal successful path; application error handling must also end failed):

```rust
let experiments = client.experiments();
let options = StartRun::builder("churn-training")
    .run_name("depth-3-seed-42")
    .record_hardware(true)
    .build()?;
let run = experiments.start_run(options).await?;

run.log_parameters(&[
    Parameter::new("max_depth", 3_i64)?,
    Parameter::new("learning_rate", 0.05_f64)?,
    Parameter::new("seed", 42_i64)?,
])?;

for step in 1_i64..=50 {
    // auc and loss come from this iteration of the caller's training code.
    run.log_metrics(&[
        Metric::new("auc", auc)?.with_step(step)?,
        Metric::new("log_loss", loss)?.with_step(step)?,
    ])?;
}
run.log_artifact("reports/evaluation.html", Default::default()).await?;
let summary = run.end(RunStatus::Finished).await?;
```

Locked Rust start configuration (explicitly approved by the maintainer): `StartRun::builder(experiment)` requires the Experiment selector; consuming builder setters supply optional configuration; `build()` validates and returns `Result<StartRun, WyrdError>`. No mutable public-field setup is required. Omitted `run_name` stays absent and `record_hardware` defaults to false. Building is local; starting resolves the Experiment and opens the Run through IO.

Rust's enqueue-only methods are synchronous and fallible; start, publication/declaration, end and reads await IO. Typed constructors and setters validate values using the shared contract. Calls borrow record slices; enqueued data has the ownership required by the bounded background writer. Drop never blocks or creates a Tokio runtime. Applications must explicitly await end on success and failure; this snippet shows the successful path, not a complete cleanup policy. There is no Rust `log_model` helper.

TypeScript (assumes a configured existing client):

```typescript
await client.experiments.withRun(
  { experiment: "churn-training", runName: "depth-3-seed-42", recordHardware: true },
  async (run) => {
    run.logParameters([
      new Parameter("max_depth", 3),
      new Parameter("learning_rate", 0.05),
      new Parameter("seed", 42),
    ]);
    run.logMetrics([
      new Metric("auc", 0.91, { step: 1 }),
      new Metric("log_loss", 0.28, { step: 1 }),
    ]);
    // Equivalent object inputs use the same Rust validation/recording path.
    run.logParameter({ name: "optimizer", value: "adam" });
    run.logMetrics({ auc: 0.93, log_loss: 0.24 }, { step: 2 });
    await run.logArtifact("reports/evaluation.html");
  },
);
```

TypeScript `Metric` and `Parameter` are thin public value wrappers, with structurally typed input objects also accepted. Their native conversion produces the same shared Rust records. `startRun(options)` returns an explicit handle; `withRun` returns the callback's value, ends finished on success and failed on rejection, and preserves callback and cleanup errors (AggregateError when both fail). Start/other IO return Promise; buffered log calls validate/enqueue synchronously. There is no TypeScript `logModel` helper.

Python uses its existing shared-client runtime bridge, without an ad hoc runtime or Python tracking engine. `timestamp` is a timezone-aware datetime in Python, DateTime<Utc> in Rust, and RFC3339 string in TypeScript. Wire field names stay snake_case; TypeScript methods/options use camelCase. Full-width signed integers use bigint rather than losing precision. No examples here have been compiled or executed against tracking exports.

## HTTP, MCP and agent surfaces

The maintainer requires entity-owned Artifact tools, including artifacts.open and explicit list/download/consume behavior. [Agent tools and tracking storage](agent-evidence-tools.md) defines the current proposed journey and Bifrost schemas. Tracking facts/history belong in Bifrost; registration remains PostgreSQL. The maintainer revised log_table to warehouse-native publication; actual files remain Artifact publication. See the table-publication design above.

These are proposed public operations, not a second implementation. Existing Card and artifact upload/download endpoints remain canonical. Local file/figure/table helpers prepare and declare through those existing endpoints; servers do not receive a client filesystem path.

| HTTP operation | Contract |
|---|---|
| `POST /v1/experiments/runs` | `StartRunRequest` (start options except client/local sampler flag; includes an idempotency key) → accepted `RunSummary` |
| `POST /v1/experiments/runs/{run_id}/resume` | no replacement metadata → active `RunSummary`; checks owning Experiment write access and refuses a terminal Run; repeated resume is safe and does not acquire/revoke a lease |
| `POST /v1/experiments/runs/{run_id}/records` | one typed batch of metrics, parameters, labels/description changes and Card/output associations, with request idempotency key → accepted recording result |
| `POST /v1/experiments/runs/{run_id}/end` | terminal status and ordinary retry identity → `RunSummary` |
| `GET /v1/experiments/runs/{run_id}` | `RunRecord` |
| `POST /v1/experiments/runs/search` | `RunQuery` → `Page<RunSummary>`; semantically read-only |
| `GET /v1/experiments/runs/{run_id}/metrics/{name}` | optional observation bounds/order/direction and paging → `Page<MetricPoint>`; metric name URL-encoded |
| `GET /v1/experiments/runs/{run_id}/artifacts` | logical path/history/paging → `Page<RunArtifact>` |

Recording batches use the typed metrics, parameters, metadata and exact associations
from the spec. Ordinary retries preserve accepted content and do not duplicate
history; a reused request identity with changed content conflicts. Internal ordering
and completeness fields are nonnegative Int64. End drains and closes the Run;
recording=pending|complete describes eventual visibility. There is no required public
through_sequence argument, u64 receipt or distributed-writer coordination protocol.

Proposed authorization reuses `card:read` on the owning exact Experiment for tracking reads and `card:write` for tracking mutations. Auto-creation also needs ordinary Card declaration authority. Linking or reading another Card/Artifact checks its own `card:read`; publishing checks existing declaration/upload permissions. Neither the experiment relationship nor a tool grant implies those permissions. Hosted calls additionally require ordinary `tool:invoke` for the selected name. Writes remain explicitly scoped, with tenant isolation and non-blocking permission audit at the existing commit boundaries.

Read MCP/host tools: `experiments.get_run`, `experiments.search_runs`, `experiments.get_metric_history`, `experiments.list_artifacts`. Reuse Cards tools for Experiment definitions and the shared Artifact/media inspection path for selected output content. Write MCP operations: `experiments.start`, `experiments.resume`, `experiments.record`, `experiments.end`, with explicit write scopes. Writer draining is private and automatic; no public SDK/MCP flush operation is proposed.

CLI: `wyrd experiment start`, `resume`, `record`, `end`, `get`, `list`, `metrics`, `artifacts`. Each write accepts the same typed request document; reads expose the same pagination and machine-readable results. Convenience local upload uses existing `wyrd artifact upload`. CLI automation carries an explicit RunId; it does not depend on an ambient global experiment.

Public errors retain existing Card/transport/auth errors where those already describe the failure. Proposed additional stable experiment errors are:

| Code | HTTP | Meaning and next action |
|---|---|---|
| `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` | 404 | Unknown or unreadable Run; check the identity and caller access. |
| `WYRD_EXPERIMENT_422_INVALID_INPUT` | 422 | A tracking value, path, query, source or completion boundary violates the published contract; correct the named field. |
| `WYRD_EXPERIMENT_409_PARAMETER_CONFLICT` | 409 | A parameter already has a different value; use another Run for changed hyperparameters. |
| `WYRD_EXPERIMENT_409_RUN_CLOSED` | 409 | A write targets a terminal Run; start another Run. |
| `WYRD_EXPERIMENT_409_STATUS_CONFLICT` | 409 | End replays a different terminal status; inspect the recorded Run. |
| `WYRD_EXPERIMENT_409_REQUEST_CONFLICT` | 409 | A request idempotency key was reused with changed content; retry the original request or make a new operation. |

Overload, authentication, authorization, upload/declaration, IO and delivery failures retain their existing owner catalog codes. Unauthorized reads cannot disclose another tenant's Run existence. No per-SDK private error taxonomy.

## Generic external MCP integration

Use registered external Streamable HTTP MCPs, through operator startup or runtime
Mcp Cards and Agent tool_sources. The official SDK owns standard protocol and
authorization. Existing secure credential owners and operator network policy apply.
MLflow is an example, not a dedicated connector or automatic history import. Raw API
mapping is excluded. [Remaining mechanics](remaining-mechanics.md) records the
settled contract; actual content joins the shared bounded inspection path.

## Grounding

- [Wyrd Card contracts](../../../../architecture/wyrd-design.md#per-kind-specs), [recording authority](../../../../architecture/wyrd-design.md#recording-and-eventual-consistency), and [current Run owner](../../../../crates/shared/wyrd-client/src/observe/mod.rs) govern identity, ownership and asynchronous recording. Existing Run construction is local and has no server Run resource; tracking start adds an explicit tracking workflow rather than silently changing ordinary Run construction.
- [Existing Card declaration](../../../../sdks/wyrd-sdk-python/src/state/mod.rs:1994) and [shared Cards owner](../../../../crates/shared/wyrd-client/src/cards/handle.rs) already own model/data serialization and durable declaration.
- [MLflow fluent API](https://mlflow.org/docs/latest/api_reference/python_api/mlflow.html) supplies precedent for managed Runs, metrics/parameters, nested Runs, tables/figures and resume. Its global active-run behavior and file-only log_table behavior are not adopted by the revised warehouse-native table design.
- [MLflow system metrics](https://mlflow.org/docs/latest/ml/tracking/system-metrics/) supplies precedent for an optional per-run producer hardware sampler.

Additional grounding for this revision: [MLflow Experiment/Run concepts](https://mlflow.org/docs/latest/tracking/) and [step metrics](https://mlflow.org/docs/latest/api_reference/python_api/mlflow.html). [OpsML hardware samplers](/home/thorrester/Documents/GitHub/opsml/crates/opsml_types/src/cards/experiment.rs:335) and [background recording](/home/thorrester/Documents/GitHub/opsml/crates/opsml_experiment/src/hardware_queue.rs:28) were inspected; no sampler experiments were executed.

## Lifecycle revision authority

The maintainer approved the simple status/single-writer revision recorded in
[remaining mechanics](remaining-mechanics.md#1-approved-simple-run-lifecycle).
Public writer-coordination and multi-writer admission mechanics are outside scope.
The updated [storage design](experiment-storage.md) owns proposed schemas,
layouts and direct-SQL journeys. This interface and the [Python example](python-run-example.md)
are revised handoffs for their consumers. Revision 7 remains approved; the metric
identity, five-table schema and optional read inputs are recorded in draft revision 8
for explicit approval before implementation. No compatibility fields or aliases are proposed.
