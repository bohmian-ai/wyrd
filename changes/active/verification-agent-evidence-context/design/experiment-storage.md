# Experiment tracking tables

Status: four-table Bifrost design, concrete field schemas/nullability and Artifact tool workflow approved and locked by the maintainer. The existing bifrost.storage.objects authority is retained unchanged. The approved single-writer lifecycle and nonnegative Int64 internal ranges apply; physical tuning remains implementation-owned.

The maintainer's 2026-11-21 TASK-003 remediation approval is recorded in spec
revision 7: retain `wyrd.experiment_runs` for write coordination, read/search all
recorded results through Bifrost, and carry terminal expected counts in the Run
revision. This is a subsequent approved correction, not part of the original
four-table approval history. The spec is the behavioral authority.

## Complete new logical table inventory

Exactly four new logical analytical tables are proposed for this change:

1. bifrost.experiments.runs
2. bifrost.experiments.parameters
3. bifrost.experiments.metrics
4. bifrost.experiments.associations

They are shared tenant-local built-ins, not a physical table per Experiment or Run. Tenant provisioning/startup ensures their definitions through the existing canonical built-in inventory. Runtime tracking records are admitted through Scribe and queried through Oracle; registration remains with existing PostgreSQL registry/control-plane owners. Do not put analytical payload/history tables in PostgreSQL. Bifrost's existing catalog/coordination PostgreSQL tables remain infrastructure, not additional experiment history tables.

## Common managed fields

All four inherit Bifrost's canonical managed columns once: workload_card_uid, subject_card_uid, run_id, sub_principal_id, act_principal_id, wyrd_request_id, wyrd_ingested_at. Tracking rows require an accepted run_id even though that managed field is nullable for other Bifrost uses. Workload UID remains Service-only; never substitute Experiment UID into it. Domain experiment_card_uid is separate. Shared system dimensions follow the canonical Bifrost schema owner where applicable, rather than hand-defining a second identity block.

Managed values are server-stamped; there is no caller-authored tenant_id column. Table/catalog isolation follows current Bifrost architecture. Card UID columns identify exact registered versions; registry relationships supply names/versions without duplicating Card specs in every record. Identifiers use canonical ID encodings, instants zoned UTC timestamps, integer sequence/step fields validated for the shared storage range, and open caller collections use Variant. The physical type declaration belongs to the canonical schema owner, not this prose.

## bifrost.experiments.runs

Purpose: append-only Run lifecycle and metadata revisions; latest accepted run_sequence yields its current recorded state.

| Domain column | Meaning |
|---|---|
| experiment_card_uid | Exact owning Experiment version |
| run_sequence | Accepted Run operation sequence |
| run_name? | Display/search name |
| parent_run_id? | Optional parent trial Run |
| status | running, finished, failed, killed |
| started_at | Server-owned Run start instant |
| ended_at? | Server-owned terminal instant |
| description? | Current description in this revision |
| labels | Current labels in this revision, as Variant |
| source_repository_uid? | Exact producing Repository Card |
| source_commit? | Producing code commit |
| source_uri? | Notebook/job/source location; no implicit fetch |
| source_dirty? | Whether producing checkout was dirty |
| hardware_enabled | Whether hardware recording was enabled |
| hardware_limitations | Typed producer/measurement/reason/time limitations |
| closed_sequence? | Terminal recording boundary |
| expected_parameter_count? | Terminal expected distinct immutable parameter names |
| expected_metric_rows? | Terminal expected metric observation rows, including repeated/hardware samples |
| expected_association_rows? | Terminal expected accepted association rows, including historical outputs |

Registration and operational admission are not implemented by mutating this analytical table. No labels/description history is copied into another new table. Run read/search assembles this state with parameter, metric and association projections.

The three expected totals are nullable Int64, null while running and all present
and nonnegative when terminal. They come from the accepted terminal coordination
snapshot and are unchanged on same-status end replay. Bifrost checks visible
history through `closed_sequence` against them before classifying a Run complete.
Its query path owns discovery, filters, completeness exclusion, order and paging;
the PostgreSQL tracking row supplies none of those read results. Card registry
lookups remain PostgreSQL operations. This built-in change uses the existing
creation-only warehouse rebuild policy, without migration/backfill/aliases.

## bifrost.experiments.parameters

Purpose: named, immutable actual settings of a Run.

| Domain column | Meaning |
|---|---|
| experiment_card_uid | Exact owning Experiment version |
| run_sequence | Accepted operation containing this value |
| name | Parameter name |
| value | Existing ParameterValue, stored as Variant preserving scalar/JSON types |

Logical identity is Run plus parameter name. Same-value retry is accepted; different-value conflict is refused at authoritative admission. Bifrost stores accepted facts, not a SQL unique constraint or an eventually consistent conflict detector. No separate hyperparameter table or one column per user parameter.

## bifrost.experiments.metrics

Purpose: user metric observations and producer hardware measurements, in one history store.

| Domain column | Meaning |
|---|---|
| experiment_card_uid | Exact owning Experiment version |
| run_sequence | Accepted recording operation |
| record_ordinal | Stable metric position within that operation |
| name | Metric name; reserved system namespace for hardware |
| value | Finite Float64 observation |
| step | Nonnegative Int64 training/evaluation step |
| observed_at | Producer observation instant |
| model_card_uid? | Optional exact Model measurement context |
| data_card_uid? | Optional exact Data measurement context |
| producer_id? | Producer/sampler identity, required for hardware |
| unit? | Explicit unit for hardware, such as percent/bytes |
| scope? | Explicit hardware scope: host, process, interface or core |
| sample_interval_ms? | Positive elapsed sampling interval where a delta needs one |
| resource_key? | Core/interface identity where multiple resources share a metric name |

The approved sample_interval_ms and resource_key fields make the required I/O/per-core/interface meanings explicit. Series identity includes metric name, Model/Data context and relevant producer/scope/resource/unit dimensions. In particular, do not collapse different CPU cores or interfaces into one series. Missing baselines are unavailable, never zero. Sampler enabled state and limitations are recorded through the approved hardware_enabled and hardware_limitations fields on Run revisions, without a fifth table.

Latest metric summaries are read projections; plots use bounded history. This does not mirror observations into bifrost.metrics.points/series. Existing general telemetry remains separate; experiment metric history has typed training steps and exact evaluation contexts. Retry identity is Run/sequence/ordinal, while legitimate repeated observations remain distinct.

## bifrost.experiments.associations

Purpose: Run input/output Card relationships and named Artifact output history.

| Domain column | Meaning |
|---|---|
| experiment_card_uid | Exact owning Experiment version |
| run_sequence | Accepted association operation |
| record_ordinal | Stable association position within that operation |
| card_uid | Exact associated Card version |
| card_kind | Associated Card kind |
| role | input or output |
| context? | Purpose such as training/evaluation/candidate |
| logical_path? | Run-relative path for named Artifact output |

Examples: training Data input, evaluation Data input, trained Model output, plots/roc.png Artifact output, tables/predictions.json Artifact output. Reusing a logical output path with changed content retains earlier exact associations. Its current selection is derived by accepted sequence/ordinal. Associations reference ordinary registry inventory/storage rather than duplicate manifests or bytes.

## Existing tables/storage reused; no additional history tables

- Existing Card registration, version identity and declared manifests remain with their PostgreSQL owners. bifrost.storage.objects remains the durable completed-object inventory; Card reads/listing/downloads serve completed declared files from the PostgreSQL manifest under the existing authority. There is no second Experiment registry and no proposed new generic Artifact index.
- Existing Bifrost catalog/coordination infrastructure remains PostgreSQL-backed under its current authority. Run registration holds the simple lifecycle metadata. Ordinary validation/retry handling remains with its existing owner; no separate admission ledger, fifth history table or duplicate analytical payload is approved.
- Original plots, CSV/JSON tables, documents and derived previews stay in ordinary Artifact object storage. log_table produces an Artifact; it does not create a Bifrost table per logged dataframe.
- Compaction history/continuation reuses existing Agent journal/session/capture owners. No separate compaction table is currently proposed.
- MLflow reads do not automatically import their Experiment/Run histories into new local tables; selected consumed files use existing retention/capture owners. Connection/auth schema remains separate work.

## Correctness and verification still required

The supported single writer validates parameters, preserves ordinary retries and refuses closed-Run writes; asynchronous Bifrost visibility is not a concurrency-control mechanism. Reads report pending/complete under the agreed recording boundary. Internal ordering/completeness sequences use nonnegative Int64. Physical partition/sort/Bloom defaults are owned by the Bifrost layout and need workload measurements; no unverified layout performance is claimed. These tables are design artifacts, not migrations or implemented schemas.

## Concrete proposed field types and nullability

The maintainer approved and locked the following field names, Arrow types and nullability alongside the four-table set/responsibilities. These are design contracts, not generated contracts or migrated tables. All identity strings use their existing domain-ID validation. `?` means nullable. Sequences use nonnegative Int64-compatible storage; no public u64 receipt/end protocol is required. Zero is allowed for the initial state/empty completion boundary; steps are nonnegative, ordinals zero-based. All user metric values must be finite.

```text
# Shared system dimensions, supplied through the existing owner
service_name: Utf8?
service_version: Utf8?
deployment_environment: Utf8?
subject_kind: Utf8?
subject_name: Utf8?
subject_version: Utf8?

# Canonical managed columns, physically appended once to each table
workload_card_uid: Utf8?
subject_card_uid: Utf8?
run_id: Utf8?                  # Required by experiment admission, shared field stays nullable
sub_principal_id: Utf8
act_principal_id: Utf8
wyrd_request_id: Utf8
wyrd_ingested_at: Timestamp(us, UTC)
```

```text
bifrost.experiments.runs
  experiment_card_uid: Utf8
  run_sequence: Int64
  run_name: Utf8?
  parent_run_id: Utf8?
  status: Utf8
  started_at: Timestamp(us, UTC)
  ended_at: Timestamp(us, UTC)?
  closed_sequence: Int64?
  expected_parameter_count: Int64?
  expected_metric_rows: Int64?
  expected_association_rows: Int64?
  description: Utf8?
  labels: Variant
  source_repository_uid: Utf8?
  source_commit: Utf8?
  source_uri: Utf8?
  source_dirty: Boolean?
  hardware_enabled: Boolean
  hardware_limitations: List<Struct<producer_id: Utf8?, measurement: Utf8, reason: Utf8, observed_at: Timestamp(us, UTC)>>
  + shared system dimensions and managed columns

bifrost.experiments.parameters
  experiment_card_uid: Utf8
  run_sequence: Int64
  name: Utf8
  value: Variant
  + shared system dimensions and managed columns

bifrost.experiments.metrics
  experiment_card_uid: Utf8
  run_sequence: Int64
  record_ordinal: Int64
  name: Utf8
  value: Float64
  step: Int64
  observed_at: Timestamp(us, UTC)
  model_card_uid: Utf8?
  data_card_uid: Utf8?
  producer_id: Utf8?
  unit: Utf8?
  scope: Utf8?
  sample_interval_ms: Int64?
  resource_key: Utf8?
  + shared system dimensions and managed columns

bifrost.experiments.associations
  experiment_card_uid: Utf8
  run_sequence: Int64
  record_ordinal: Int64
  card_uid: Utf8
  card_kind: Utf8
  role: Utf8
  context: Utf8?
  logical_path: Utf8?
  + shared system dimensions and managed columns
```

The two approved hardware state columns on runs carry the enabled/limitation Run projection without a fifth table. `hardware_limitations` is a typed List/Struct carrying producer, unavailable measurement/reason and observation time; empty means none recorded. Change that state only when configuration/limitations change, not per hardware sample. The public tracking contract must project this approved closed type. `labels` defaults to an empty object. Parameter JSON null is a value inside Variant rather than an absent row/value. Do not serialize Variant as an opaque JSON string. For hardware I/O/CPU series producer/scope/unit and applicable interval/resource dimensions become required by validation, although the physical columns remain nullable for ordinary user metrics.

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

origin is card_file, file_upload or card_envelope; state is completed or deleted. subject_card_uid binds Card objects and relative_path names their file; storage_path identifies the object. The table is append-only; a Card deletion dominates its completion rows. PostgreSQL upload sessions/manifests coordinate registration and Card serving; the Bifrost row is the durable completed-object fact. Completion waits for its own inventory-row admission; admission and query visibility remain distinct. The present change neither duplicates nor replaces this table.

Authority: architecture/bifrost-design.md completed-object inventory and architecture/wyrd-design.md Heavy artifacts. Verified by reading those owners and existing ObjectsTable/managed-column definitions; no runtime test or schema migration performed.
