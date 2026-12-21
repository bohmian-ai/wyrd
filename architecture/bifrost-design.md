# Bifrost Design

**Version:** v1

> [!IMPORTANT]
> **Active Redesign Notice (`bifrost-vortex-nextgen-olap`):** Bifrost's
> internal architecture — including `BulkIngest` layout/sorting/publication,
> Oracle caching/execution, Forge compaction/retention, and resource sizing —
> is **actively open for redesign** during the
> `changes/active/bifrost-vortex-nextgen-olap/` work. Do **not** reject
> architectural proposals, trade-offs, or implementations solely because they
> contradict current prose in this document; revise this document to match the
> chosen design once settled. Non-negotiable invariants that remain locked are
> tenant isolation, durability/fenced publication, Vortex-only storage, and
> Wyrd doctrine in `architecture/wyrd-design.md`.

Bifrost is Wyrd's high-throughput distributed OLAP warehouse. It is both the
public analytical surface and the storage substrate Vala uses for Wyrd
observations. This document is the authority for Bifrost internals: physical
table identity, Scribe ingestion, Oracle query execution, Forge maintenance,
resource ownership, durability, recovery, and public analytical behavior.

`architecture/wyrd-design.md` remains authority for Wyrd doctrine, Cards, and
cross-service contracts. Bifrost is infrastructure, never a Card kind. Decision
history lives in git; this document states one architecture.

## Persisted data format

Vortex is Bifrost's only persisted data-file format. Scribe stages and
publishes Vortex data, BulkIngest writes Vortex data, Forge promotes or
rewrites Vortex data, and Oracle reads Vortex data under the pinned Iceberg
cut. Iceberg v3 remains the metadata and publication authority. Supported
older Vortex editions remain readable. A deployment must use a Vortex
warehouse. Converting an existing Parquet warehouse requires a separate
migration decision before deployment.

Tenant and schema identity, Variant semantics, declared pruning, resource
bounds, durability and fenced publication apply to every edition. The caller
has no storage-format selector.

## System boundary

`wyrd-server` is the only network-serving surface. It owns listeners, TLS,
authentication, authorization, request limits, boot readiness, and server
lifecycle for Bifrost HTTP, gRPC, and MCP operations. Production and the test
harness start the same complete graph through one `AppState::start`; the
resulting state is immutable. Each engine owns its caches and refresh tasks
and returns them as startup workers that the one server supervisor runs: Bifrost
owns the only Scribe outbox, and Verification owns its hosted blocks, queued
submission outbox, and Operator keys. Shutdown stops transports and new claims,
then drains the gateway, MCP, and verification (runner, then the Monty pool is
closed and its workers reaped), the Scribe outbox, Bifrost, the verifier
submission outbox, and telemetry, in that order, under one deadline. Vala owns
the Bifrost engine and its three cohesive subsystems:

- **Scribe** owns pod-local ingestion, WAL durability, active and immutable
  rows, durable local staging, hot-object publication, and bounded live-tail
  service behavior.
- **Oracle** owns pinned published query cuts, admission, interactive and distributed
  execution, live Scribe routing, terminal-safe streaming, and read-audit
  acceptance.
- **Forge** owns Scribe-hot promotion, Iceberg maintenance scheduling,
  resource and lease fencing, compaction publication, reconciliation,
  retention, and garbage collection.

Apache Iceberg-managed Vortex in object storage is the analytical system of
record. Each node reaches it through one `object_store` client for the
configured backend behind one node-wide request limit; Scribe, Oracle, Forge,
and the Iceberg catalog all use it, and timeouts and retries are the cloud
client's own. `wyrd-storage` keeps its separate client for card and artifact
storage. Postgres is the tenant-isolated catalog and durable control plane.
DataFusion is the vectorized execution engine. Managed compaction and Iceberg
components perform bounded computation behind Vala-owned contracts; they do not
authenticate callers, serve the network, own tenant authority, or commit
durable Wyrd state independently.

Each role on a pod renews its own `vala.cluster_nodes` heartbeat, and one
process-wide membership poller reads the live set for every role. Internal
Scribe writes route to a peer by its Scribe capability alone, so a pod without
Oracle still reaches Scribe. At the entrance, Gate admits only a verified
principal, OTLP authenticates its API key before decoding a body, and every
Bifrost SQL path uses the repository tenant capability, except the existing
`OracleTableCuts` single-statement owner documented in the security posture.
That exception retains verified tenant-local RLS and avoids extra transaction
round trips; it permits no arbitrary bare-pool workflow.

## Table and row identity

Every Bifrost table has eight server-owned managed columns: nullable
workload_card_uid (Service only), subject_card_uid and run_id; required
sub_principal_id, act_principal_id, wyrd_request_id, wyrd_ingested_at and
wyrd_row_id (`FixedSizeBinary(16)`, UUIDv7, monotonic within a batch).
The request ID is the existing request/batch-fence correlator. The ingestion
instant is taken once at admission from the PostgreSQL-anchored clock and
retained across retry. `wyrd_row_id` is stamped per row at Scribe admission so
every stored row has a unique address for keyset pagination and single-row
inspection, and is excluded from logical batch identity on retry. Callers never
supply managed identity as user fields.

The eleven system tables (spans, logs, metric points, metric series, gateway
calls, drift observations, verification results, execution inputs, drift
result features, storage objects and audit) additionally share six nullable Utf8 dimensions:
service_name, service_version, deployment_environment, subject_kind,
subject_name and subject_version. Registered UIDs determine identity labels;
accepted workload context determines environment. Existing signal columns occur
once. Dynamic tables keep the eight universal fields without these mandatory
dimensions; audit targets remain separate from observation subjects.
`bifrost.rum.events` carries the same six dimensions, with `workload_card_uid`
and `subject_card_uid` the exact Service version a browser batch's release
names, so the browser events join that version's Service population; the
server's RUM component owns it ([Browser RUM](wyrd-design.md#browser-rum)).

All eight use environment ASC NULLS FIRST, Service name ASC NULLS FIRST,
Service version ASC NULLS FIRST and their existing time axis DESC NULLS LAST.
Time-only partitions remain hourly for telemetry/gateway and daily for
verification/drift. Creation defaults combine service_name, subject_name,
workload_card_uid, subject_card_uid and run_id Blooms with signal-specific lookup
keys; audit retains its accountability defaults. `bifrost.metrics.points`
adds `metric_name` and `series_id`; `bifrost.metrics.series` adds `series_id`
and `metric_name`. Ten result Blooms include
result_id, execution_id, verifier_card_uid, binding_id and group_id. These are
complete replaceable creation defaults, never a hidden validation floor.
No environment/kind/version Bloom or identity partition is implied. The exact
ledger is in the approved service-identity-and-telemetry storage supplement;
normal describe exposes the resolved immutable definition. Preserve existing
encoding/FPP, tenant overrides, table_version and retained-file semantics.

The column names, types, stable ids, and order are declared once, in
`bifrost_storage::tables::managed_columns::MANAGED_COLUMNS`; every physical
schema and every reserved-name check derives from that declaration.
`wyrd_ingested_at` comes from the database clock, so it is comparable across
replicas to within one anchor's monotonic drift, but it is the admission instant, not a commit order, and is not an
incremental-read checkpoint.

Every table has exactly one time column: a non-null zoned `Timestamp`
(`TIMESTAMP_LTZ`, one UTC instant) in microseconds or nanoseconds. Any
column may hold a `TIMESTAMP_NTZ`, `TIMESTAMP_LTZ`, or `TIMESTAMP_TZ` value,
but a naive `TIMESTAMP_NTZ` column names no instant, so registration refuses
it as the time column rather than guess its zone. A registration declares
it as `time_column` on its physical layout, and omitting it selects
`wyrd_ingested_at`. The time column alone drives the hour or day partition
transform, the descending time key (after shared context on attributable built-ins), hot and published time
bounds, and `COUNT(*)`. Built-in tables declare their own: OTLP spans
`start_time_unix_nano`, OTLP logs and metrics `time_unix_nano`, gateway and
agent traces `started_at`, Drift observations and
`bifrost.system.audit_log` `created_at`, and `bifrost.verification.results`
`ended_at`. Every caller-supplied `wyrd_*` column is reserved and refused.

A physical layout is that required UTC hour or day time partition plus at most
two declared extra dimensions, each an Iceberg `identity`, `bucket`, or
`truncate` transform of an eligible scalar column, and bounded scalar sort and
Bloom declarations; one validator in `catalog::layout` resolves every
declaration and refuses anything else with no registration residue. A row's
physical partition is its complete typed tuple — partition spec id, time
partition, then each extra value — and a null value is a distinct partition,
never an alias of a literal, another type, or another spec. Every storage tier
keys rows by that tuple: seal keys, WAL records, staged-run footers, promotion
records, and `vala.file_list.partition_dimensions`, which records it beside
independent time bounds.

### Table versions and publication

One positive integer `table_version` identifies the complete immutable
definition of a tenant-bound physical table: columns, names, types,
nullability, field IDs, time column, partition specification, sort order,
Bloom declaration and every writer/layout setting. It is scoped to the
existing immutable table identity, not a reusable table name. Creation starts
at 1; one effective definition edit increments it once. Invalid/no-op edits
consume no committed version. Data, snapshot and housekeeping commits preserve
it. There is no parallel configuration counter, composite layout revision,
accepted-recipe JSON or definition fingerprint standing in for this version.
Native Iceberg schema/spec/order IDs remain physical descriptors, not Bifrost
definition versions.

A built-in's schema is creation-only. Tenant provisioning and server startup
create a missing built-in from its current definition and refuse, aborting
boot, one whose stored definition differs; a definition edit never adds,
renames, or retypes a built-in column, though its layout may change. A
warehouse whose built-in predates a changed built-in schema is therefore
rebuilt: there is no built-in schema migration, backfill, or alias. Snapshot IDs and Scribe publication progress describe
visibility and do not select the definition of accepted data.

The domain is `1..=9223372036854775807`, represented by Rust `i64`, SQL
`BIGINT` with positivity enforced, protobuf `int64` and eight-byte persisted
version values. JSON always uses canonical unsigned decimal strings, including
`"1"`; TypeScript SDKs use `bigint` and convert directly to/from those strings.
Python retains exact integers. Never convert through JavaScript `number`.
Refuse zero, negative/out-of-range values, JSON numbers, signs, leading zeros,
whitespace, fractional and exponent forms. At the maximum, an effective edit
fails with a typed version-exhaustion conflict without wrapping or mutation.
Public responses use `table_version`; PATCH uses `expected_table_version`.
Old spellings are not accepted aliases.

The Iceberg property `wyrd.bifrost.table-version` and complete definition edits
commit in the same native metadata commit. Native metadata owns schema/spec/
order facts; Wyrd table properties own settings with no native equivalent,
including Blooms. Resolve writer defaults into that definition; a deployment
default cannot silently change an existing version's writer policy.

`BifrostCatalog` owns resolution and the retained
`(immutable table identity, table_version) -> native metadata location`
reference. Its Iceberg SQL catalog fork publishes the reference in the same
catalog transaction as the metadata-pointer CAS, including creation. Assert
the expected version and base pointer at that publication boundary; native
schema/spec/order checks alone cannot protect concurrent Bloom-only edits.
A losing CAS rolls back the reference and refreshes no cache. A committed
edit notifies every node on the existing `bifrost_cut` channel in the same
tenant transaction as its control-row projection; each node drops its cached
current definition, and an admission naming a newer version than its cache
reloads once. Describe always reads the current native metadata.
Listing reads only the Postgres control rows: with no selection every visible
table, and with any of `prefix`, `after` or `limit` (`ListTablesQuery`, HTTP
query string, MCP arguments) one page of at most `limit` (default and maximum
`MAX_TABLE_PAGE = 500`) in byte order of `namespace.name`, one range scan of
`bifrost_tables_fqn_bytes_idx`. A reader asks for one more than it shows to
learn whether another page exists. A data-only
head move may retry after all assumptions and the unchanged expected version
are revalidated; a definition conflict cannot silently rebase. Uncertain
COMMIT reconciles exact pointer/reference evidence before reporting success.
The reference is an address index into native metadata, not a second layout
representation or a later independently committed SQL projection.

Admission binds every batch to that definition. WAL slices/commits, seals,
assembly, staged records, acceptance fences and promotion evidence carry the
same version; Oracle pins and Forge resolve it through the existing native
metadata cache and writer owners. Promotion records and file lineage retain
the selected version beside exact native `DataFile` evidence. No hot-ingest
PostgreSQL lookup is added.
Scribe carries its definition's Iceberg field IDs; readers resolve
by field ID so renames retain values and a column a source predates reads null.
The current definition and every rooted older definition remain resolvable
under Forge's retention rules below, independently of metadata-log rollover.

Synchronous bulk loads (`BulkIngest`) bind the same immutable table identity
and `table_version` on admission, refusing a stale `expected_table_version`
with `WYRD_VALA_409_BIFROST_TABLE_VERSION_CONFLICT`, and recheck both before
every commit attempt so only unchanged-definition data commits may rebase.
Bulk writes honor the pinned definition's field IDs, partition spec
`(spec_id, time_partition, extra_dims)`, custom `time_column`, Bloom settings,
and declared `sort_keys`. Each bulk load streams verified monotonic batches
(splitting single-wraparound batches cleanly across part boundaries) or sorts
unsorted chunks in memory within the shared `MemoryPool` budget to emit
independently sorted immutable Vortex parts — with zero local `/tmp` spill and
one Vortex encode pass — whose key ranges may overlap across sibling parts,
atomically committed and stamped with the pinned Iceberg `sort_order_id`.
Cross-part consolidation is independent Forge maintenance, never a synchronous
bulk-ingest rewrite. New Vortex writes target immutable edition
`WYRD_2026_12_0` (adding `vortex.sum_v2` granule/file stats and two-layer disk
compression) while keeping `WYRD_2026_11_0` frozen for backward reads.

This is an in-baseline persisted-contract replacement with no release
migration, backfill, compatibility alias, automatic reset or dual authority.
Legacy evidence may be used only if it maps unambiguously to exact retained
version/definition evidence; otherwise refuse it, never infer from current
schema, IDs or Bloom properties.

The tenant is not a row column. It is a property of the physical table, of
each Vortex file, and of each in-memory Scribe bucket, all bound from the
authenticated principal.

Nullable `workload_card_uid`, `subject_card_uid` and `run_id` provide
optional execution-root, observed-Card and Run correlation. Required, non-null
`sub_principal_id` and `act_principal_id` record who the row's work was for and
who performed it. Public writes are stamped from the verified token and its
validated workload root and refuse supplied values; server-owned outbox writes,
audit included, carry each row's own accepted origin (root, subject, Run,
pair, request and environment), which Scribe validates. The six shared
dimensions are never caller input on either path: Scribe stamps the readable
Service and subject labels from the registry entries of the row's own
workload and subject UIDs when it admits the batch, and the environment from
that row's accepted context, so one batch keeps each row's origin and neither
the delivering worker nor a later registry change relabels it. A public write
that supplies a dimension is refused before ACK. A direct publisher is both, a delegated one records the
party it acts for as subject and itself as actor. None participates in row
identity.

For OTLP records, table-owned projection reads correlation only from the final
record-level `wyrd.card_uid` and `wyrd.run_id` attributes. Every source
attribute is retained in the record's Variant attribute column; when a
collection repeats a key, the final occurrence is the one stored, matching the
OTel data model and the correlation rule. The values use the `CardUid` and
`RunId` text grammars and land in `subject_card_uid` and `run_id`; the OTLP
attribute keeps its `wyrd.card_uid` spelling. Scribe stores a client Card UID only when the verified
principal scope, or for a principal bound to no Card the tenant registry,
confirms it.

Identity is batch-level. The batch identity is the client-generated UUIDv7
`wyrd_batch_id` request field; it is not stored on rows. Within a
tenant-qualified physical table, one accepted logical batch is:

```text
wyrd_batch_id
```

Globally it is:

```text
(data_tenant_id, logical_table, wyrd_batch_id)
```

Scribe stamps one non-null `wyrd_row_id` (`FixedSizeBinary(16)`, UUIDv7,
monotonic within a batch) per row at admission so every stored row has a unique
tiebreak for keyset pagination and single-row lookup even when payload rows are
byte-identical. `wyrd_row_id` is row-scoped and volatile, so it is excluded from
logical batch identity and never alters retry recognition. Gate validates the
batch identity and routes the authenticated write, while table-owned validation
prevents payload columns from supplying server-owned fields. A retry preserves
the batch ID. Within the idempotency-retention window,
reusing an accepted ID requires the same source schema, row count, row
order, and payload digest; any mismatch is a stable batch-identity conflict.
Every Bifrost content digest, the logical batch identity and the WAL payload
digest alike, is XXH3-128: these detect accidental mismatch within one tenant's
own table, never adversarial collision, and CRC32C still frames each WAL
record. An OTLP request carries no batch ID, so Gate derives it from the
XXH3-128 logical identity of the accepted user columns and authenticated
context and marks it UUIDv8, which no client may supply (client batch IDs are
UUIDv7); for these derived IDs the ID is the content, so a retry is recognised
by ID alone and Scribe computes no separate slice identity for it.
Resolve accepted retries under the fence's original `table_version`, even
when current partitioning or schema would prepare different slices or reject
the old request. Stale versions on new batches are typed table-version
conflicts; an accepted ID never bypasses strict content or permission checks.

Recent transport retry history defaults to one hour from acceptance and the
newest 10,000 accepted batch identities per tenant-qualified logical table,
across clients and pods. Either limit can make a receipt eligible for removal,
but a receipt still required for accepted-WAL recovery remains protected until
the whole-batch durable handoff described below. PostgreSQL owns coordination
time. Once the receipt is actually removed, an old transport identity may be
accepted again; the committed-batch mirror must not outlive that authority.
These limits do not expire stored rows or permanent application decisions.

One authenticated tenant and logical `TableRef` bind exactly one physical
Iceberg table, namespace, and object-store prefix. Callers never choose another
tenant's physical identity. Every staged and published Vortex file records
its tenant once in its file seal, taken from the
authenticated binding that wrote it; Forge rewrites carry the same value
forward. In-memory Scribe rows are bound by their seal key's tenant. Postgres
RLS, object prefixes, Scribe ownership, Oracle source binding, and the footer
proof enforce the same tenant. Oracle compares a file's sealed tenant with the
authenticated binding once when it opens the file, before decoding any row; a
missing, duplicated, or foreign sealed tenant, or an encrypted file whose
footer the reader cannot prove, fails the query closed with
`WYRD_VALA_500_QUERY_TENANT_INVARIANT` and one leader security audit event.
There is no per-row tenant column and no per-row tenant check.

Built-in and user-defined tables share this physical model. "Built-in" names
definition ownership, not a weaker tenant scope or a separate storage mode.
Built-ins are created eagerly, never lazily: tenant provisioning ensures every
table in the canonical built-in inventory through the catalog's idempotent
ensure operation before the tenant becomes active, and server startup ensures
the same inventory for every active tenant before any role activates, which
backfills tables added to the inventory after a tenant was created. Either
failure fails provisioning or startup rather than exposing a partially ready
tenant or server. An unwritten built-in is therefore queryable and empty, and
neither first write nor describe owns its creation.

## Storage format and Variant

Every Bifrost table, built-in and user-defined, is created as Iceberg format
v3, and physical-table validation refuses a table that is not v3. There is no
other format and no mixed-version state. Appends assign row ids through the v3
first-row-id mechanism. The hidden lineage columns `_row_id` and
`_last_updated_sequence_number` are Iceberg metadata, never logical columns:
they are absent from the table's definition schema and every query
result, and a Forge rewrite preserves both for every surviving row.

Variant is a canonical column type (`DataTypeSpec::Variant`) for open,
self-describing values. On the Arrow wire a Variant column is the
`arrow.parquet.variant` extension over the unshredded `metadata`/`value`
binary Struct. Iceberg declares the v3 Variant type and Vortex retains the
logical Variant semantics. A field
declared Variant must carry that extension at every nesting level: missing or
foreign extension metadata is `WYRD_VALA_400_BIFROST_UNSUPPORTED_TYPE`, even
when the storage Struct matches. Different file-specific shredding results
may share one table version under the same declared shredding policy; they do
not create independent definition identities. Variant extension/value checks
remain mandatory.

A Variant value reads back with the type, nesting, and value it was written
with. Integers stay integers and never pass through floating point; doubles
keep their IEEE meaning; strings, booleans, bytes, arrays, and objects keep
their type; and an absent object key stays distinct from a key whose value is
null. Object keys are unique: when an OTel attribute collection repeats a key,
the final occurrence is stored. JSON input converts an integer in the signed
64-bit (`i64`) range to an integer, an integer from `i64::MAX + 1` through
`u64::MAX` to a scale-zero Variant decimal, and a non-integer number to a
double; every other integer is refused with
`WYRD_VALA_400_VARIANT_NUMERIC_OUT_OF_RANGE`, so every accepted integer reads
back exactly without `serde_json` `arbitrary_precision`. A value
nested beyond 64 containers is `WYRD_VALA_400_VARIANT_TOO_DEEP`, one whose
encoded metadata plus value exceeds 8,388,608 bytes is
`WYRD_VALA_413_VARIANT_TOO_LARGE`, and undecodable bytes are
`WYRD_VALA_400_VARIANT_INVALID_JSON`.

Raw Variant bytes are held to the same domain. A raw number must be one JSON
input could produce: an integer, a finite Float or Double, or a scale-zero
Decimal16 in `i64::MAX + 1..=u64::MAX`. Decimal4, Decimal8, any other
Decimal16 (`numeric_kind: "decimal"`), and a NaN or infinite Float or Double
(`numeric_kind: "double"`) are `WYRD_VALA_400_VARIANT_NUMERIC_OUT_OF_RANGE`;
exact fractional or wider numbers travel as strings. A raw object is canonical
or `WYRD_VALA_400_VARIANT_INVALID_JSON`: its resolved field names strictly
increase whether or not the metadata dictionary is sorted, and every field
value owns its own bytes, never shared with or overlapping another field's.
Bifrost enforces size, encoding, numeric range, and depth when writing.
Validation of raw bytes is iterative and bounded by the fixed size limit, and
because no two fields may share or overlap bytes a value cannot describe more
nodes than its bytes hold. Reads apply no Bifrost limit: arrow-rs decodes
stored Variant and refuses malformed or over-deep bytes with an error rather
than a panic or unbounded work.

When writing, one value reports one failure in a fixed order: size, then invalid JSON or
encoding, then numeric range, then depth, wherever each sits in the value.
JSON size counts the bytes actually built from accepted members; a refused
number or an over-depth container adds none. JSON syntax is decided at any
nesting depth, so valid JSON past the limit is too deep, never invalid, and
`try_parse_json` maps only invalid JSON to null.

Scribe repeats the extension, size, encoding, numeric, and depth checks over
every declared Variant of a built-in table at its admission boundary, before
the batch is acknowledged, because a raw Arrow writer can skip client
preparation, and neither a claimed version nor a storage-type match proves
value validity. Extension identity is checked across all fields first, then each value in row and field
order in the order above; the first failure names the field, row, and path.

Built-in tables store open caller content as Variant and closed shapes as
typed columns:

- `bifrost.traces.spans`, `bifrost.logs.records`, and `bifrost.metrics.points` store
  their attribute collections (record, resource, scope, span event and link,
  and exemplar filtered attributes), the log `body`, and the metric `metadata`
  as Variant. `resource_entity_refs` is a list of Structs with `type`,
  `id_keys`, `description_keys`, and `schema_url`. Well-known
  semantic-convention values are copied into nullable promoted columns. Owned
  `service_name`/`service_version` agree with validated Service UID and environment
  with accepted context; unowned telemetry promotes typed resource values. Raw
  attributes remain unchanged. Subject kind/name/version derive from validated
  subject UID. Other promotions remain null for absent/wrong-type sources;
  `gen_ai_*`, `http_request_method`, `http_route`,
  `http_response_status_code`, `url_full`, and the `exception_*` columns of the
  span's last `exception` event on spans; the record's own `exception_*`
  attributes on logs. A log body that is a string is stored once, in
  `body_text`, with `body` null; `body` holds only a non-string body, so no
  row carries its body twice.
- `bifrost.metrics.points` carries `series_id`, a nullable
  `FixedSizeBinary(16)` column with a Bloom filter, derived at admission from
  the point's series identity and never taken from a writer: Scribe replaces
  any value a raw Arrow writer supplies, and the OTLP projection derives the
  same id with the same function over the same canonical columns. The id is
  the first 16 bytes of SHA-256 over a version byte `1` followed by
  `metric_name`, `metric_type`, `unit`, `aggregation_temporality`,
  `is_monotonic`, `explicit_bounds`, `resource_attributes`, `scope_name`,
  `scope_version`, `scope_attributes`, and `attributes`, each as a one-byte
  type tag, a big-endian `u32` length, and the bytes. An absent value is the
  null tag with length 0; object keys are sorted bytewise at every depth and
  arrays keep their order; every integer width is a big-endian `i64`; floats
  are IEEE-754 bits with `-0.0` written as `0.0` and every NaN as one
  canonical NaN. Description, `metadata`, schema URLs, `resource_entity_refs`,
  exemplars, flags, values, and times are excluded. A new encoding takes a new
  version byte. The id groups points into series; it is not a security
  boundary.
- `bifrost.metrics.series` is the series index: one row per series per UTC
  hour and accepted context in which the series has points, partitioned hourly on
  `hour_unix_nano`. Its columns are `series_id`, `hour_unix_nano`,
  `metric_name`, `metric_type`, `unit`, `aggregation_temporality`,
  `is_monotonic`, `explicit_bounds`, `scope_name`, `scope_version`,
  `resource_attributes`, `scope_attributes`, `attributes`, the promoted
  resource columns, and the attribution columns, each declared and meaning
  exactly as on the point, then the managed columns. The identity fields and
  attribute sets are fixed for a series. The promoted and attribution columns
  are the point's accepted context and are not: a native writer names its own
  `run_id`, and Gate stamps the accepted workload's Service and the accepted
  environment over the observed values. The context is the promoted Service,
  environment, SDK and subject columns, `subject_card_uid`, `run_id`,
  `workload_card_uid`, `sub_principal_id` and `act_principal_id`; the request
  id and admission instant are not part of it. Each distinct context of a
  series in an hour is its own row, so a scoped read finds every series a
  matching point has. Its retention is that of `bifrost.metrics.points`.
  - Scribe writes it, and nothing else may: Gate refuses every client write.
    From each new points batch it derives the first point of each series,
    hour and context not yet durable in this process, and admits those rows as one
    `bifrost.metrics.series` batch, with a batch id derived from the points
    batch's own and the rows it needs, before the points. The points are
    dispatched only after that batch is durable, and acknowledged only after
    both, so a durable point always has its series row for its hour. Bifrost
    has no cross-table admission; this order is the guarantee.
  - A failed or unacknowledged series admission fails the points admission;
    the writer retries the whole batch.
  - A bounded per-process set of the series rows already durable for each
    hour and context suppresses repeats: a key joins only once its row is durable, and a
    points batch whose series are all in it admits no series batch and costs
    no extra sync. Overflow clears the set and a restart empties it; either
    only writes a row again. Rows therefore repeat across replicas and
    restarts, and readers aggregate by `series_id`, never counting rows as
    series.
- The existing three result tables hold each result payload fact once. One reader assembles both
  public projections from them: the verdict from `results`, `requirements`
  and `steps` from `execution_outputs` by `result_id`, and `evidence` from
  `execution_inputs` by `execution_id`. The compact `VerificationResult`
  keeps the verdict and each requirement's judgment; `VerificationDetails`
  adds checks, provenance, steps, and evidence. Projection never changes
  what is stored. Detail is never copied between them, and no other table
  projects drift detail.
- `bifrost.verification.results` is the payload-free summary of one result:
  result, execution, Run, Verifier, subject, binding, group, trigger, and
  window identity, execution status, the verdict, and timing. It carries no
  Variant. Published correlation columns are `execution_id`, nullable
  `binding_id`, and nullable application `run_id`; result timing remains
  `started_at` and `ended_at`. A verification execution is never relabelled
  as an application Run.
- `bifrost.verification.execution_outputs` holds one result's detailed
  judgment, keyed by `result_id` with its `execution_id` and `ended_at`: the
  sensitive `output` Variant holds exactly `requirements` and `steps`,
  including scores, reasons, computed `actual` values, citations, check and
  provenance detail, custom Verdict `data`, a drift requirement's per-feature
  detail, and captured step outputs. It never holds the evidence map or a
  second verdict. It is staged with its summary in one write, before it.
- `bifrost.verification.execution_inputs` holds each execution's one input
  record and its closed `origin`: `direct` (`verify`), `submitted`
  (`submit`), `group`, `schedule`, or `pull_request`. The `inputs` Variant holds
  the named
  input declarations (JSON values, file digests, Artifact and trace
  references) for `direct` and `submitted`, and an internal selector for
  `group` and `schedule`. A group selector records its half-open
  `wyrd_ingested_at` range and, per source slot, its authored reference and
  ordered source execution IDs with each selected result ID or null; a
  schedule selector records its `[previous boundary, due)` window and the
  selected observation `record_id`s. Selectors reference live logical rows,
  never copy their values, and are resolved on every execution, retry, and
  read. The server-owned `queue_execution` marker is true for every queued
  origin, `submitted`, `group`, `schedule`, and `pull_request`, and false for
  `direct`; only a marked row's acknowledgement admits queued work. A refused
  PR member's retained input never activates its terminal queue row. A `submitted` row's
  `activation` holds the accepted route overrides, idempotency key, request
  digest, and authority.
  Its published input timestamp is `recorded_at`, the server-recorded input
  time, distinct from execution timing or sample/window time. It uses the
  same execution/binding/application-Run correlation names where applicable.
- `bifrost.verification.execution_events` retains typed execution lifecycle, invocation
  and publication facts, including bounded authored JSON in its existing sensitive value
  semantics. It preserves server-assigned event identity, execution sequence/cut and
  producer indices/attempt. A `status` event records a queued execution's lifecycle
  transition after its queue commit and is never a checkpoint; a cancellation's carries
  the sanitized error the cancellation recorded, so work that never checkpointed keeps
  its status and error once its queue row is gone. Extend its versioned metadata for authoritative terminal
  selection: exact result ID or null, full sanitized error and recorded
  tenant/Verifier/subject/repository/actor identity; inspectable invocation/disposition
  records; complete file/directory manifests with private verified File associations,
  original-call receipt identity and source lineage; and accepted request
  scope/key/digest for replay. It references existing inputs/results/outputs rather than
  copying their payload or inventing another verdict. Oversized metadata/bytes use
  existing immutable File references, never SQL payload custody or a new archive table
  family.
  - Verification execution checkpoints extend the existing canonical verification
    data with complete versioned logical state of queued executions only; direct
    executions write no checkpoint or history. The engine owns the live object;
    PostgreSQL queue rows coordinate work, not a duplicate checkpoint/result
    payload store, owed-delivery record or general event projection backlog. A
    queued claim settles only after Scribe acknowledges the revision holding its
    terminal decision and its result rows; the runner retains that terminal state
    in memory until then. There is no execution-head table, separate finalizer or
    second writer. Existing inputs/results/outputs retain their meanings.
  - Each Verifier execution admitted for a PR review generation, reserved or
    refused, is one immutable row of `bifrost.github.pull_request_reviews`.
    Every row of a generation repeats its frozen facts: host, provider
    repository id, PR number, head commit, title, repository `owner/name`,
    admission cause, generation, server observation time, the exact selected
    Repository policy ref, and the delivery id or explicit Wyrd request key
    that admitted it. Each row adds its execution id, exact Verifier ref and
    that ref's UID, and the admission disposition with any refusal code and
    message. There are no member arrays or ordinals; the logical identity is
    host, repository id, PR number, generation and execution id. The GitHub
    admission owner is its only writer: once a handoff's activations commit,
    it stages each row under a first-wins fence keyed by its execution, so a
    replay stages it again harmlessly, and nothing awaits the write. PR
    history is therefore never an admission, input or activation
    prerequisite, and it has no recovery of its own: a generation superseded
    before its handoff completed may have no rows, and missing rows never
    imply that no execution ran. Verification inputs keep only the source
    pins. Rows sort by host, repository id, PR number, descending observation
    time and descending generation, and reads go through the existing tenant,
    trusted Repository-parent and sensitive-payload checks; the row is not
    another verdict, and status, results and verdicts stay in the
    verification tables. PostgreSQL coordinates admission; it is not the sole
    custody of this history.
  - A pull request extraction's output, with its exact pinned source and
    selected context, is retained as ordinary step output in the queued
    execution's checkpoint revisions and result rows. Recovery reuses it from
    the accepted revision without reacquiring from GitHub; the code-review
    library's cache and context-record lifetime are acquisition aids, never
    evidence custody. The baseline eligibility it earns
    (`pr_source_extracted`) is a coordination column written with the lease-
    fenced completion, not a copy of the evidence.
  - A `pull_request` execution's GitHub delivery outcome is one
    `github_delivery` event row per accepted state revision, at that revision's
    sequence, holding the status (`delivered`, `skipped` or `failed`), safe
    reason and refused finding anchors. It is a fenced Scribe write whose batch
    id derives from event, execution and revision, so the first recorded
    outcome is final and a replay records nothing. A cancelled execution's
    outcome is a separate `github_delivery_cancelled` row at the same sequence,
    with its own batch id, because cancellation settles only the queue row and
    writes no revision. A revision without the outcome its status needs reads
    as `pending`, and recovery redelivers it. No report, Check or review payload
    is copied; the report stays in the accepted step output.
  - The existing shared Scribe outbox provides bounded batching and stable retry
    identities for revisions flushed in background; engine transitions never wait
    for its acknowledgement.
    Exact completed File descriptors stay with accepted publications from the
    start; no terminal archive handoff or PostgreSQL descriptor transfer exists.
  - Internal execution recovery reads obtain the accepted checkpoint position
    and its exact compatible state, authoritative absence, or explicit
    unavailability. Missing required source/record means wait/retry. Ordinary
    analytical query success does not certify authoritative execution recovery;
    its documented source-discovery semantics below remain unchanged. No public
    freshness selector or execution-side source registry is added.
  - Extend existing checkpoint acceptance/fence machinery for current-writer and
    expected-revision acceptance. A replacement shuts out stale writes before
    continuing. Expiry/cancellation/deadline protection remains required, and a
    rejected WAL write must stay rejected during replay. Existing batch replay
    deduplication alone does not implement this contract. These are required
    owner extensions, not claims that the current implementation already does so.
    Each revision's batch identity derives from its execution and revision, so
    its Scribe batch fence arbitrates acceptance; recovery reads the contiguous
    accepted revisions from their Bifrost records, using recent fences to bridge
    accepted-but-not-yet-visible rows. Expired fences do not truncate that history.
    No PostgreSQL execution-head table exists. A revision the old
    owner froze just before takeover may still be accepted first and is then
    inherited; that rare interval is accepted.
  - External File completion, exact path/digest/length validation, inventory
    acknowledgement and existing storage/session retention remain unchanged.
    Server-produced publication files keep validation and exact descriptors; their
    inventory records persist in background without an engine wait. No inventory
    rediscovery, remote-publication/Iceberg wait, extra writer or new collector.
  - Execution APIs keep recorded identity, current feature permissions, exact
    producer selection, page membership and complete errors without legacy
    PostgreSQL payload rows. Operator/provider deliveries and registry/principal,
    binding/schedule/group, webhook/generation and library metadata retain their
    independent lifetimes; delivery retry does not reexecute verification.
- `bifrost.verification.evidence` is the standalone custody of published
  deferred evidence, independent of any execution: one row per subscribed
  exact Verifier version that accepted one publication. It names the source
  (`host`, `repository_id`, `commit`), the `input`, the subscriber's
  `verifier_card_uid`, the content digest `sha256` (canonical JSON of the
  declaration without a display filename), the source-and-content-derived
  `evidence_id` every subscriber of one publication shares, the sensitive
  `value` Variant holding the declaration itself (inline JSON, or a File by
  digest whose bytes stay in verification File storage), and `recorded_at`,
  its time column. No PostgreSQL table or payload mirror holds it; a parked
  execution's revision records only which slots it waits for, and its
  consumers read the accepted rows when they resume.
- `bifrost.verification.approvals` is the custody of approval decisions: one
  row per decided approval occurrence, naming `approval_id`, `execution_id`,
  the execution's `verifier_card_uid`, the `decision`, the deciding
  `actor_id`, the optional `reason`, and `decided_at`, its time column. The
  first accepted decision is final. No PostgreSQL table or payload mirror
  holds it; the queue only learns that the execution is due.

- Every nullable built-in Struct — the `bifrost.metrics.points` bucket sets and
  `bifrost.gateway.calls` `resolved_model` — has nullable children so
  that field reads preserve absent-parent null semantics. The Struct is whole or absent: a present one sets every child its
  shape requires and an absent one nulls every child, so `s['child']` reads
  SQL null for an absent Struct on hot and published data alike. Admission
  refuses a batch with a partial Struct before ACK with
  `WYRD_VALA_400_SCHEMA_PARSE` naming the row and child.
- The `bifrost.verification.execution_outputs` output, the
  `bifrost.verification.execution_inputs` inputs and activation, the
  `bifrost.verification.execution_events` value,
  `bifrost.gateway.calls` `request_payload` and `response_payload`, and
  `bifrost.system.audit_log` `detail` are Variant.

### Variant shredding

Every Variant field — a table column, a Struct child, or a child of a List
element's Struct — uses the Variant shredded layout in Vortex:
`metadata`, a residual `value`, and `typed_value` leaves for the keys the file
chose. The footer records that file-specific shredding result; Wyrd keeps no
parallel shredding recipe blob. Files with different adaptive results can
share one table version when produced under the same definition/policy. Values
that do not fit the layout stay in the residual `value`,
so the layout changes performance only, never a result. Both readers unshred
at any depth before rows leave the scan.

- **Scribe** keeps one logical schema per table version and may retain rows
  in a physical layout. Each final hot object's
  layout is chosen before its writer opens, from one seeded, stratified sample
  of the claim: strata are `sub_principal_id` values, subjects with fewer than 30
  rows share one stratum, and each stratum samples Cochran's size for 99%
  confidence and a ±0.02 margin. A key is shredded when at least 8% of a
  stratum's sampled non-null values hold it with one compatible type. The seed
  is the claim, so a re-run claim writes the same objects. Each element of a
  Variant inside a List counts as one observation, and one layout covers every
  element. The sample holds counters, never rows. The sample inspects the
  complete logical value of only the selected observations — typed leaves
  together with their residual, read in place exactly as reconstruction would
  produce them — so a key a staged run kept only in its residual stays
  discoverable. Selected observations may be reconstructed at most; sampling
  never needs to. Runs of different layouts merge only after
  their footers name the claim's logical schema and tenant; a run already in
  the claim's physical layout passes through without a Variant round trip,
  and only an incompatible run is reconstructed and reshredded. The sample,
  the merge, and the writer decode in byte-shaped batches whose workspace —
  decoded width from the footer's unencoded payload bytes plus fixed leaf
  widths, tripled while a run converts — is reserved on the Scribe governed
  root before it is decoded, so a claim that does not fit fails `IngestBusy`
  instead of exceeding the root.
- **Learned layouts.** A successful claim assembly installs its layout in a
  process-local advisory cache keyed by exact tenant, table, and table
  version, in completion order; entries are bounded in count and charged to
  the Scribe governed root, and eviction releases only the cache's ownership.
  A shard pins the cached layout when it opens a generation for a seal key and
  keeps it until the generation closes; a generation opened cold stays
  canonical. Rows are shredded on the admitted ingress CPU lane before WAL
  submission, with an upper bound for the conversion reserved first and the
  originals released after; the WAL keeps canonical IPC, logical fingerprint,
  and digest. A failed reservation or conversion refuses the append before
  WAL. Staging writes the frozen generation's rows as is; recovery
  reconstructs the run's logical schema from its layout. Memory reads
  reconstruct logical Variant storage before rows leave the capture, so unions
  and remote output never expose a physical layout. A capture first filters a
  physical generation by the query predicate, adapted to that layout by
  DataFusion's expression adapter, so only matching rows are reconstructed;
  Wyrd classifies no query shape. A restart or eviction only
  returns new generations to canonical until a claim teaches the process
  again; no hint crosses processes, tenants, or table versions.
- **Forge** samples nothing. It sums each source footer's shredded-leaf
  non-null counts, keeps keys covering at least 10% of the combined rows,
  gives a type conflict to the type covering more rows, and writes every output
  of one rewrite with that layout. Forge only keeps or drops keys; Scribe
  discovers them.

Sampling policy and per-node child/depth bounds remain internal writer
controls, not new user tuning options. Freeze any resolved policy that affects
writer/layout behavior in the table definition; changing that policy for an
existing table is an effective versioned edit. The file-specific adaptive
shredding result remains in its footer and allocates no separate version.

## Declared types and the registered schema

`wyrd-types` owns the one mapping from a declared model or Arrow schema to
wire columns, and `wyrd_types::schema::check_supported` is the one decision of
which declared types Bifrost can store. The SDK declaration and server
registration both call it, so an unstorable type (`UInt64`, `Date64`,
`Time32`, a `Time64` or `Timestamp` unit Iceberg has no column for, at any
depth) is `WYRD_VALA_400_BIFROST_UNSUPPORTED_TYPE` before any request or
table exists.

A table version's retained Iceberg schema owns its schema. Registration stores
each declared column in its Iceberg form, and a repeat declaration that spells
the same definition repeats rather than allocating a version. New native
writes carry the current version obtained with that definition; canonical
built-ins use Gate's versioned server projection. Accepted retries use their
original fence version. On every write Scribe matches the batch to its bound
schema before acknowledging: columns match by name
in any order; a column whose Arrow type is another spelling of the registered
Iceberg type (`Int8` for `int`, `LargeUtf8` for `string`, a timestamp in any
zone) is cast once with Arrow's `cast`; a column whose storage matches but
whose Variant identity does not is `WYRD_VALA_400_BIFROST_UNSUPPORTED_TYPE`;
and any other difference is a typed schema-conformance conflict. A stale
version on a new batch is a typed table-version conflict (HTTP 409), distinct
from malformed payload validation. Keep structural, type, nullability,
reserved-field and Variant/value checks. Version identity removes redundant
schema/layout hashing, not required casts or trust-boundary validation.
Reuse the existing conformance-plan cache by version/descriptor and actual
source shape; do not hash layout JSON or resolve current metadata per batch.

A canonical signal table's physical Arrow schema carries no field-class
label. The ledger owns each column's projection and permission class, and
payload authorization reads table and column policy, never Arrow metadata.
Without the label, sealed Vortex field metadata equals the registered Iceberg
schema, so filters reach statistics and Bloom filters uncast. The version-3
canonical physical fingerprint commits names, types, nullability, nested
children and semantic metadata other than field ids and extension keys; it
has no class byte. Data accepted under an earlier labelled schema is not
restamped: replay keeps its original schema, fence and digest, and the label
is inert metadata on those files.

Bifrost has three timestamp types, named as Snowflake names them:

- `TIMESTAMP_NTZ`: a wall-clock reading with no instant, stored as a naive
  Arrow timestamp. A naive declared timestamp is `TIMESTAMP_NTZ`.
- `TIMESTAMP_LTZ`: one instant, stored as an Arrow timestamp zoned `+00:00`
  and read back in UTC. A declared timestamp in any zone is `TIMESTAMP_LTZ`; the zone
  label is not stored.
- `TIMESTAMP_TZ`: one instant plus the writer's wall-clock reading, stored as
  the Struct of required microsecond `utc` (`TIMESTAMP_LTZ`) and `local`
  (`TIMESTAMP_NTZ`) children, so a reader
  can group by the writer's local hour and the writer's offset is
  `local - utc`.

`wyrd_types::TimestampKind` owns each type's JSON Schema format and its
RFC 3339 rendering; the Python and TypeScript SDKs read both from the native
binding rather than restating them.

## Durability and visibility

Bifrost implements Wyrd's
[asynchronous, eventually consistent recording contract](wyrd-design.md#recording-and-eventual-consistency).
Verification, gateway, and query-audit producers stage records without waiting
for Scribe; background writers batch their delivery. The append acknowledgement
below is the explicit durability boundary for an append, not a reason to make
those producers wait. Later storage publication and maintenance also proceed
asynchronously; an append does not wait for every downstream stage.

Bifrost uses explicit authority transitions:

```text
accepted append
  -> WAL-fsynced and batch-fenced active rows
  -> independently frozen keys backed by the shared volume WAL
  -> fsynced, validated, query-registered staged runs or WAL-backed direct claims
  -> committed published Scribe hot objects
  -> Iceberg promotion snapshot
  -> Forge rewrite snapshot
```

An append acknowledgement means the WAL append and batch fence are durable and
the exact rows and their recorded table version are authoritative in Scribe.
It does not wait for local Vortex staging, object publication, Iceberg promotion, or compaction.
Frozen keys of at least a quarter of the hot object target publish directly
without a local run; their WAL remains recoverable until publication commits or
is reconciled.

Synchronous bulk loads (`POST /v1/bifrost/tables/{namespace}/{name}/bulk-load`,
owned by `BulkIngest`) provide a single-pass alternative to the streaming WAL
for large datasets. The HTTP connection stays open end-to-end: Arrow IPC
batches are validated, stamped with `MANAGED_COLUMNS` and one
PostgreSQL-anchored `wyrd_ingested_at`, and streamed directly to object storage
with one writer per active physical partition rolling sequentially at
`target_file_size_bytes * 7 / 8`. At stream EOF, `BulkIngest` seals the final
file(s), commits one atomic Iceberg `fast_append()` snapshot, emits
`NOTIFY bifrost_cut` so Oracle's `CutCache` sees the snapshot immediately, and
returns HTTP 200 with `BulkLoadReceipt`.

Bulk-load idempotency and uncertain-commit reconciliation use the caller's
UUID `Idempotency-Key` (`bulk_op_id`) with zero new PostgreSQL tables:
`bulk_op_id` is embedded in both object paths
(`{table}/data/bulk/{table_version}/{bulk_op_id}/...`) and the Iceberg snapshot
summary (`wyrd.bulk_op_id`). `BulkIngest` checks snapshot lineage for an
existing committed `wyrd.bulk_op_id` on admission (replay), on every refreshed
CAS head before retrying a definite conflict, and after any ambiguous commit
error, returning the original committed receipt without re-appending or
deleting live data. A definite CAS conflict retries `fast_append()` with the
same `DataFile`s only after confirming `bulk_op_id` is absent and
`table_version` is unchanged; an ambiguous commit leaves uploaded objects
intact and returns `WYRD_VALA_503_BIFROST_BULK_LOAD_COMMIT_INDETERMINATE` for
same-key replay reconciliation. On stream error, client disconnect, or
confirmed-uncommitted failure, `BulkIngest` deletes its tracked uploaded keys
immediately; Forge `orphan_gc` remains strictly scoped to
`ForgeOutputIdentity`.

Deferred evidence publication and approval decisions are the verification
producers whose caller waits. A publication's positive receipt is returned
only after Scribe acknowledges every subscriber's acceptance, within half the request timeout; without that
acknowledgement the publish answers `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE`
and a republish of the same content replays. `bifrost.verification.evidence` is
accepted-only: the committed batch fence arbitrates initial acceptance. Permanent
evidence, approval, execution-revision and GitHub-delivery history and domain
retry/conflict decisions come from their Bifrost records after receipt expiry.
Consumers read only their Bifrost records, never retry receipts. An accepted
record that is not yet readable can appear absent. Its fixed batch identity makes
a second write a matching retry or a refused conflict, never an overwrite.
Consumers re-read on retry; a failed query is unavailable. Receipt expiry does
not remove retained domain history or its conflict rules.
An approval decision follows the same contract: its receipt is
returned only after Scribe acknowledges the decision within half the request
timeout, `bifrost.verification.approvals` is accepted-only, and without the
acknowledgement the decide answers `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE`
so the caller decides again. A parked execution's revision is acknowledged
before its queue row is released, so a crash before then repeats unpersisted work, never loses
the park.

Bifrost durability is the only evidence durability. The
[code-review source cache](wyrd-design.md#code-review-source-cache) is Wyrd
cache custody outside Bifrost: Scribe never ingests it, its objects and
metadata are not table rows, and its collection or expiry never touches
accepted Bifrost evidence.

Every query pins one published cut: an Iceberg snapshot and committed Scribe
hot objects not represented by that snapshot, with the table versions needed
to resolve its schema and sources. Definition pins protect native definition
metadata; snapshot/file visibility retains its existing independent rules.
Oracle also discovers active
streams by listing, concurrently and under the query deadline, the Scribes in
the attempt's frozen roster, and sends live work only to owners of relevant
table partitions at the same frozen endpoint and fence. A listing that reveals
a newer writer epoch restarts the whole attempt once on a refrozen roster;
nodes from different cuts are never mixed. Scribe scans its own memtable or staged authority and streams
bounded Arrow results to Oracle, producing each batch only when Oracle pulls
it. The scan's memtable references, staged-run leases, and follower admission
belong to that stream and are released when it completes, is cancelled, or is
dropped; the query deadline is its only timeout. An unavailable Scribe missing before
discovery is outside the known live set. A known Scribe that cannot be listed
degrades the result. Losing a Scribe after its capture was accepted fails the
query, even before its first row. Published-source,
security, tenant, schema, resource, cancellation, and deadline failures fail.

All callers, including Verifiers, use this same query service and source
behavior. A `trace` check reads its evidence as the accepted caller's
`SELECT … FROM bifrost.traces.spans WHERE trace_id = X'…' ORDER BY
start_time_unix_nano, span_id LIMIT 10001`: exact trace ID, no time or
attribution predicate, so retained history may cost more to scan. The request has no visibility, freshness, or query-class selector.
Oracle alone classifies the one DataFusion plan as Interactive or Analytical
from its physical root. A successful terminal means the published cut completed
and each selected online Scribe supplied the rows required by the completed
DataFusion plan. A plan that stops consuming a live child (for example, at
`LIMIT`) cancels and drops it without draining to a footer; unexpected EOF of
a still-needed stream fails. Success means each row identity the selected
sources held is returned once: a publication never makes a row disappear or
repeat, and verification judgments inherit that guarantee. Oracle selects
sources before execution. It pins the cut, which carries each Scribe node's
publication revision for every table, and asks every frozen Scribe for a live
capture retained under the query's attempt identity until the query deadline.
Each capture reports, from the same critical section that decided which
generations it still serves, the revision that Scribe's last locally completed
publication committed at. A reported revision above the cut's, or a stale
writer epoch, discards the selection — its captures are released and the cut
is evicted from the cache — and Oracle repins from Postgres and rebuilds under
the same deadline before admission, so no row of a discarded selection is
produced. One node's publications commit in revision order, so a cut at least
as new as every report holds every row the captures stopped serving. Each live fragment
reads only its own capture, named in its signed assignment; Scribe refuses a
foreign, substituted, released, or expired capture, and a capture lost after
acceptance fails the query rather than opening fresh live data. Captures are
released when the query's plan is dropped, on success, failure, or
cancellation, and expire at the deadline otherwise. A Scribe that cannot list a
table's streams at all is known live-source degradation. The terminal
distinguishes success, that degradation, and failure; clients accept rows only
after a valid terminal.

## Ingest: Scribe

### Shards and hierarchical ownership

Each Scribe pod runs a configured number of shards (`WYRD_SCRIBE_SHARD_COUNT`,
default 1, at most 256). The routing key is:

```text
hash(data_tenant_id, canonical_table)
```

reduced modulo the shard count. All new batches for one tenant/table use one
shard; retries use their recorded shard. Each shard owns a bounded mailbox and
memtable buckets. Shards supply pod-local CPU capacity, not tenant partitions,
table reservations, or separate disk sync capacity. Replay maps recorded shard
IDs onto the running count, so the count may change across restarts.

All shards on a data volume submit encoded SLICE and COMMIT records to one WAL
writer. Its two-slot pipeline shares group commit across shards: one sync covers
waiting work from multiple shards, and each group fences in one PostgreSQL
transaction across its tenants.
A WAL sync covers every append that finished before it began, appends continue
while it runs, and a sync whose appends an earlier sync already covered issues
no `fdatasync`. The volume writer owns the blocking WAL IO workers. Deployment
uses one volume; multiple volumes, when required, each have one WAL.

Each key freezes independently on its own size target, its own dwell, memory
pressure selecting the largest keys first, or WAL-cap pressure selecting only
keys pinning the oldest segment. There is no whole-shard rotation.
A key's own size target is the hot object target. `WYRD_MAX_FILE_SIZE_IN_MEMORY`
(MiB) is the pod-wide memtable budget, by default max(2 GiB, Bifrost cap / 2).
It is a ceiling, not a reservation: bytes are charged to the shared root as
they are held, and it covers writable bytes and frozen bytes awaiting staging
or upload. Above 7/8 of it, and whenever the shared root refuses Scribe growth,
the largest writable keys flush; at the full budget writes receive retryable
pressure. Startup refuses a budget below 4 × the hot object target.
`WYRD_MAX_FILE_SIZE_ON_DISK` (MiB) caps total retained WAL bytes per volume,
1 × the memtable budget unless set explicitly; exceeding it flushes those pinning keys without freezing unrelated
keys. Each
key tracks its earliest unflushed WAL position. A segment retires only after
the minimum of those positions passes it and replacement custody is durable.
WAL and Scribe staging are durable, not disposable scratch, and charge no
process scratch ledger. Disk is provisioned; an out-of-space write surfaces as
retryable `507` pressure, never permission to discard acknowledged evidence.
Memory stays under the global admission governor because it competes with
queries and hosted verification.

Shard owners, reconciliation, staging, assembly, and persistence run on one
dedicated Scribe Tokio runtime separated from request serving. One non-cloneable
owner controls that runtime; all engine consumers hold handles. Server shutdown
drains the bounded Scribe lifecycle before releasing the runtime, so request
state cannot accidentally destroy an executor or abandon durable ownership.

`ScribeAdmission` owns global resource accounting. A tenant ledger and table
ledger account every lifecycle category independently: admitted items and
bytes, active and immutable bytes, durable staging, merge scratch, stage and
upload claims, and persistence work. A table activates only when one checked
complete lifecycle vector fits. Idle capacity is work-conserving. Under
contention, equal tenant and table soft shares stop an over-share incumbent
from reacquiring capacity while acknowledged ownership drains. Bounded,
expiring identity-only demand determines which waiting table receives released
capacity; it reserves no bytes or slots. Scribe's bytes are charged to the
shared Bifrost root, whose growth is charged to the process memory ledger
([Admission and memory](#admission-and-memory)). When capabilities outside
Bifrost hold the process memory a write needs, Scribe refuses it with
retryable pressure (`bifrost_scribe_rejections_total{reason="process_memory"}`)
instead of sealing, because a pressure seal cannot relieve memory Scribe
does not hold.

Admission completes before WAL or mailbox mutation. It either accepts
immediately or returns typed retryable pressure. Already acknowledged ownership
is never revoked. Every category change is a checked move between owners;
temporary overlap is reserved explicitly.

Each shard schedules complete commands by tenant round-robin, table
round-robin within the tenant, and FIFO within the table. System and dynamic
tables have equal scheduling weight and admission rules.

The principal size boundaries are independent:

| Boundary | Rule |
|---|---|
| Retained volume WAL | `WYRD_MAX_FILE_SIZE_ON_DISK`, default 1 × the memtable budget total per volume; flush only keys pinning the oldest segment |
| Memtable budget | `WYRD_MAX_FILE_SIZE_IN_MEMORY`, default max(2 GiB, Bifrost cap / 2) per pod, a ceiling over writable and frozen-awaiting-staging bytes; largest keys flush above 7/8 and when the shared root refuses Scribe growth, writes receive retryable pressure at the full budget; at least 4 × the hot object target |
| Active key | flushes at the hot object target, its own dwell, largest-first memory pressure, or WAL-cap pressure; a key selected by size or memory pressure freezes when a persistence worker can take it |
| Ingest request | one `scribe.ingest_request_bytes` wire ceiling, 16 MiB default |
| Ingest expanded data | derived 4x the wire ceiling (64 MiB default), enforced before WAL; no row cap |
| Scribe hot object | `min(512 MiB, Forge target)`, independent of the WAL cap: a frozen key of at least a quarter of it uploads directly; smaller ready members drain once their summed raw (uncompressed Arrow) bytes reach it, or at dwell, with bounded residue; output objects roll at the same value in encoded bytes, except that a direct claim publishes exactly one object |
| Forge rewrite output | the target the table's definition stores: its registered compaction target, else the deployment default of approximately 2 GiB (`WYRD_BIFROST_FORGE_TARGET_FILE_SIZE_BYTES`) resolved at creation |

Ingest has exactly one size setting. The wire ceiling bounds encoded request
bytes; the expanded ceiling is derived, never configured, and bounds decoded
Arrow memory plus managed columns (and, for OTLP, the projected output) before
anything is appended to the WAL. A request above either ceiling is refused
with `PayloadTooLarge`. Row count is not a limit.

The per-key dwell (`WYRD_MAX_FILE_RETENTION_TIME`) and staging maximum dwell
are each 600 seconds by default. Configuration validates checked arithmetic and
proves that one maximum ingress envelope, one complete table lifecycle vector,
one immutable key flush, and the independent merge and upload workspaces fit before serving. It never
derives tenant or table cardinality from shard count.

### Append, rotation, and staging

The Scribe write path is:

```text
validate and split by canonical physical partition
  -> global, tenant, and table admission
  -> route to one shard mailbox
  -> tenant/table/FIFO scheduling
  -> WAL append, fsync, and durable batch fence
  -> tenant/table/partition memtable insertion
  -> acknowledgement
```

The volume WAL writer commits admitted requests from all shards in groups,
with exactly two bounded slots covering collection, preparation and dispatched
ownership. Each group writes every SLICE record, appends each
complete batch's COMMIT record, and makes both durable with one sync over every
segment it touched before it records the batch fences. One group writes the WAL
at a time, and only the older group fences, inserts, publishes or acknowledges,
so the younger group writes and syncs while the older one awaits PostgreSQL, and
groups settle in dispatch order. A group's ACK never waits on the next group's
IO. Beside a dispatched group, the free slot waits for new arrivals until it
holds 32 eligible requests or until 1 ms after its first eligible request; that
deadline never resets, and the predecessor's completion ends the wait. The 32
is a soft target: the group still drains every ready eligible request up to the
existing byte and 64-request limits. Requests a dispatched group's identity
holds back are not eligible and never end the wait. An idle writer dispatches at
once, and the writer services a ready group completion before it prepares the
next group or routes more than one bounded mailbox chunk. A tenant, table and batch id a dispatched group owns is
skipped by the other slot until it settles, keeping that table's FIFO while
other tables proceed. Control commands and per-key flush or pressure mutations
that need a barrier stop slot replenishment, settle dispatched ownership, then mutate the affected
key through its owner; shutdown drains dispatched groups. Pending key bytes
are projected exactly once before later WAL mutation. Both slots and conversion
ownership stay charged through global, tenant and table accounting until
settlement or transfer. Preserve FlushAll queue semantics; cancellation never
abandons submitted IO. A synced but unfenced group
stays provisional. A fence transaction commits all of its batches or none, so
an operational failure never leaves some of a group's tenants accepted and
others failed. Unresolved acceptance and post-fence insertion failure stop
dispatch and later fencing, drain submitted IO and retain both slots and their
charges for fail-closed restart recovery. A known failure with no accepted or uncertain
batches drains IO, refuses affected waiters and releases settled ownership;
normal per-batch conflicts retain rollback/reoffer behavior. A later failure
never undoes an earlier group's visibility or ACK.

Each group records the fences of all its batches, across every tenant, in one
operator-session transaction: one multi-row INSERT, then one batched SELECT for
conflicting identities if needed, then one COMMIT. Every row names its batch's
authenticated tenant as `data_tenant_id`, every statement names
`data_tenant_id` explicitly, and each waiter receives only its own batch's
outcome. Without a conflict or ambiguous commit a group uses exactly one fence
transaction, whatever its tenant count. Classify each batch by full durable key
in original group order; RETURNING order is not input order. A contradictory
duplicate refuses only its own batch: it rolls back the group's transaction and
the group's other batches are re-offered together in one new transaction.
Retain the scheduler's repeated-identity guard. An ambiguous result uses one
batched resolution for the group in a fresh operator transaction, retries
identical absent fences, and poisons on unavailable/contradictory authority.
Group ownership does not change, and tenant reads of fences stay on
`TenantConn`. Versioning adds no normal-ingest PostgreSQL call.
No request is acknowledged before WAL sync and its durable fence commit.
Accepted rows and inspection visibility are published and the committed mirror
is updated before success ACK. WAL-group sync is the only fsync on the append
hot path; staging, publication, audit and cleanup add no ACK wait or normal SQL.
Each deferred evidence acceptance is its own batch whose id derives from its
source, input, and subscriber, so the first fenced batch keeps the evidence,
an identical retry replays it, and different content for the same id is the
batch conflict the publish reports as `WYRD_VERIFICATION_409_EVIDENCE_CONFLICT`.
Each approval decision is its own batch whose id derives from its approval id,
so the first fenced decision is final, an identical retry by the same actor
replays its receipt, and any other decision of the same occurrence is refused
as `WYRD_VERIFICATION_409_APPROVAL_NOT_PENDING`.

An honest retry of a batch that is already fenced and visible can avoid the
shard queue. The existing bounded committed-batch mirror returns its original
table version and acceptance facts before current-definition preparation.
Compare content under that retained definition, not current schema/partition
rules; preserve exact source schema, row order/count, payload and origin/time.
A matching mirror hit acknowledges the original acceptance without rewriting.
The mirror expires with its authoritative receipt; it cannot extend transport
retry recognition after that receipt has been deleted.

On a cold miss, do not add a preliminary accepted-ID query. Preparation and
WAL attempts remain provisional. The existing fence conflict read returns the
original version/reference, digest/count, ingestion instant and canonical WAL
coordinates. A mismatch rolls back the tenant group's uncommitted fresh
fences before bounded retained-definition comparison outside the transaction;
resume only after proving an identical retry. A genuine contradiction commits
none of that group's fresh fences. An exceptional current-contract or stale-
version refusal may resolve an accepted ID under the retained definition; an
unknown ID preserves the original refusal. Keep authentication, permissions,
limits and managed-field validation on all paths, with no new SQL on successful
fresh admission or extra unconditional full-payload copy/hash pass.

Each write request carries one profile in the Oracle query-profile pattern,
emitted once when the request settles as
`scribe_write_profile_nanoseconds_total{event}` and
`scribe_write_profiles_total`. Its own steps are `Scribe.admission`,
`Scribe.decode`, `Scribe.preprocess`, and `Scribe.shard_wait`; each group
stage, `Scribe.group_write`, `group_commit`, `group_sync`, `group_fence`, and
`group_insert`, is timed once per cycle and charged to every request the cycle
acknowledged.

Every time-column value is accepted; no acceptance window exists. One request
may touch at most 32 distinct complete partition tuples of its table, a
repeated tuple counting once; a request touching more is refused whole with the
existing invalid-frame error before WAL append or fence and stores nothing.

Each shard projects pending Arrow and metadata ownership, key age, and resource
pressure before append. The active memtable remains separated by exact
`SealKey { tenant, table, table_version, physical_partition }`. A key freezes
when its own bytes reach the target, its own age reaches dwell, memory pressure
selects it largest-first, or it pins the oldest segment under WAL-cap pressure.
A key selected by its size target or by memory pressure freezes when staging or
upload can accept it and stays writable until then. A quiet key stays writable
when another key flushes. No file or sort may mix
tenants, tables, versions, layouts, or physical partitions.

A frozen key of at least a quarter of the hot object target is encoded and
uploaded as its own claim without a local run or merge; Forge compaction later
merges such smaller objects. Smaller members pass from immutable
Arrow through local-run preparation to Ready. `ScribeHotStage` bounded-sorts
each member into one immutable Vortex run: each bounded candidate's order is
computed from its sort-key columns alone, and each payload column is gathered
once from the candidate's source batches into the sorted output, so the
unsorted payload is never concatenated first.

The run's footer key-value metadata carries its facts, including the complete
seal key, generation ordinal, raw bytes and WAL coverage; there is no separate
per-member record file or durable per-member claim/publication lifecycle.
The table version reconstructs layout from retained native metadata, never a
copied recipe or current Blooms. The complete seal key and generation ordinal
remain distinct through live capture; two versions sharing an ordinal must
both be selected exactly once. Staging verifies checksum/schema/layout/footer,
performs a bounded read preflight, and registers the run as live-tail authority.

Staged-run and directory fsyncs are issued together, once before the WAL segment
they replace retires. Until that boundary, retained WAL protects the rows; a
crash interrupting the sync batch recovers from WAL. Retirement follows the
minimum unflushed position across all keys on the volume and requires durable
replacement custody. Direct claims retain WAL custody until publication commits
or is reconciled. Definite pre-registration failure returns to immutable Arrow;
uncertain state keeps WAL and local evidence for reconciliation. Claim records
sync at formation and commit; the lifecycle introduces no other fsync and never
uses `syncfs`. Acknowledged evidence survives a VM or host crash.

### Assembly and publication

`StagingAssembler` claims complete compatible ready runs, or a frozen key of at least a
quarter of the hot object target for direct upload, under the exact key:

```text
(tenant, table, table_version, physical_partition, node_id, writer_epoch)
```

Claims may combine compatible members across generations and shards on the same
node. The table version supplies definition compatibility; no parallel layout
fingerprint or recipe digest participates. Membership is deterministic and
durable in one claim record written and synced at formation, before merge or
upload. One member cannot be split across claims and a later member cannot
join an existing claim. The same record is written and synced at commit;
member lifecycle transitions do not rewrite durable per-member state. A direct
claim encodes and uploads its key without a local run or merge.

The Scribe persistence writer performs a bounded external merge in canonical
`PhysicalLayout` order; rows that tie on every layout key keep claim-member
order, then their position within the staged run, so the merged order is
deterministic without a per-row tie-breaker column. It closes immutable Vortex hot objects around the 512 MiB whole-file target. The claim
trigger counts raw bytes: each staged member records the uncompressed Arrow
bytes its frozen bucket held, and a key is claimed once those sum to the target,
matching how per-key flush measures size. Counting encoded bytes instead
would hold a well-compressing table until dwell. A smaller object is valid for dwell, partition close,
pressure, drain, or final residue. The 512 MiB target is independent of WAL,
active-memory and Forge output geometry.

`ScribePersistence` derives deterministic object identities and streams each
final object from the encoder into a bounded multipart upload, hashing it as it
is written; no local object file exists. A completed upload is confirmed by its
remote length; a failed or ambiguous completion fails the attempt, and the
claim retry rewrites the unpublished key. A full read-back verifies only a
committed publication found at restart. A durable publication manifest names
the file-list rows before the fenced commit; one not committed at restart is
discarded and its claim resumes from its staged runs or retained WAL. It then
atomically commits `file_list` plus lineage evidence under
the publication fence. Promotion evidence carries the same table version,
complete typed partition and exact writer-derived Iceberg `DataFile`; no
current-property reconstruction may relabel a staged output. The
`publication_operation_id` derives only from the claim ID. Uncertain publication
is reconciled against `file_list` under that original identity, never retried
as a new claim. Staged runs, or retained WAL for a direct claim, remain
authoritative until that transaction is committed or reconciled as identical.
New cuts then use the published object; existing staged-reader leases finish
before local deletion. Direct claims retain immutable live-tail rows until that
authority transition; Oracle does not scan their WAL.

A server built with the `bench` cargo feature, which only the benchmark
build enables, adds `POST /platform/benchmark/scribe/stage` (`stage_writable`,
`{"rows_staged": n}`) and `POST /platform/benchmark/scribe/publish`
(`flush_staged`, `{"claims_published": n}`). Both run this process's
production transitions for every tenant it holds, so a benchmark places its
fixture without waiting on key dwell or retention. They are serialized per
replica, require the platform administrator's `tenant_suspend` permission, are
audited as `platform.authz` without blocking, and are not OpenAPI operations.
A shipped server has neither route.

### Live tail, recovery, and shutdown

Every local path a node owns derives from its one exclusively locked
`WYRD_BIFROST_DATA_DIR` root, so no two live processes share a WAL identity.
Oracle never opens another node's local path and does not use WAL as its normal
query source. Scribe executes authenticated local DataFusion scan fragments
over active, immutable, or staged rows and streams Arrow batches through the
existing peer protocol. Projection, predicate, physical partition,
writer epoch, deadline, and cancellation are enforced. A live snapshot is
shallow references to rows the Scribe already holds, so it carries no batch or
byte limit; the query's execution memory pool governs what execution retains.
Open fragment streams own their source references until completion or drop; no
independent tail timeout can end an otherwise active query.

Startup replays the volume WAL, mapping recorded shard IDs onto the running
count, validates staged runs and footer metadata, and joins durable claim
records to runs to rebuild source and claim indexes. A run named by no claim
is Ready; a claim without a commit resumes under its original identity.
Uncertain publication is reconciled against `file_list` using the
claim-derived `publication_operation_id` before opening admission. Unknown codec/table
versions, unmappable legacy evidence, checksum mismatch,
contradictory lineage or ambiguous authority fail closed. WAL SLICE and COMMIT
bind the same table version and retain per-attempt CRC, ordinal/count, terminal
and payload/WAL integrity checks; COMMIT binds each slice's ordinal, length and
XXH3-128 payload digest. No recipe JSON travels in either record.
A cold retry may leave a complete provisional attempt with different geometry.
The durable fence's canonical coordinates select the accepted attempt;
noncanonical attempts for that spent ID restore no rows. Do not reject those
attempts solely for differing cross-attempt geometry before consulting the
fence. Contradictions at canonical coordinates still fail closed. WAL-dependent
recovery requires committed acceptance authority: a confirmed never-accepted
attempt restores no rows, including a complete provisional attempt or another
pod's losing retry. This deliberately gives up opportunistic unfenced salvage;
the producer must retry, and can lose never-accepted data if it cannot. Accepted
writes remain recoverable even when their response was lost. Unavailable or
contradictory authority fails closed rather than being treated as missing.
Independently staged/published data restores from its own durable records after
receipt expiry. Load the safe frontier below before interpreting missing receipts,
so expired winning fences cannot resurrect old losing attempts. No abort record,
truncation workaround or second per-batch replay ledger is introduced.

A volume writer keeps up to two retired WAL files and overwrites them as its
next segments, so appends reuse allocated blocks rather than growing a file.
Every record carries its segment's sequence tag; a record left from a file's
earlier use therefore reads as the end of the segment, and an acknowledged
COMMIT beyond it fails replay closed. The volume WAL directory holds recovery
metadata for per-seal-key watermarks in that volume's WAL coordinates, at or
below which replay skips covered records. Footer coverage and claim commit records supply replacement-custody evidence; fold
that coverage into the volume's recovery metadata before deleting its
supporting evidence and at startup before replay. A replay retirement folds
its watermark before its segments retire. Watermarks never mix volume streams;
shard remapping does not change recorded WAL coordinates, and `file_list` rows
carry no shard.
Because SLICE and COMMIT records share one sync, a crash may leave a complete
but invalid record in the volume's unsynced tail. Replay ends that stream's
chain at the first such record in its last segment, as it does a torn tail,
only when durable fence/checkpoint authority establishes that no acknowledged
COMMIT depends on that tail. Receipt expiry must preserve this check through
the safe frontier below. A bad record preceding an acknowledged COMMIT, in an
earlier segment, or without sufficient recovery authority fails closed.

### Receipt handoff and cleanup

The volume WAL recovery metadata additionally holds a monotonic recovery-safe
frontier qualified by node, writer epoch and volume stream. It covers a
contiguous prefix of closed segments only after every accepted batch touching
that prefix has all its slices in durable replacement custody: synced,
validated, recoverable staged runs or committed/reconciled publication. Crossing
batches, earlier gaps and unresolved ownership block advancement. Persist this
frontier through the existing atomic recovery-metadata mechanism before
receipt deletion or disposal of its supporting evidence. Per-seal-key maxima, file absence and
successful retirement calls are not proof of a safe volume-stream prefix. Replay,
run/claim cleanup and torn-tail checks retain the evidence needed to
protect acknowledged data after individual receipts disappear. Offline streams
never acquire a frontier by timeout.

One bounded background Scribe cleaner per process, on the existing runtime,
receives coalesced custody/count wakes and periodic age wakes. Missed notifications
are recovered from durable state; full channels cannot block ingestion. Tenant SQL
deletes in bounded batches only when a receipt is outside recent age/count history
and its current canonical volume-stream terminal COMMIT segment is at or below that
stream's persisted safe frontier. Recheck canonical coordinates so a stale candidate
cannot delete a replacement acceptance. The volume writer, shard loops and ACK
never await cleanup or run its SQL; Forge does not own receipt cleanup.

The existing admission owner checks local cleanup health, alongside existing
workload, memory and in-flight pressure. Startup is cleanup-unverified:
reconstruct durable ownership including the stable node's retained epochs and finish
an initial due-work sweep before fresh write admission. Each sweep captures finite
scope and a PostgreSQL-time policy cutoff, then reconciles every safely eligible
receipt at that boundary. Only confirmed completion of the entire captured scope
publishes coverage; ambiguous SQL requires reconciliation. Empty eligible scope is
success, and recovery-pinned receipts alone are not cleanup failure.

SQL failure/ambiguity or stale completed coverage makes new admission retryable-busy.
The bounded progress deadline follows the private periodic cadence; freshness is
anchored to the sweep boundary, not the completion time of an arbitrarily old sweep.
Heartbeats and partial DELETE progress cannot renew health; hung/exited workers must
also become stale. Already admitted writes may finish under existing in-flight bounds.
Reads, visibility, unrelated workloads, staging, recovery and cleanup stay usable;
do not poison memory accounting or process readiness. A current sweep completed within
its deadline restores admission subject to normal pressure. The request adds only a
local check, never a cleanup query, durable write or sweep wait.

This prevents indefinitely continuing acceptance while cleanup fails or falls behind.
There is no independent receipt quota or credit ledger, and no instantaneous row-count
or physical PostgreSQL-byte ceiling: recovery pins and pending sweeps may exceed the
recent-history limit, and physical reuse depends on vacuum. Cleanup failure can pause
fresh writes while INSERT still works. A permanently abandoned node's local-only
accepted custody requires recovery or an explicit decommission/data-loss decision,
never expiry by timeout.

Shutdown closes admission and mailboxes, drains submitted volume-writer work,
freezes nonempty keys independently, and stages immutable ownership within the
server deadline. It publishes nothing: staged members below their object target
stay staged, and the next process on that staging volume restores and publishes
them. Unsettled work retains exact replay evidence. Shutdown never deletes WAL
or staged files merely to meet a deadline.

### Ingress accounting

The persistence CPU lane meters each frozen generation before encoding: meter
version 1 counts logical bytes of accepted values (declared widths, content
lengths, expanded encodings, compact canonical Variant JSON of the
reconstructed value, shredded or not) by UTC
`wyrd_ingested_at` hour and closed source. Preserve acceptance time per distinct delivery for intra-hour price and grant changes. Count replay once and identical new deliveries independently. Platform bookkeeping and the usage
table itself are excluded, and so are `bifrost.storage.objects` and the
standalone object content it records: object content is retained storage,
never ingress. A retained Gateway capture object is a `gateway_capture`
inventory fact recorded by the shared storage boundary when a call writes it,
with that call and digest as its intake; a call that finds the identical bytes
already stored writes nothing and records no fact. The append path gains no traversal,
lock, send, WAL field, SQL or wait.

The summary is stored in the staged record (`usage`, absent for records staged
before metering, which add no backfill) and so survives WAL retirement and
restart. A claim combines its members' summaries once. After hot publication,
Scribe submits that combined summary directly to append-only
`bifrost.system.usage_hourly` under a deterministic delivery id derived from
`(tenant, node_id, writer_epoch, wal_lsn_min, wal_lsn_max)` and awaits Scribe's
existing group-commit acknowledgement and batch-id fence before retiring
`StagedHotSourceRecordV1`. Crash recovery replays unretired staged records
under the identical delivery id. Compaction and other rewrites never emit new
ingress, and `usage_hourly` uses Forge's existing lossless bin-packing. No
PostgreSQL usage queue tables (`usage_contributions`, `usage_deliveries`,
`usage_projection_state`) or projector loop exist. Each active Scribe node
publishes its `oldest_unemitted_usage_at` watermark on `vala.cluster_nodes`.
Separately, for real-time `bifrost_ingress` budget enforcement, each pod
increments an in-memory per-tenant `(day, month)` counter on Scribe's first
durable commit and syncs its absolute `server_id` totals every 5–10s to
`wyrd.tenant_ingress_budget_usage`. Real-time ingress budgets use a provisional
column-metadata estimate at first durable commit, reconciled per UTC period
against canonical metering on the persistence CPU lane, without traversing
accepted values on append.

`bifrost.storage.objects` records confirmed standalone physical effects
(`<tenant_uuid>/{cards,evidence,rum}/...`) for Card/File lookups and physical
audit. The same inventory records Bifrost data and metadata effects under
separate origins excluded from standalone charges. Neither reports nor budgets scan
`bifrost.storage.objects`. The background inventory pass verifies current
capacity against physical listings and operational Bifrost bytes against
file metadata. Only that owner updates `wyrd.tenant_storage_summary`.
A later inventory proves current capacity, never a missing lifetime.

For standalone storage, integrate confirmed sizes over half-open lifetimes
by tenant, backend and physical key. Replacement ends the old size. Only
physical deletion closes the last interval. Unfinished uploads and shared
references add nothing. Intersect each lifetime with each UTC hour using
checked integer byte-microseconds. Retain original acceptance times across
intra-hour pricing changes. Bifrost files incur no separate storage charge.

Register producer incarnations before effects. Prove ordered coverage through
each closed hour, including idle time. A stale heartbeat proves no progress.
Publish all origins including zero together in one tenant/hour revision of
daily-partitioned `bifrost.system.storage_hourly`. Retry with the same delivery
identity. Corrections supersede whole revisions. Never sum revisions or
extrapolate an hour from an end snapshot. Do this work off the request path.

`UsageReports::read` authorizes `usage:read`, reads `accounting_start`, the
Scribe ingress watermark, `retained_from`, `wyrd.tenant_storage_summary`, and
its SYSTEM principal with the month's pricing revision from PostgreSQL, and
resolves one restricted system read over `bifrost.system.usage_hourly` and
`bifrost.system.storage_hourly`. It then runs two strictly range-bounded Oracle
aggregates in parallel over `[max(from, retained_from), to)`: grouped ingress
sums from `usage_hourly` and reconciled standalone storage-time from
`storage_hourly`. `storage` is read in O(1) from `wyrd.tenant_storage_summary`.
A range `[from, to)` is final (`provisional: false`) only when `to <= now`, the
ingress watermark `>= to`, and `reconciled_through >= to` with continuous proven coverage.
Ambiguous, conflicting or missing priced facts withhold that category and
the total. Calendar estimates use actual calendar duration. Hosted
[subscription settlement](wyrd-design.md#hosted-subscriptions) uses its own
anniversary boundaries. A range of exactly
one UTC calendar month with a pricing revision in effect at its start also
carries `estimate`: the base fee, ingress overage above `included_bytes` at its
`ByteRate`, and standalone storage-time overage in GiB-months of the full
calendar month, each exact and rendered with 12 fractional digits, truncated.
An unpriced category charges zero; any priced category whose usage is
incomplete (predates `accounting_start`, clipped by `retained_from`, or missing
reconciled storage hours) is `null`, and so is the total. `usage_hourly` and
`storage_hourly` declare tenant-owned expiration with a 13-calendar-month
default and minimum, and Forge removes whole daily partitions past the cutoff.

## Query: Oracle

### Immutable planning and source authority

Oracle authenticates and authorizes the request, validates read-only SQL,
acquires the read-audit durability boundary, pins the published cut, discovers
relevant online Scribe routes, builds one optimized logical and physical plan,
admits resources, and streams one terminal-safe result. DataFusion providers
receive the pinned files and selected Scribe live sources. Tenant authority is
installed before plan decode or source IO. Every source is read under its own
metadata and projected onto the table's current schema by field id: the
Iceberg scan binds the current schema rather than the snapshot's, Vortex
columns resolve by field id, file pruning is re-planned against each file's own
schema, and the live tail carries the required fields so memtable rows admitted
under an earlier table version project by id. A column a source predates reads
null,
so filters on it stay exact. Where a file column differs from the table
column only in field metadata, with the same scalar Arrow type and no
extension type on either, the adapted predicate references the file column
bare instead of casting it, so an `IN` list of any length or a null test
still prunes by statistics and Bloom filters; projection still adapts the
column to the table field. There is no caller-selected source
mode, freshness policy, or query class.

Oracle plans every query once through the pinned `datafusion-distributed`
planner and derives its admission and terminal path from the returned physical
root:

- **Interactive** is selected for a normal DataFusion physical root and keeps
  protected capacity for low-overhead, high-throughput reads.
- **Analytical** is selected for a
  `datafusion_distributed::DistributedExec` root and executes its streamed
  stage graph across authenticated Oracle peers.

Oracle maintains no operator allowlist, candidate heuristic, second physical
build, or pre-selection fallback. The pinned planner decides whether useful
network boundaries survive; its registered codecs and workers decide what the
integrated system can execute. Planning, codec, and worker incompatibilities
return a stable structured failure. Representative end-to-end queries prove
scan/filter/projection, grouped aggregation, join, sort/limit, exchange, and
spill behavior without claiming exhaustive operator coverage.

A Service-scoped read (saved analytics executed against one exact Service
version or one Service family) carries a resolved population. Before
optimization Oracle places a filter directly on every scan, including scans
inside views, joins, CTEs and subqueries. For an exact version, a row belongs
when its `workload_card_uid` is the exact Service UID or its
`subject_card_uid` is one of the Service's directly declared exact component
UIDs, applied as one predicate over whichever of the two columns the table
carries. For a family, a row belongs when its `service_name` is the recorded
Service name, whatever its version. A scan of a table without the
population's column refuses the whole read with
`WYRD_VALA_400_QUERY_POPULATION_UNSUPPORTED` rather than returning unscoped
rows. The filter only narrows what table
authority and verification row visibility already admit; caller SQL cannot
widen it, and a read without a population is unchanged.

A query request may set `row_limit`, `1..=u32::MAX`. After the restrict passes
and before optimization Oracle places it as the plan's outermost limit, so the
optimizer folds it into a sort's TopK and a smaller authored `LIMIT` still
wins; the read produces at most that many rows and never fails as too large
for it. `max_rows` still bounds what a collecting client accepts.

### Variant SQL

Every Oracle session — leader planning, admission execution, follower,
analytical leader, analytical planning, and distributed worker — is built with
`DataFusion`'s default features, which include the fork's `variant` feature:

- `v -> 'key'` and `v -> n` return the Variant at an object key or array index,
  or null when absent; chains such as `attributes -> 'http' ->> 'route'` follow
  nested keys.
- `v ->> 'key'` and `v ->> n` return the same value as text: a string as
  itself, any other non-null value as its JSON text, and SQL null when absent or
  JSON null. Its result casts to numeric, boolean, and timestamp types with
  ordinary SQL cast semantics.
- `parse_json(text)` returns the Variant for JSON text and fails the query on
  invalid input; `try_parse_json(text)` returns null instead. `to_json(v)`
  returns a Variant's JSON text.

`->` and `->>` apply only to Variant operands; a JSON text column is queried as
`parse_json(column) ->> 'key'`. `->` plans as `variant_get` and `->>` as
`variant_get_text`. Struct access stays DataFusion's exact `s['field']`
`get_field`. Every Variant result keeps the `arrow.parquet.variant` extension
on the wire. Wyrd adds no Variant function, planner, or file adapter: queries
use the fork's Variant feature as-is, so a Variant evaluation failure is the
generic `WYRD_VALA_500_QUERY_EXECUTION_FAILED`, and peers agree on function
semantics through the pinned fork revision.

### Nested-field reads

When every use of a Struct or Variant column in a query's projection and
filter is a literal path — `s['a']['b']`, `v -> 'a' ->> 'k'`,
`l[i]['f'] ->> 'k'`, or such a path on an `unnest(l)` output — each Oracle
reader decodes only that path's leaves. A Struct path reads its field's leaves; a shredded Variant path reads its
`typed_value` subtree, omitting `metadata` and its path-local residual `value`
when file evidence proves the residual is all-null for every selected span (and reading
`metadata` and `value` otherwise); a List element path reads those leaves of
every element. Sibling leaves are not decoded. A query
that uses the whole column, or a path a file did not shred, reads the whole
root, with the same result.

Hot objects and published files read through one per-file read plan built on
Vortex nested projection, predicate evaluation and statistics pruning, so leader, follower, interactive, and analytical scans cannot drift.
Struct access stays exact `get_field` and Variant access stays semantic
`variant_get`. A literal comparison, `IN`, or null test on such a path filters
while decoding. It skips spans only when a Variant path's
residual is all-null and its type matches, or a Struct field's statistics are
complete; otherwise the predicate is evaluated on the decoded values.

### Distributed analytical execution

The analytical path uses streamed exchanges parameterized by DataFusion
`Partitioning`. It adds no materialized shuffle service, independent scheduler,
or query-job subsystem. Every stage assignment travels in a versioned, typed
peer context that binds:

- tenant and permission digest;
- public query, DataFusion query, stage, task, and attempt identities;
- pinned snapshot and fragment digests;
- leader and worker fences and audience;
- request digest and absolute deadline.

The context is unsigned. Peer mTLS with the fixed `wyrd-peer` cluster identity
is the only peer authentication and completes before the bounded first frame is
accepted. The receiver compares every context field with its own state: its
node identity and fence, the exact bytes received, and the expiry, which is an
admission window rather than replay state. A compromised cluster member is out
of scope. Claims and body digests are verified before lazy plan decode, task
cache lookup, provider creation, or source IO. Every worker replaces its
process runtime with the exact query-admitted `RuntimeEnv`, `MemoryPool`, spill
cap, cancellation token, and deadline.

A follower never outlives its leader. The leader's stream owns every grant a
follower holds for its graph: slot unit, memory, spill charges, query runtime
and spill directory, task cache entries, and structured tasks. A follower
takes no capacity before it accepts that stream. It admits the graph when it
accepts the leader's stream, beneath its own local capacity root, or refuses
at once with retry timing when full. No pending reservation, reservation
expiry, or reclaim-by-timeout exists. When the leader stream completes, fails,
is cancelled, or is dropped, or the deadline passes, the follower cancels the
graph immediately and releases every owner inline, without waiting for nested
children still being torn down; a late child returns its bytes through the
shared memory root as it frees them. Nothing waits for a later request or
timer to reclaim it.

Exchange buffers draw from the same finite query-owned memory pool as the
operators; they are not precharged into a predicted child allocation. Before
dispatch, Oracle enforces its configured selected-worker limit, admitted
tasks/partitions, and Wyrd-owned admission queue and slots with checked
count/range arithmetic. Dependency-owned exchange queues retain
their pinned byte backpressure without a Wyrd item-count guarantee. Oracle does
not claim to predict every dependency allocation or transient encoded-message
byte. Follower spill is capped by the follower's own query runtime and
charged to its node's process scratch ledger.
Memory-pool, transport, or scratch exhaustion is typed and releases all memory,
scratch, slot, task, cache, and transport owners exactly once when the graph
ends, without waiting for nested children still being torn down: a late
child returns its bytes through the shared memory root as it frees them, and
the query's memory view poisons the governor only when it is dropped still
holding bytes. Cleanup failure is never reported as a successful release:
the remaining graph stays observable to the owning supervisor, the node does
not claim a clean terminal state, and readiness or shutdown evidence surfaces
the failure.

One pinned published cut, one discovered live route set, one deadline,
cancellation tree, and execution attempt bound the complete stage graph. Head
cancellation stops and joins every descendant.
Analytical selection binds the logical query to exactly one distributed
attempt: after selection, peer transport close, reset, availability timeout,
authentication, authorization, tenant, digest, protocol, resource, corruption,
cancellation, deadline, and execution failures are all terminal. Oracle does
not construct a successor attempt, does not rebuild the stage dependency
closure, and does not fall back to Interactive. A caller that receives the
failure terminal may submit a new logical query. Retry remains a property of
unrelated Scribe, catalog, and Forge protocols, not of a selected Analytical
query.

Result frames carry query and attempt identity and are followed by one explicit
success, degraded, or failure terminal. Bounded transport buffers provide
backpressure but never spool the complete result. A caller may process frames
incrementally, but the result is usable only after a valid terminal; frames
preceding a failure terminal are invalid as a complete query result. Frames
that do not match the owning attempt identity are rejected before egress.
Protocol duplication is forbidden, and source selection is validated before
execution, so publication overlap never duplicates a row across published and
live sources.

### Admission and memory

Interactive and Analytical paths have separate queues and slot counters.
One atomic aggregate check prevents their combined occupancy from exceeding
Oracle capacity. A configured Interactive slot floor cannot be borrowed by
Analytical work; Interactive work may use idle unreserved capacity. Both paths
share the one governed Bifrost memory root, one scratch root, and one
leader/peer capacity counter.
`QueryClass` is derived from the one returned physical root and is never a
caller-controlled hint.

Local capacity is pod-local and is derived from this node's own CPU and memory,
never from a cluster-wide quota. Total slot units default to the smaller of two
units per effective CPU and the Oracle memory budget divided by the 32 MiB
working set a unit represents; an explicit operator limit replaces that
derivation outright. The resulting total splits once at boot into
`interactive_floor_units + analytical_max_units`, one unit for the Interactive
floor and the remainder for Analytical. `analytical_max_units` of zero is valid
on a single-unit pod: its Analytical admission is refused immediately rather
than queued forever.

Within each path, queries are FIFO per tenant and tenants are selected by
weighted round robin. The arbiter first fills the protected Interactive floor,
then assigns unreserved capacity to the oldest eligible path head while
preserving tenant rotation. A continuously ready path cannot be skipped
indefinitely, and Analytical work never consumes the Interactive floor.

Slots admit; the actual grant sizes only the execution memory ceiling. A slot
unit represents the 32 MiB working set used to derive local capacity; it is not
itself charged as resident query memory. Concurrency is governed by slot units,
actual cooperative reservation by the shared memory root, and spill by the
bytes actually written, capped per query and charged to the process scratch
ledger. Every query charges exactly one unit on each
node it runs on, whatever its class: an Interactive query on its leader, and an
Analytical query on its leader and on every participant whose leader stream it
has accepted. The class decides only which capacity rules apply, never the
charge, and a participant's charge therefore carries no demand of its own. A query-local memory ceiling
and a per-query spill cap are derived once at admission:

```text
grant = clamp(bifrost_budget / 2, 256 MiB, bifrost_budget)
spill_cap = scratch_limit / 2
```

Neither is divided by concurrent load: concurrent queries compete in the
shared root, which refuses growth once they fill it, and in the process
scratch ledger. Both are non-reserved per-query ceilings held for the query
lifetime and never recomputed under running operators; an idle or unspilled
query holds neither memory nor disk. Every leader
and follower query receives a private view over one process-wide Oracle memory
root, never an independently sized pool: the view refuses growth past that
query's own ceiling, and the root's single tracked spill-fair pool, bounded by
the shared Bifrost memory cap that Scribe, Forge, and in-flight transport also
charge, arbitrates what all live queries hold together. No role holds a fixed
share or a precharge. An Oracle-serving node's Vortex metadata cache and
warehouse byte-range cache have byte ceilings, `metadata_cache_bytes` and
`data_cache_bytes`, not reservations: each cached entry is charged to the
Oracle memory root at its retained size while anyone holds it, so an empty
cache withholds nothing, and an evicted footer or range a scan still holds
stays charged until its last reference drops. An entry the root cannot cover
is not cached, so cache growth never displaces active work. A zero ceiling sets up no cache. `metadata_cache_bytes` defaults to a twentieth
of managed memory within 32 MiB..512 MiB (explicit 1 MiB..1 GiB) and may not
exceed an eighth of managed memory; `data_cache_bytes` defaults to an eighth of
managed memory within 32 MiB..8 GiB (explicit 1 MiB..8 GiB) and may not exceed
a quarter of managed memory.

The byte-range cache keeps the exact byte ranges Oracle scans read from
warehouse objects, which are written once under unique names and never
rewritten, so a cached range never goes stale; staged scratch objects are read
uncached. A scan answered from the cache still counts the bytes in
`bytes_scanned`, and before its first cached range of an object it confirms the
object exists, so a pinned object that vanished still fails the attempt as a
stale object rather than being answered from memory. An idle role holds
nothing, and every charge returns when its owner ends. Aggregate governed reservations therefore cannot sum above
the Bifrost cap.

The cap composes under the process plan. Process memory is the host's
physical memory as `sysinfo` reports it, the same way on every platform, and
`WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES` may only lower it. `wyrd-server`
keeps at least 1 GiB of that limit outside the process memory ledger
(`WYRD_SERVER_MEMORY_MIN_BYTES` raises the minimum): the baseline for
server and dependency allocations no ledger tracks, accounting headroom
rather than preallocated memory. The process memory ledger is the limit less
that minimum, and hosted verification, buffered request bodies, and the
Scribe outbox's admitted writes, from staging until written or lost, charge
the same ledger while they use it
([Agents, tools, and workspaces](wyrd-design.md#agents-tools-and-workspaces)).
The Bifrost cap defaults to the whole ledger, and
`WYRD_BIFROST_MEMORY_LIMIT_BYTES` may only lower it. Governed Bifrost growth
is charged to the ledger as it happens, so memory one capability does not
hold is usable by the others; growth past what they leave free is refused
like growth past the cap. A plan that cannot leave both the minimum and a
positive Bifrost cap fails boot, so an 8-GiB host defaults to a 7-GiB ledger
and cap. Every Wyrd pod has at least 4 GiB of memory; boot refuses a memory
budget, detected host memory lowered by any process ceiling, below that floor, so the smallest supported pod has a 3-GiB cap
and a 1.5-GiB query grant.

Each process resolves one immutable resource configuration at startup, before
any consumer starts, from its own observed CPU, memory, and scratch, never a
peer's. CPU `C` is `std::thread::available_parallelism`, and
`WYRD_BIFROST_EFFECTIVE_CPU` may only lower it. Scratch is the data-root
filesystem's available space less a 256 MiB free-space floor, and
`WYRD_BIFROST_SCRATCH_LIMIT_BYTES` may only lower it; Oracle spill, Forge
spill, and hosted verification workspaces all live on that filesystem and
charge its one process scratch ledger. A ceiling above its observation
leaves the observation. An unavailable observation, a zero ceiling,
overflow, or a plan that cannot fit its baseline fails readiness; nothing
guesses capacity. Processes sharing a host
or filesystem must each be given non-overlapping memory and scratch ceilings:
host memory and free space cannot assign disjoint budgets, and no process
coordinates its plan with another. Scribe, Oracle, Forge, storage, transport,
and hosted verification size themselves from that configuration or a
capability derived from it; none probes the host. Omitted Scribe coordination, ingress, and persistence worker
counts derive from `C` (`B = max(C - 2, 2)`: ingress `max(B / 3, 1)`,
persistence `max(B - ingress, 1)`, coordination `max(C, 2)`); an explicit
worker count keeps its value. The process Scribe outbox does not scale with
`C`: it runs four slice writers and four ordered lanes per tenant, with eight
concurrent frame deliveries per writer and 32 across the process. Queue capacities, database pools,
WAL IO, and Scribe shard counts do not scale with `C` either. Startup logs the resolved
configuration, its sources, explicit overrides, and queue limits, and
`wyrd_process_resource_plan{resource}` publishes effective CPU, memory limit,
managed memory, and scratch limit. Usage and pressure counters stay live;
only the configuration is fixed. CPU has no ledger. Oracle slots and Scribe and
Forge worker counts keep their own CPU-derived bounds, and Scribe CPU jobs,
Oracle and Forge execution, including spawned parallel work, also take one of
the process's `C` shared CPU lanes per running poll or job, with gateway and
hosted verification work ([Agents, tools, and workspaces](wyrd-design.md#agents-tools-and-workspaces)). A lane is never
held across IO, admission, or persistence waits.

Only fallible cooperative reservation is hard-limited. Growth DataFusion does
not let fail is still real memory, so it is charged to an explicit process
headroom counter and to the process memory ledger, which makes later fallible
growth refuse sooner. Dependency allocations outside cooperative reservation
fall in the server minimum; the pool is the Bifrost safety boundary, not a
guarantee against operating-system OOM.

Query parallelism comes from CPU and scanned bytes, not memory. The node's
effective CPU and the pinned input's locality cap it:
`cpu + (4 * cpu - cpu) * (1 - local_ratio)`, never below two, where
`local_ratio` is the pinned bytes held in the local hot tier. Before physical
planning, the Oracle leader narrows that cap to the bytes the query scans: one
partition per started `WYRD_BIFROST_ORACLE_PARTITION_SCAN_BYTES` (24 MiB by
default), at least one. Scanned bytes are measured by one owner,
`scan_sizing::ScanSizer`, on every tier: the query's projected columns in the
units its filters cannot rule out by their recorded bounds, counted in decoded
bytes. A Vortex unit is a prunable span of a published file, hot file, or staged
run, counted by its recorded uncompressed column sizes (a file whose
footer cannot be read counts its size on disk); a memtable unit is an append
batch, counted by each column's Arrow data, recorded once at append so sizing
adds stored numbers. Oracle sizes published and hot
files; each Scribe reports its memtable batches and staged runs for the same
columns and filters, and its follower sizes its memtable leaf from the batches
it actually keeps. Neither the grant nor the pinned file count changes it.
Where the rule cannot apply (a filter conjunct that does not plan, a footer
not read, a batch column without a recorded size) sizing counts it in
`bifrost_scan_sizing_fallback_total{reason}`; Oracle counts the scan units it
sized in `oracle_query_row_groups_sized_total`, read beside
`oracle_query_row_groups_scanned_total`, and the query capacity benchmark
flags a window where either diverges.

Because the class is read from the physical root, it follows from this count:
a single-partition plan has no exchange for the distributed planner to cut, so
a point lookup or small scan runs Interactive, and only a scan large enough to
earn several partitions can plan Analytical. Distributed-path journeys set the
partition bytes to one, so their kilobyte tables plan the shape a
production-sized table does. Batch size and join preference are the
`DataFusion` defaults. Oracle retains the planning `SessionConfig` with the
single physical root. The actual grant supplies only the query-owned
`RuntimeEnv`, its `MemoryPool` ceiling, and a per-partition sort-merge
reservation of half the grant's partition share, capped at the `DataFusion`
default so a spilling sort can always merge; it does not reshape or rebuild
the physical plan.

Pinned published and hot scan leaves honor that partition count. The pinned
files are laid end to end and cut into equal contiguous byte ranges, one per
partition. The Vortex scan uses the assigned file ranges to cover each pinned
row exactly once across all partitions.

Operators and exchange consumers share that issued query ceiling without
separate sublimits. Admission refuses before dispatch when checked graph counts
exceed their finite configured limits. Allocation or
transport refusal after admission is a typed query-resource failure and
cancels the full query; it never borrows from another query's ceiling. A
refusal names the requesting consumer and the pod's largest holders. Spill
is charged separately because it consumes real disk.

Every session that can spill, whether the leader, a leader-local live
fragment, or a remote Oracle follower, spills only into its node's governed
Oracle spill directory under its query's spill cap; the leader and its live
fragments share one runtime and therefore one cap. Each byte is charged to
the process scratch ledger before it is written, so Oracle, Forge, and hosted
scratch together never exceed the scratch limit, and a write the ledger
refuses fails the spill rather than the disk. A spill file's charge returns
only after the file is deleted; a file that survives deletion stays charged
for the process's life, and the next boot's prefix cleanup removes it. A
Scribe follower owns no Oracle spill directory and runs with spill
disabled. Spill merges keep
`DataFusion`'s default fan-in: the per-query memory limit is the only memory
bound, and a sort or merge that needs more non-spillable memory than that
limit fails the query with the typed `QueryResourcesExhausted` error. Oracle
never guesses data shape to avoid it.

Tenant fairness is owned separately by per-tenant FIFO and weighted
round-robin admission, scheduled pod-locally: tenant slot caps are local
scheduling caps rather than cluster quotas. Grants are tenant-blind.

Busy slots are ordinary saturation, not overload. An authorized, executable
query waits for a slot in the tenant-fair queue, which holds at most 1,000
waiting queries per Oracle node across both classes; running queries hold no
waiting place. Both classes share one timeout policy: a one-hour maximum queue
wait (`WYRD_BIFROST_ORACLE_MAX_QUEUE_WAIT_MS`) and a two-hour default total
deadline (`WYRD_BIFROST_ORACLE_DEFAULT_QUERY_DEADLINE_MS`) that a valid caller
`deadline_ms` replaces. A waiter stops at the earlier of queue entry plus the
queue limit and the leader's total deadline, with `QueryTimeout`; queue wait
consumes total time and dequeue starts no new timer. Only the 1,001st waiter is
refused, immediately, with the retryable `QueryQueueFull`
(`WYRD_VALA_429_QUERY_QUEUE_FULL`, reason `queue_full`); nothing ahead of the
queue reserves or waits for a place. A
class with no executable capacity on the pod is refused immediately. Public
HTTP queries bypass the server's global load-shed and request-concurrency
layers so they reach this queue; gRPC reaches it directly.

Snapshot preparation has no admission gate of its own. One tenant-scoped
autocommit statement on the bounded runtime PostgreSQL pool, binding its own
tenant, resolves every referenced table and returns each catalog metadata
pointer with its hot rows. The statement is read-only: it takes no lock,
writes no row, and nothing is released at the query's terminal. Oracle serves
cuts from a cache kept fresh by the `bifrost_cut` notification channel; it
serves cached cuts only while listening, and a query never accepts a cut
older than its own deadline bound. The cache is not trusted for correctness:
the statement also returns each table's definition version/reference and its
per-node publication revisions from
`vala.bifrost_table_publication_revisions`, which a `vala.file_list` insert
trigger advances in the publishing transaction, and live-source selection
validates the cached cut against the revisions Scribes report. A warm query
therefore issues no catalog statement. An identical replay inserts no row and
advances nothing, a rolled-back publication leaves the revision unchanged,
and a restarted Scribe loads its node's revisions before serving captures. Oracle
then reads the selected metadata documents directly and concurrently; a
document missing after a catalog move reacquires the whole cut once, and a
second `NotFound` is terminal. All of this waits within the leader deadline,
which is capped at `max_query_deadline_ms` (default 6 h); Forge's snapshot
retention, never a per-query SQL record, keeps snapshot/data objects readable.
The same cut retains in-memory definition pins through the existing owner;
root-aware metadata cleanup protects them separately from snapshot visibility.
Pin/source binding must not combine one version's schema with another's layout.

Every query carries one execution profile, the analog of `ClickHouse`
`ProfileEvents`. The leader's own steps — `cut_read`, `cut_materialize`,
`scribe_listing`, `provider_setup`, `physical_planning`, `admission`, and
`audit_bind` — are `DataFusion` `Time` metrics timed with
the same scoped guards operators use, `selection_retries` counts selections
discarded by validation, and every operator of the executed root
contributes its own `DataFusion` metrics. The profile is emitted once, after
the leader settles every descendant fragment, as `oracle_query_profile_nanoseconds_total{event}`,
`oracle_query_profile_count_total{event}`, and `oracle_query_profiles_total`,
with events named `Oracle.<step>` or `<operator>.<metric>`, plus one DEBUG
event per query. Operator times sum across partitions, so they are not wall
time; total Oracle time is `oracle_query_duration_seconds`.
Remote peer work reuses one authenticated channel per ready peer incarnation and
endpoint; a changed fence or endpoint connects anew and never inherits the
prior peer's channel. A live leaf profiles `fragment_open_time`, connect
included, and `fragment_wait_time` spent awaiting remote frames; both sum
across its partitions.

An Analytical leader selects at most `max_workers_per_query` remote workers from
the pinned eligible cut, rotating the starting position by the attempt identity
so selection is deterministic, stable across re-projection of the same roster,
and spread across attempts. Only selected workers admit resources, receive
requests, or affect the result; a selected worker that refuses its leader
stream fails that attempt before rows, and only the leader may retry it within
the same query deadline; an unselected replica is absent from the cut
entirely. Memory governance protects
stability; pruning, vectorization, layout, and IO efficiency determine latency.

### Read audit and terminal contract

Oracle read decisions use the one process Scribe outbox. After admission the
read-decision event is staged without waiting; the outbox writer submits it to
Scribe as a `bifrost.system.audit_log` row in a per-tenant batch, like every other
audit event. Rows are not held for that write; a retryable failure is logged,
counted through `outbox_write_failures_total{outbox="scribe"}`, and retried with
the identical batch, and a terminal rejection is logged, counted through
`outbox_events_lost_total{outbox="scribe",reason="rejected"}`, and consumed. The
`outbox_pending{outbox="scribe"}` gauge reports writes the process still owns
before Scribe acknowledges them or their loss is counted, and shutdown drains
the outbox to its deadline. One logical query produces one read-audit event; distributed stages
produce none. An Interactive event records `Local` execution on one node; an
Analytical event records `Distributed` execution over every Oracle in the
frozen participant cut, leader included, with the followers as its workers.

Query streams are length-delimited, terminal-safe frames. A full queue before
framing is `QueryQueueFull`; any other admission refusal before framing is
`QueryAdmissionRejected`; governed memory, scratch, or
exchange exhaustion after framing is `QueryResourcesExhausted`. Cancellation,
deadline, peer loss, and execution failure have typed terminal outcomes. A
stream never represents partial rows as success.

The deadline and cancellation race the execution's polls, so execution must
yield. DataFusion makes only leaf scans cooperative; a join emitting from
memory above drained scans would otherwise stay ready and let an aggregate
consume it inside one poll. The Oracle session template's `YieldingJoins`
physical rule therefore wraps every cross, nested-loop, hash, sort-merge and
symmetric-hash join in DataFusion's `CooperativeExec`, so each join returns
`Pending` once the task's budget is spent, the deadline and cancellation are
observed, and a dropped stream stops it. Every Oracle session and every
shipped fragment carries the wrapper; results are unchanged.

A query failure carries the same complete derive-backed catalog problem, code
and details, whether it occurs before the first frame or after rows were sent,
in Interactive and Analytical execution over HTTP and gRPC. The failure
terminal holds that problem, every SDK raises it unchanged, and collecting a
result returns no partial rows. Distributed workers forward an execution error
only as text, so a catalogued Oracle error crosses as its tagged serde form
inside the existing external `DataFusion` error, and the coordinator
reconstructs it in one place before mapping the failure; no failure is
classified from its human message. Only a failure with no catalog identity
becomes `WYRD_VALA_500_QUERY_EXECUTION_FAILED`.

The existing public query operation accepts `EXPLAIN SELECT` and
`EXPLAIN ANALYZE SELECT`, including supported CTEs, joins and parameters.
Plain EXPLAIN returns optimized logical/physical plans without executing the
underlying data query; ANALYZE returns the executed plan and available operator
metrics after running the SELECT through its normal selected execution path.
DataFusion tabular plan output uses the existing Arrow stream and terminal.
The underlying query's tenant/table/payload authorization, audit, admission,
resource/output limits, deadline and cancellation remain authoritative for
both forms. Non-read statements and multiple statements remain invalid.
Plan output must not disclose credentials or private infrastructure locators;
no separate topology/debug API is introduced. This bounded addition is owned
by verification-workflow-ui REQ-018/TASK-004B, explicitly requested on
2026-11-18. Selected-path evidence also remains available through the success
terminal of the one public query operation. The public
query deadline range is `1..=u32::MAX` milliseconds across Rust, HTTP, gRPC,
Python, TypeScript, and MCP.

A query request may set `profile`. The query still runs once on its normal
path; its terminal then carries one `QueryExecutionProfile` snapshotted from
that execution's own root after the leader settles it: Oracle's measured
phases, distributed stages, every executed operator with its summed metrics
and planner row estimate, child-to-parent row edges, and coverage that names
each gap (`not_completed`, `distributed_metrics_unavailable`, `node_limit`).
Expressions render with every literal, and so every bind, replaced by `?`; scan
locators and pushed predicates never render. The profile also lists the source
permissions the execution's reads relied on. Oracle owns recording: once an
attempt is classified, its profile is finished exactly once, on the terminal
or on a failure before the stream opens, and handed to the
`OracleBuildConfig.profiles` recorder, which the server wires to the process
Scribe outbox as one `bifrost.system.query_profiles` row keyed by request id.
Recording never blocks or fails the query, and a lost write is counted like any
outbox loss; a run whose recording was lost reopens as
`WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND`. `bifrost.system.query_profiles` is
readable only by SYSTEM. Reopening by request id never reruns the query: the
server reads one row as SYSTEM with a request-id bloom predicate and a
`recorded_at` lower bound of `bifrost.oracle.query_profile_retention_days`
(default 7), so an older profile is not found even before physical expiry,
which the generic background expiration owner removes. Reopen authority is in
[Resource and retained-data visibility](wyrd-security-posture.md#resource-and-retained-data-visibility).

`bifrost.system.audit_log` is the authoritative retained audit history. Every
audit event is staged in memory on the process Scribe outbox, whose one
logical dispatcher cuts each tenant's writes into its fixed producer lanes keyed by
request, Verifier execution, or a queued submission's idempotency key, plus
one lane holding only pull request review history so no Verifier write waits
behind it, hands
independent lanes' slices to concurrent slice writers, lets a
lane's slice linger until its oldest write is 50 ms old or it holds 4,096 writes
or 32 MiB of accounted bytes, as a Kafka producer's `linger.ms` and `batch.size`
do, takes at most 32 MiB of a lane's backlog per slice, so a large backlog is
written and its capacity released a bounded slice at a time, groups a lane's
slice by destination, and
builds each group's rows once into dense Arrow batches from the owned values
and encoded Variants each write staged, never one batch per write. Frames are
sized from their rows' sliced Arrow bytes, and each frame's batch id derives
from the slice's idempotency key, which every retry of the slice keeps, and
the frame's position in it. The local Scribe receives the frame's rows in-process as
server-built canonical batches under ordinary admission, without decoding or
revalidating values the producer built and without an IPC encoding; from a pod
without Scribe, the frame is encoded as Arrow IPC once and the bytes travel to a Scribe pod over the mutually authenticated peer plane, which
validates them in full. Both carry the same rows under the same batch id. Audit frames are submitted under the
platform audit principal, the one principal Scribe admits for the reserved
system owner's audit history. A retryable failure resubmits the identical
slice, so Scribe's durable batch-id fence absorbs a write whose
acknowledgement was lost; later arrivals in that lane wait for the next slice.
A delivery stays counted against the process ceiling from encoding through
Scribe's acknowledgement, including blocking encoding whose waiter was
cancelled; the count bounds concurrency, not bytes.
Producer lanes are independent of Scribe shards, which keep their own routing,
WAL, and fence. A row carries
only decision content: there is no chain, sequence, or publication progress,
and readers order by decision time. Writes Scribe has not acknowledged are lost
on abrupt process death or an expired shutdown deadline; observable loss is
counted. No PostgreSQL audit staging, publisher, direct-Iceberg relay, or
separate `platform.audit_log` may become a second historical authority.

Audit events are appended only where an authorization decision was made. Scribe
batch commits and Forge maintenance transitions evaluate no permission and are
recorded as lineage in `vala.scribe_batch_commits` and `vala.forge_operations`;
they emit no audit event. The publication path therefore evaluates no new
permission and appends nothing, so retained audit history cannot feed itself.

`bifrost.system.audit_log` partitions daily, deviating from the hourly granularity
of the high-rate telemetry tables. Forge cannot bin-pack across partition
boundaries, so hourly partitions would permanently cap every audit object at one
hour of a tenant's audit traffic regardless of compaction settings. Audit also
differs from the telemetry tables on every axis partition granularity responds
to: one row per authorized request rather than continuous high-rate ingest,
date-range rather than recent-window queries, and retention measured in years
rather than days.

The seven verification tables — `bifrost.drift.observations`,
`bifrost.verification.execution_inputs`, `bifrost.verification.execution_outputs`,
`bifrost.verification.execution_events`, `bifrost.verification.evidence`,
`bifrost.verification.approvals`, and `bifrost.verification.results` — also partition by UTC day on each table's
time column — `created_at` for observations, `recorded_at` for execution
inputs and evidence, `occurred_at` for execution events, `decided_at` for
approvals, and `ended_at` for
execution outputs and results —
never by Verifier, subject, binding, or tenant ID. A Drift schedule window does
not determine partition size. `bifrost.storage.objects` partitions by UTC day
on `recorded_at`.

## Maintenance: Forge

### Scheduling, admission, and fences

Forge follows `RisingWave`'s Iceberg maintenance model. One replica holds the
Forge leader term through a single Postgres election row with a heartbeat and
expiry; every replica can execute Forge work, but only the leader decides it.
The leader's schedule is process memory and starts empty on every new term:
no compaction count, in-flight dispatch, or maintenance membership survives a
leader change. A successful Iceberg commit notifies the leader in-process on
its own replica or over the private peer route from another pod. Compactors on
any replica pull due table identities up to their free capacity; the worker
loads current Iceberg metadata and plans the rewrite itself, so no leader
decision performs catalog or object-store IO. Reports settle only the commits
the dispatch captured, and a report for an unknown or timed-out dispatch
changes nothing.

Scribe hot-promotion debt is the one durable scheduling input: a new leader
and every heartbeat read outstanding `file_list` promotion debt, so a
promotion lost with a dead leader is recovered by its successor. An hourly
leader timer runs maintenance for tables that joined its sets through a commit
since the term began: partition expiry for every table with a horizon in
force, manifest rewrite for opted-in tables, then snapshot expiry, then
expired-object and never-published orphan cleanup. A failure on
one table is logged and the pass continues. Durable task rows record attempt
evidence and recovery; retryable rows are reclaimed with tenant-fair
admission, but no durable queue decides what runs next.

A table's one `claimed`, `running`, or `prepared` task row is its exclusive
lease: claiming the row acquires the table, contention is a refused claim at
admission, the attempt's heartbeat renews the claim, and the attempt's single
terminal transition, committed only after that heartbeat has stopped, releases
it. A strategy that decides its own outcome returns that decision for the
settlement seam to commit; it never releases the claim itself. At most one
durable task attempt therefore owns the lease and fence for a
tenant-qualified table. Within that attempt, admitted ordinary compaction plans are independent child
operations: fitting siblings may rewrite and publish concurrently, while
bounded per-tenant and per-worker admission also permits independent tables to
progress concurrently. Each plan binds the owning tenant, table, task, plan
hash, base snapshot, target branch, attempt UUIDv7, operation ID, output
generation, lease, and fence. Loss of authority cancels and drains physical
work before settlement.

Forge owns runtime leases, pod-local plan admission, read streams, writer
fanout, upload buffers, close futures, SQL state, audit, reconciliation, and
garbage collection. Resource admission may defer a plan but never changes
table file geometry or creates a second grouping algorithm.

### Scribe hot promotion

Forge first promotes committed Scribe hot objects unchanged. The promotion
worker validates the exact footer-derived Iceberg `DataFile` projection against
the claimed `file_list` row, bound table, partition, path, checksum, and target
branch. A record's table version resolves the exact retained native definition
and
footer schema; its native spec, complete typed tuple and sort order must agree
with that definition and the durable SQL authority. Validate contradictions on
the worker revalidation path, without silently suppressing corrupt promotion
debt during planning. Objects sealed before an edit keep their original Bloom,
partition and sort policy. Do not choose a newer schema or current Bloom list
merely because field IDs happen to match. It then performs one fenced
duplicate-checking fast-append
`commit_once`, which writes one manifest per partition spec. Promotion writes no data object and invokes no compaction core.

On a definite compare-and-swap conflict, Forge refreshes the branch head and
revalidates the exact `file_list` rows, object/footer evidence, absence of an
equivalent promoted entry, branch, lease, and fence. When all assumptions hold,
the same attempt and operation ID may make at most one additional `commit_once`
within the original deadline. Another conflict, changed assumption, or expired
deadline settles the attempt as definitely uncommitted and leaves the rows as
`file_list` promotion debt that a later leader sweep retries under a new
attempt. No retry rewrites or reuploads
the Scribe object.

An ambiguous catalog result keeps the same attempt and operation ID. Forge
refreshes metadata and reconciles exact snapshot properties and manifest
entries without retrying the catalog call. A second attempt cannot begin while
the first is unresolved. After exact committed evidence exists, one fenced SQL
and lineage transaction records the promotion snapshot on every claimed row and
switches Oracle authority. During the catalog-to-SQL interval, Oracle
suppresses a hot object only when its pinned snapshot contains the exact path,
checksum, and operation evidence.

### Managed compaction and publication

Iceberg maintenance rewrites eligible live files toward the table's
`write.target-file-size-bytes` resolved in the selected table-version
definition. Creation or an effective definition edit resolves the authorized
table/deployment default (approximately 2 GiB); an environment change cannot
silently alter an existing version. Each attempt pins its output version and
resolves writer/layout policy through the shared existing owner. Row-group
size is
independent and normally 128 MiB. A physical file rolls from the managed
writer's encoded estimate after a completed write; partition and end-of-stream
residue are valid. Neither target is a universal physical object-size
guarantee. Planning groups files by their complete physical partition, spec
included, so a rewrite never crosses a partition boundary to meet a target, and
each output records its selected table version and the native spec, partition
tuple and sort order its rows actually have. Resolve input definitions from
their own versions; a rewrite uses its explicitly selected output definition,
not a relabeling of existing files. Forge never rewrites history to the current
layout on its own. Maintenance snapshot commits never increment the version.

The managed compaction core is the sole owner of candidate selection, grouping,
bin packing, delete application, sorting, partition fanout, bounded concurrent
writing, rolling, and output `DataFile` production. After it produces real
`CompactionPlan` values, each Forge worker owns one strict FIFO queue of them.
The queue starts only its head when running parallelism has room; a later
smaller plan cannot bypass a blocked head, and pending parallelism bounds the
queue itself. A plan larger than the worker's total parallelism is refused.
Memory is not a queue figure and Forge makes no memory estimate.

Each rewrite attempt runs `DataFusion` over a fresh view of the shared Bifrost
memory root, so its reservations are charged against the same cap Scribe,
Oracle, and transport charge, and return when the attempt's context drops.
Spillable operators spill beneath the data root's `forge-spill` directory,
which boot clears of stale files, under `DataFusion`'s default per-attempt
spill cap. Each written byte is charged to the process scratch ledger Oracle
spill and hosted workspaces share, exactly as Oracle spill is
([Admission and memory](#admission-and-memory)), and returns when the
attempt's files are deleted. A refused fallible growth or spill write fails
only that attempt: nothing partial is published, and the durable task retries through
its ordinary bounded backoff once memory is free. One plan executes within one
worker; Forge does not split a compaction plan across pods.

The managed core consumes the attempt cancellation tree, output identity, and
closed physical observer. It never owns tenant authority, leases, SQL, audit,
reconciliation, object GC, or catalog commit.

The non-committing boundary returns exactly:

```text
RewriteHandoff {
  base_snapshot_id,
  rewritten_data_files,
  applied_position_delete_files,
  applied_equality_delete_files,
  output_data_files,
}
```

Forge validates every identity against the exact base snapshot. Rewritten data
identities and output identities are globally unique; duplicates fail rather
than being hidden. Applied delete vectors are evidence-only sets and may
deduplicate by their complete canonical identity. Reading a delete file does
not make it removable because it may still apply to unselected live data.
Forge does not reselect, regroup, reconstruct, edit, or rewrite handoff files.

Forge reads the hidden `_row_id` and `_last_updated_sequence_number` beside
the logical projection, carries them in its internal physical batch, and
writes those exact values for every surviving row, so a row keeps its lineage
identity across any number of rewrites. Lineage evidence stays in the output
`DataFile`s; the five-field handoff is unchanged.

The commit adapter derives delete-file disposition from the immutable base
snapshot and the applied-delete evidence; the handoff remains exactly five
fields. A position-delete file is removed only when every referenced live data
file is in `rewritten_data_files` and the managed core applied its positions.
An equality-delete file is removed only when its partition/spec scope and data
sequence number cannot apply to any surviving unselected data file. Otherwise
the delete remains live. Output data and file sequence numbers are assigned by
the Iceberg commit so an applied delete does not reapply to replacement rows.
Missing target evidence, mixed sequence semantics, or an unproven surviving
scope fails commit validation.

Attempt output paths are table-bound and identify the selected output table
version:

```text
{table}/data/forge/{table_version}/{attempt_uuidv7}-{writer_ordinal:05}-{writer_uuidv7}.vortex
```

The version segment is the canonical decimal table version, not a second
writer-recipe fingerprint. The managed core recognizes output definition
compatibility by that version while keeping its existing selection/execution
ownership. Each physical writer owns its filename counter and UUIDv7 suffix;
`writer_ordinal` is minimum-width five-digit canonical decimal and may restart
for another writer because `writer_uuidv7` provides cross-writer uniqueness.
Forge separately assigns each opened output one attempt-global
`OutputIdentity.logical_ordinal` for observer, drain, reconciliation, and
cleanup evidence. The logical ordinal is not encoded into or reconstructed
from the object path. Cancellation drains every writer and retains exact
produced-or-possible output evidence. Forge renews and verifies the lease and
fence immediately before the initial `commit_once`. The commit adapter removes
the exact rewritten data files, adds the exact outputs, preserves delete
correctness, and writes operation and lineage properties in the same snapshot.

Committed, definitely uncommitted, fence-refused, cancelled, and uncertain are
distinct per-plan outcomes. Concurrent siblings may optimistically race on the
same branch head and cause an expected compare-and-swap conflict. On a definite
conflict, Forge refreshes the branch head and revalidates the retained planning
snapshot, selected output table version/definition, selected-input existence,
lease and fence. A definition edit invalidating output assumptions cannot be
silently adopted by the retry.
When those assumptions remain true, the same plan operation, output generation,
and objects may make at most three further `commit_once` calls after fixed
1s/2s/4s delays within the original deadline. Exhausted retries, an expired
deadline, or a changed assumption settles only that plan as definitely
uncommitted. Successful sibling snapshots remain visible; the task succeeds
when any admitted plan publishes, and later discovery replans remaining debt
from the current head. No conflict retry creates new output objects.

An uncertain attempt protects its outputs and reconciles under the same
identity; it never retries the catalog call, starts a fresh attempt, or reports
terminal success until exact catalog evidence resolves it. Terminal SQL and
lineage settlement occurs exactly once.

### Convergence, retention, and cleanup

Each rewrite snapshot binds its selected output `table_version` and records
canonical evidence fingerprints for its base
live data set, resulting live data set, produced outputs, semantic debt shape,
and lineage snapshot. Before object IO, Forge reconstructs those exact sets and
refuses a rewrite when selected files are prior outputs, semantic debt is
unchanged, and no live-set delta affects the selected groups or delete scope.
Path churn alone never authorizes another rewrite. Missing, expired, partial,
or contradictory lineage evidence fails closed.

Data-file compaction, manifest rewriting, snapshot expiration, expired-object
cleanup, and never-published orphan cleanup are separate protocols. The leader
timer orders them per pass as manifest rewrite, snapshot expiry, then cleanup.
Expiry protects readers with a time window, as Iceberg, Trino, Delta, Paimon,
and Snowflake do, and tracks no query. Forge records in Postgres when it first
observes each retained snapshot as no longer current; a replaced snapshot is
eligible once that observation is `snapshot_retention_secs` (default 6 h, never
below the maximum query deadline) old and no in-flight compaction, unsettled
promotion, or other authoritative root retains it. A query pins a snapshot
while it is current, so the snapshot cannot expire before the query's deadline.
The leader plans an expiry task only when some replaced snapshot is already
past the window, so a quiet table is rechecked every pass and every planned
task changes the table.
Partition expiry removes old live table data; it is a separate Forge task
kind (`partition_expiry`) beside snapshot expiry and reuses its claim, fence,
attempt and settlement. Each table declares its eligibility in its definition:
retained (the default for built-ins), tenant-configured with an optional
minimum and default horizon, or deployment-configured. Datasets are
tenant-configured with no default. A tenant administrator stores a horizon in
whole UTC days or calendar months in `vala.table_expiration_policies` under
tenant RLS; a table with no policy and no declared default is retained, and
storing or clearing a policy deletes nothing. Every pass the leader lists, in
one operator statement, the tables with a horizon in force, so quiet tables
and late-promoted files are revisited without new writes. It selects from the
live snapshot's manifests, skipping a manifest whose earliest time partition
ends after the cutoff, and a data file is eligible only when its whole time
partition, resolved from its own spec, ends at or before the cutoff; a
straddling partition stays even when its rows are older. Unpromoted Scribe
files are not in the snapshot and stay in custody. Under the claim the worker
re-reads the policy and declaration and applies the earlier of the planned and
current cutoffs, so a cleared or lengthened policy narrows or cancels the
removal. The commit is one metadata-only `overwrite` snapshot that deletes data
files and writes none. The removed objects stay readable through the snapshot
retention window and are reclaimed by snapshot expiry and expired-object
cleanup below. Expiry never runs on, or adds a lookup to, ingest, Scribe
admission or group commit, or query; partition granularity may keep rows
longer than the horizon.
Snapshot expiration preserves active refs, unresolved attempts, reconciliation
evidence, and the lineage snapshot referenced by the branch head. Orphan GC deletes only
objects proven unreferenced and outside every active or uncertain attempt.
Committed Scribe hot objects in `file_list` that lack exact promotion evidence
are hard GC roots even when no Iceberg snapshot references them. Once its
snapshots expire, expired-object cleanup deletes without a further age floor and removes the matching
terminal `file_list` row in the same completion transaction.
Every destructive effect holds the table's exclusive maintenance authority
through its known outcome, and the Forge lease TTL bounds that hold: an
object-store call still running at the bound is an uncertain effect left for
idempotent replay. Oracle never takes the authority, so maintenance never
waits on a query and a query never waits on maintenance.
An open Scribe fragment retains its local Arrow batches, staged resources and
definition pins until its stream completes or drops. Local files remain owned
by Scribe; their retained table-version metadata remains a definition root.
Definition metadata has separate root-based retention. Always retain the
current table version's original native metadata location and reference, even
after data-only commits move the current metadata pointer. Retain older
versions while any WAL, staged data, fence, promotion/file-lineage, active
query pin or accepted-retry retention root remains. A fence survives WAL retirement as a root.
Settled promotion/rewrite evidence continues to root a definition while
retained files need it, so a later query can still resolve their table version.
Protect these references and objects in both expiry and orphan cleanup after
native metadata-log rollover; native auto-delete cannot bypass this protection.

Root discovery recovers before destructive cleanup. Derive work roots from
existing durable records and pin owners, not a new per-batch SQL registration.
An unavailable node's unsettled retained storage or missing root inventory is
not proof of safety. Serialize root removal/deletion through existing
maintenance/pin/fence owners so a newly needed definition cannot race with
collection. Prune only noncurrent versions after all roots and accepted-retry
retention are proven gone. Without an established retention horizon, retain;
do not invent a definition TTL. Keeping definition metadata does not retain
every historical data snapshot it mentions or change row-data retention.

No cleanup infers safety from path shape; only snapshot expiry and orphan GC
use age.

## Resource and failure invariants

- Every Wyrd-owned queue, mailbox, stream, fanout, task set, buffer, staged
  namespace, and object upload lane is bounded. Scribe scratch and Oracle
  memory pools, scratch roots, and spill paths remain hard-bounded. Forge
  rewrites charge the shared Bifrost memory root and spill under
  `forge-spill`. A pinned dependency-internal queue may
  instead provide finite byte backpressure when Wyrd cannot configure its item
  count; architecture must name that exception rather than claim ownership it
  does not have.
- One process plan bounds memory and disposable scratch for every capability
  in the process. The Bifrost root's growth, Oracle and Forge spill bytes, and
  cached entries are charges on the process memory and scratch ledgers that
  hosted verification, request buffering, and the Scribe outbox also charge, so no byte is
  promised twice and no capability holds an idle share beyond the server
  minimum. A charge returns only when its owner has settled the bytes: a cache
  entry when its last reference drops, a spill file when it is deleted. Pressure
  and accounting are portable and read no cgroup or other platform interface.
- Global resource owners account tenant and table attribution without creating
  an independent root pool per tenant.
- Cancellation is structured: stop admission, cancel descendants, reconcile
  uncertain effects, and release ownership exactly once. Query graph release
  does not join dependency-owned teardown; memory those children still hold
  stays charged to the shared root until they free it.
- Durable operations separate definite failure from uncertain completion.
  Uncertainty retains identity and evidence until reconciliation.
- Catalog compare-and-swap and lease fences own publication authority. An
  object-store PUT alone never makes data visible or safe to delete.
- Audit records authorization decisions. Every boundary that evaluates a
  principal's permission records exactly one allowed or denied event.
  Permissions are blocking; audits are non-blocking: the check completes before
  the operation proceeds or refuses, and the event is staged on the shared
  Scribe outbox without the operation waiting for its write, and no
  operation holds rows for that write or fails because of it.
- Engine-internal transitions — Scribe batch commits, Forge maintenance,
  reconciliation, storage lifecycle — evaluate no permission. They
  record lineage in their own operational tables and structured diagnostics,
  never canonical audit.
- Operator-level Forge lineage uses the tenant-bound fenced capability defined by
  repository SQL rules; it is not a generic cross-tenant executor.
- No retry or successor attempt in any Bifrost protocol widens tenant, table,
  snapshot, participant, deadline, permission, or resource authority.

## Telemetry

Scribe, Oracle, and Forge each own one closed telemetry registry used by
production behavior, verification, and operator documentation. Four surfaces
carry Bifrost's observability, and each fact belongs to exactly one of them.

The public Prometheus catalog answers what an operator must be able to graph
and alert on without reading code: demand, queue depth and age, active
ownership, durable results, latency, failure class, physical data flow, and
outstanding maintenance debt. It is deliberately small and closed; a subsystem
does not add a family because a value exists.

Protocol mechanics — lease and fence decisions, catalog calls, reconciliation,
cursor movement, scheduler passes, and resource envelopes — belong to
structured traces, where the identities that make them useful are legal.
Durable audit and task rows remain the authority for what actually happened,
and no metric is evidence of a durable fact. Unresolved authority or
in-progress recovery is a readiness signal, not a metric.

Every active gauge decrements on success, refusal, retry, uncertainty,
cancellation, and failure. Metric labels use only closed, bounded dimensions
such as stage, decision, outcome, close reason, query class, route reason,
fallback reason, and stage role. Tenant, table, SQL, object path,
query ID, task ID, snapshot digest, and other high-cardinality values are
scrubbed trace fields, never metric labels. Physical size, latency, throughput,
and SLA claims require measured evidence from the production path.

### Measurement meanings

Request counters count attempts, including idempotent client retries. Process
counters restart at zero with the process and are not exact durable accounting
across a restart; durable batch, file, and task rows answer that question.

- **Gate.** `bifrost_gate_requests_total{operation,outcome}` and
  `bifrost_gate_request_duration_seconds` measure request opening: a query
  request succeeds when its stream opens, not when it completes.
  `bifrost_gate_query_streams_total{outcome}` and
  `bifrost_gate_query_stream_duration_seconds{outcome}` record the
  client-facing stream's one terminal — `success`, `degraded`, `failed`,
  `rejected`, or `cancelled` — at the server edge. Neither includes client
  network or SDK time.
- **Scribe.** `bifrost_scribe_ack_seconds` measures each ACK attempt.
  `bifrost_scribe_memtable_rows_inserted_total` counts rows the shard inserted
  into the live memtable in this process; an idempotent same-process retry adds
  zero, and replay after restart counts again in the new process.
  `bifrost_scribe_memtable_bytes_inserted_total` counts the same rows'
  retained Arrow bytes, the in-memory size ingest throughput is measured in.
  Receipt
  `accepted_rows` is a client contract, not a newly-stored-row measure.
  `bifrost_scribe_staging_live_members`, `_live_bytes`,
  `_oldest_member_timestamp_seconds`, and `_outstanding_claims` are published
  from the staging assembler's own state, so members restored after restart
  appear in backlog. `bifrost_scribe_lane_queued{lane}` is waiting jobs only;
  `bifrost_scribe_lane_active{lane}` is running jobs.
  `bifrost_scribe_publication_files_total` and `_bytes_total` count committed
  publication output after its catalog transaction commits.
  `bifrost_scribe_variant_layouts_learned{namespace}` is the process's cached
  learned Variant layouts per Bifrost namespace, republished on each install.
- **Oracle.** `oracle_query_duration_seconds{class,outcome}` starts after Gate
  dispatch and measures Oracle execution through its terminal; the production
  HPA and query reports read it. Outcomes are `success`, `degraded`, `failed`,
  `cancelled`, and `client_drop`; a Degraded terminal is never counted as
  success. `oracle_queries_queued` is waiting work and `oracle_queries_active`
  is admitted work only. `oracle_admission_total{class,outcome,reason}`
  pre-registers only the decisions an admission branch can make, and
  `oracle_admission_queue_duration_seconds` records each waiter once. Scan
  counters report the executed plan's files, bytes, partitions, and row
  groups.
- **Variant layout.** `bifrost_variant_residual_share{writer}` records, for
  each final Scribe object and Forge output, the uncompressed bytes of its
  Variants' root residual `value` leaves as a share of all their
  non-`metadata` leaves, read from the file's footer; `writer` is `scribe` or
  `forge`. A file with no Variant bytes records nothing. A rising share means layouts are missing keys. Forge
  reads each output footer once after the rewrite and logs, never fails on, a
  footer it cannot read. Recovery-stage runs are not measured.
- **Storage.** Vortex file metadata is cached in the node-wide metadata
  cache and warehouse byte ranges in the node's byte-range cache, each charged
  in whole to the Oracle memory root at composition.
  `bifrost_footer_cache_{hits,misses}_total` and
  `bifrost_range_cache_{hits,misses}_total` count their lookups.
- **Traces.** A query is one trace: `bifrost.gate.query.stream` spans the
  client-facing stream through terminal or drop, with `bifrost.gate.query`
  dispatch as its child; `bifrost.oracle.stream` spans Oracle execution through
  terminal cleanup and records the executed plan's final integer
  `rows_scanned` and `bytes_scanned` when its scans report them, and
  `bifrost.oracle.peer.fragment{role,outcome}` spans each remote fragment. Work `DataFusion` spawns inherits the query span, so remote
  fragments are child work of the query that dispatched them. Each operation
  span records exactly one `outcome`. A request that continues a sampled
  client trace keeps it: the Gate and Oracle spans join the caller's trace,
  and the request's behavior-catalog spans are also copied to the tenant's
  `bifrost.traces.spans` (see `wyrd-design.md`, Trace context). A queued write's
  batch carries up to 32 producer trace contexts, and `bifrost.gate.write`,
  the CONSUMER span, links each one from its start, so a batch linking a
  sampled producer is also copied to the producer's tenant as a linked trace.

## Public surface

Bifrost is projected consistently through Rust, HTTP, gRPC, Python, TypeScript,
MCP, generated schemas, machine-readable documentation, and stable error codes.
`wyrd-spec::vala::api` owns public wire contracts; `wyrd-server` serves every
route. The one public client composition is:

```text
Rust / Python / TypeScript SDK
  -> wyrd_client::Bifrost
  -> shared wyrd-client HTTP and gRPC transport
  -> wyrd-server public edge
  -> server-owned Scribe, Oracle, and Forge
```

`wyrd_client::Bifrost` owns table management, buffered ingestion, query
streaming, and query lifecycle behavior. Internal `QueryClient` and
`BifrostGrpcTransport` mechanics are not sibling public clients. Gate is the
server dispatcher, not a deployment target or language-SDK owner.

Buffered ingestion admits one logical record, such as every tall row of one
Drift observation, immediately and all-or-none: either every row is admitted
or none is and the caller receives `WYRD_CLIENT_429_QUEUE_FULL`, so flushing or
backing off and resubmitting the same record cannot duplicate a prefix.
Admission never waits on a network send. A send that ends without a definite
ACK or refusal, including an exhausted transport retry budget, retains its
batch and stable UUIDv7 for a later retry; only a definite refusal settles the
batch as a counted loss.

The surface includes:

- table creation/registration and describe under `/v1/tenants/{tenantKey}/bifrost/tables`, returning
  resolved schema/layout, immutable table identity and `table_version`. Describe
  classifies columns: `user_fields` are the table's own, `correlation_fields`
  the writer's `subject_card_uid`/`run_id` inputs, and `envelope_fields` all
  eight managed columns in stored order, so a reader groups the envelope from
  the answer rather than a client-side list;
- authorized `PATCH /v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}` with
  `expected_table_version`, optional partial layout, nullable custom-column
  additions and stable-ID custom renames. Validate the complete result; omitted
  lists preserve values and supplied lists replace them. Supplied lists name
  columns after the edit's renames, and kept lists follow a rename by field
  ID. A stale edit is a typed HTTP 409 with no mutation; malformed/unsupported
  edits are 400 and missing `bifrost_table:write` is 403, audited as
  `bifrost.bifrost.alter`. Time-column identity and canonical/managed schemas
  remain protected; re-registration never alters a table;
- `AppendReceipt { batch_id, accepted_rows, durability }`, where `durability`
  is the closed `AppendDurability::Acknowledged` value; the synchronous append
  response never reports staged, published, promoted, or rewritten state;
- synchronous streaming bulk load at
  `POST /v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}/bulk-load`
  (`Content-Type: application/vnd.apache.arrow.stream`, required UUID
  `Idempotency-Key` / `bulk_op_id`, optional `expected_table_version` query
  parameter), returning
  `BulkLoadReceipt { bulk_op_id, snapshot_id, table_version, rows_loaded, files_written, bytes_written }`
  after one atomic Iceberg `fast_append()` commit and `NOTIFY bifrost_cut`.
  Bulk loads enforce `BifrostRecord` write permission, system-table refusal,
  nonblocking outbox audit, idle-read timeouts, per-frame decompressed size
  caps, bounded queues with `MemoryPool` pre-reservation, and concurrency and
  open-partition writer caps, projected through `wyrd_client::Bifrost::bulk_load`;
- terminal-safe query streaming at `POST /v1/tenants/{tenantKey}/query`, with ordered typed bind
  values (`params`) for the `$1..$n` placeholders in its SQL;
- canonical SQL observation reads through the ordinary Bifrost query contract.
  Typed Rust [console projections](wyrd-design.md#console-reads) use the same
  authorization, admission, Oracle planning, pruning and cancellation. Apply
  recorded-parent visibility before expressions, ranking, counts and paging.
  Full user SQL stays in Workbench and authored dashboard panels in the UI.
  Preserve headless SQL. PostgreSQL holds coordination and metadata only.
- gRPC ingestion through `wyrd.v1.BifrostIngestService`;
- gRPC query projection through `wyrd.v1.BifrostQueryService`;
- the `wyrd.bifrost` Python projection and matching TypeScript SDK;
- agent-facing read and write operations governed by explicit permissions.

The version representation is the single lossless contract defined under
Table versions and publication: JSON decimal strings, TypeScript `bigint`,
exact integers on native boundaries. No alternate field names or numeric-JSON
shortcut exists. The SDK writer obtains the version with schema/layout from
describe or registration, retains it with the immutable table identity and
sends it on every native frame, including buffered/retried batches. Gate binds
canonical built-in input to a versioned server projection. None of the SDKs
allocates versions or silently rebinds queued content after an edit. A stale
version on a new batch is a typed conflict directing a describe refresh and
new batch construction; an accepted retry uses its original fence version and
strict equality checks. Native input remains subject to structural/type/
nullability/reserved-field/value checks, including built-in contracts.

Observation namespaces such as `bifrost.traces`, `bifrost.metrics`, `bifrost.logs`,
`bifrost.drift`, `bifrost.verification`, `bifrost.gateway`, `bifrost.rum`, and
`bifrost.system` remain tenant-qualified Bifrost tables. Canonical SQL is their
only read contract;
the namespace does not create another storage or authorization model.

Permissions are scoped through `BifrostTable`, `BifrostRecord`, and
`BifrostQuery`. Generic writes cannot target reserved or system-managed tables;
`bifrost.gateway.calls`, the six verification tables
(`bifrost.verification.results`, `bifrost.verification.execution_inputs`,
`bifrost.verification.execution_outputs`,
`bifrost.verification.execution_events`,
`bifrost.verification.evidence`, and `bifrost.verification.approvals`), the `bifrost.storage.objects`
inventory, the `bifrost.metrics.series` index, which Scribe derives from
admitted points, and `bifrost.rum.events`, which only the server's RUM ingest
stages under its batch fence, accept no public write at all: Gate refuses every principal. Only
the server-internal capture writer writes them, together with
the capture spans in `bifrost.traces.spans`, and the tenant copies of server
spans join them there through the same outbox; result rows carry the verified
Card as `card_uid` and the exact Verifier Card as `verifier_card_uid`. Each
row carries the verified pair it was produced under, which Scribe validates as
principal ids and stamps as `sub_principal_id` and `act_principal_id`, so one
tenant's batch may hold rows of many callers: the call's pair for gateway
capture, the caller's pair for a `verify` result and its inputs, the submitting
caller's pair for `submit` inputs, and the execution's accepted subject with
the tenant `System` principal as actor for a queued result. A `submit`
creates its queued `wyrd.verifier_executions` row only after Scribe
acknowledges its `execution_inputs` batch, through the existing batched
request outbox, and `submit` answers only after that row commits; staged
inputs not yet acknowledged are lost on abrupt process death, and that
submission is then never acknowledged. The row stores no input
values: the runner resolves them, and the accepted routes, from that input
record. A group or schedule execution follows the same order: the scheduler
prepares it without writing the queue and stages its selector record on a
slot reserved before preparation, and only that record's acknowledgement
admits the execution, in the transaction that moves the expected schedule
cursor or consumes the selected pending group generation. A runner that
still finds the record unreadable retries it as evidence unavailable.
`bifrost.storage.objects` is the one physical object inventory. Every
Wyrd-managed object store, standalone and Bifrost, is wrapped by one recorded
storage boundary that stages one row for each confirmed physical creation or
deletion: Card files, Card envelopes, verification Files (`file_upload`), RUM
sources, retained Gateway captures, and Bifrost data and metadata files
(`bifrost_data`, `bifrost_metadata`). The trusted object path, never a caller,
decides the origin; the inventory table's own files, the reserved system
tenant's tables, and the review cache are never recorded. The boundary
reserves an outbox slot without waiting before each mutation, and a full
reservation refuses the mutation with the retryable
`WYRD_STORAGE_503_BACKEND_UNAVAILABLE`. A failed or uncertain operation, a
create that finds its object present, and multipart parts record nothing; a
multipart completion records once, a bulk delete records only the members the
backend confirmed, and a replay keeps its confirmed-effect `recorded_at`. Rows
are keyed by `storage_path` and bound to a Card through `subject_card_uid`
and `relative_path`; a Card deletion also stages one Card-wide deletion row
that hides every completion of that Card from Card lookups. It never closes a physical billing interval. A Card file's intake row carries the principals of
the user who declared the Card and started its upload, whichever path
completes it (the completion request or Card activation), so a second
completion is the same row and Scribe absorbs it as a replay; the completing
caller's accountability stays in the audit log. Each row is staged on its own reserved outbox slot,
so audit traffic cannot shed it. An upload completion, a Card activation, a Card
envelope write, and a Card deletion return only after Scribe acknowledges
their own inventory rows, waiting for the slot and the
acknowledgement at most half the query deadline and otherwise
answering `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE`; no other producer waits
on it. Card file listing/hydration/preview/download metadata uses this
inventory through the shared storage owner after existing Card/resource
authorization; PostgreSQL manifests/upload state are not an object-read fallback.
Registry identity/definition remains in PostgreSQL, and bytes remain in object
storage. A verification File read, after the caller's authorization, reads the
inventory as the tenant `System` principal
granted only that table, so no Bifrost query permission is needed; a File not
yet visible answers `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE`, and an
absent row is never evidence of deletion. A pod without
Scribe submits through `ScribeCapturePeerService.IngestCapture` on the peer
listener, which the same `wyrd-peer` mTLS admits; the request names its
tenant and one of those six tables or `bifrost.system.audit_log` explicitly,
carries no token, and its rows carry their own subject and actor pairs. Audit
rows carry their own identities as row content, so an audit batch submits the
no-verified-caller sentinel pair. Every outbox frame names that
no-verified-caller marker as its transport principal; it grants nothing. It is
refused for any
other table, and for the reserved system tenant unless the table is
`bifrost.system.audit_log`. Sensitive-column metadata remains descriptive; table query
permission governs every column, including GenAI fields stored on trace spans,
except that any use of `bifrost.gateway.calls` request or response payload
columns, including predicates, also requires explicit gateway payload-read
permission. `bifrost.gateway.calls` holds one row per terminal call whatever the
capture policy, so outcome, refusal, timing, attempts, usage and both
valuations read under the table grant alone; its payload columns are null when
nothing was captured. Gateway records retain their deployment boundary. Audit history
requires explicit tenant audit read; a table grant alone is insufficient for
these protected records.

Bifrost query authorization uses current server-cached account grants and all
applicable signed/credential/delegation ceilings, under the
[authorization freshness contract](wyrd-security-posture.md#current-authority-and-freshness).
Native Gate admission and hosted/peer Oracle execution require this resolved
caller context; signature verification alone grants no access. Warm permission
checks do no catalog or permission SQL and never re-expand roles or groups.

A `bifrost_query:read` grant carries All, schema `{ catalog, schema }`, or exact
`{ catalog, schema, table_uid }` scope. Ordinary user tables and unattributed
telemetry retain this table boundary. `POST /v1/tenants/{tenantKey}/query` initially admits on coarse
operation capability; Oracle resolves all source identities in the pinned cut
before provider registration, physical planning, charging, read-audit acceptance,
peer dispatch or source IO. Every source in a mixed query needs applicable
source authority; one uncovered source refuses the query with
`WYRD_VALA_403_QUERY_FORBIDDEN` and no rows. Card-scoped authorized reads/queries
of managed verification data additionally use the retained parent boundary;
a table grant alone never unlocks another Card's managed rows.

Managed verification records in execution_inputs, execution_outputs,
execution_events, results, evidence and approvals retain a trusted exact/family
authorization parent from acceptance. Ordinary verification uses its subject;
subjectless direct verification uses the Verifier; PR work and its members use
the Repository. Server-owned capture/writers retain this identity through normal
retry/recovery and Card/queue deletion. Caller labels, current shared Verifier
membership and historical principal authority cannot supply it. Access parents
never replace owning workload_uid, subject, Verifier or principal/actor identity.

Oracle installs managed-row visibility at the source boundary before user
expressions, aggregates, counts, search or pagination. Apply it identically to
memtables, Vortex, joins, views, subqueries, live fragments and peer execution.
Family grants cover retained history; exact grants follow only their validated
UID. Unknown/unprovable parents are hidden, including from admin reads, rather
than guessed. Fixed internal statements returning caller-visible data preserve
the same boundary; they cannot expose more through SYSTEM's storage access.
No arbitrary row-policy language for user tables is introduced.

Each distributed assignment's permission digest binds verified tenant, current
authorization revision, applicable ceilings, exact source identities and managed
row boundary. Workers validate this context against trusted query state before
plan decode/source access. Peer identity, cached plans, reusable query state and
pagination never enlarge the caller's boundary. Current authority and freshness
are revalidated before subsequent stream output; loss stops further output.
Permission and audit mechanics remain the one shared checker and nonblocking
process Scribe outbox, not a second policy service or query-path role lookup.

There is no `WarehouseCard`, `wyrd.warehouse` compatibility surface,
asynchronous query-job API, result polling/redirect protocol, or client-selected
physical tenant scope.

### Experiment tracking history

Six tenant-local built-ins hold tracking facts: bifrost.experiments.runs,
parameters, metrics, hardware, artifacts and run_cards. They inherit canonical
managed columns/shared dimensions once, without tenant_id or per-Run tables.
Existing Scribe writes and Oracle queries own the data path. PostgreSQL retains
existing lifecycle/validation/retry, registry and shared upload responsibilities;
apply only approved existing schema cleanup and necessary caller adaptations.
No new Experiment-specific PostgreSQL coordination logic, locks, ledger, upload
record extension, receipt queries or analytical fallback is introduced.

Run revisions carry exact Experiment identity, readable name/version, producing
Repository descriptors and metadata. Greatest run_sequence selects current
recorded state; actual metadata/start/end changes emit revisions, not an extra
completion row per batch. Parameters retain typed scalar/JSON values and full
Int64 precision; reads select the first recorded value per Run/name. Delete the
old PostgreSQL state and server parameter-conflict check. SDK checks use shared
Rust Run memory: identical typed values are no-ops, changed values fail locally
before enqueueing, and plural refusal/admission failure leaves no partial cache/
queue change. Resume seeds from existing Bifrost reads with accepted visibility
limits; logging does not read before each write. Direct/raw writes gain no new
server guard. This is not global immutability and adds no mutation override. Labels remain Variant. User metric series are Run/name;
latest ordering is step, observed_at, sequence, ordinal descending. Simplified
hardware rows contain experiment_card_uid, managed run_id, name, value,
observed_at, run_sequence and record_ordinal; removed producer/unit/scope/resource/
interval columns do not become query requirements. Measurement meanings and
limitations remain explicit through the existing sampler/metadata owners.

artifacts contains Run-relative path, file/table kind, recorded time and
record_ordinal within its run_sequence. Current selection uses greatest sequence/
ordinal per path; existing path/sequence/ordinal history paging remains. File
references carry storage_path and resolve existing storage.objects facts and
ordinary authorized Artifact readers. Native table references carry table_uid/
table_name; their data remains in that Bifrost table. Register typed empty native
outputs too. run_cards records exact registered Card UID/kind/name/version and
recorded time. Card logging helpers remain; role/context options, read fields
and filters are removed. Neither the associations table nor Run table_outputs
storage or per-output expected totals remains.

| Table | Partition | Physical sort keys | Bloom columns |
|---|---|---|---|
| runs | day(started_at) | experiment_card_uid ASC, started_at DESC, run_id ASC, run_sequence DESC | experiment_card_uid, experiment_name, run_id, parent_run_id, source_repository_uid |
| parameters | day(run_started_at) | experiment_card_uid ASC, name ASC, run_id ASC | experiment_card_uid, run_id, name, value_string |
| metrics | day(observed_at) | experiment_card_uid ASC, name ASC, run_id ASC, step DESC, observed_at DESC | experiment_card_uid, run_id, name |
| hardware | day(observed_at) | run_id ASC, observed_at ASC | implementation-owned selection over retained columns |
| artifacts | day(run_started_at) | experiment_card_uid ASC, run_id ASC, path ASC | run_id, storage_path |
| run_cards | day(run_started_at) | experiment_card_uid ASC, run_id ASC | run_id, card_uid |

Nullable sort keys use NULLS LAST. Preserve existing layout validation, writer
geometry, Bloom policy, statistics, live bounds and Forge maintenance. Children
other than hardware retain run_started_at. Tracking requires managed run_id.
UID clustering is not global ordering or a page-sized scan guarantee.

HistoryReader and other existing query consumers use typed binds, requested
projections, optional source predicates and child joins. Latest-state selection
precedes current-state filtering; latest-metric selection precedes metric-value
comparison. Filters/order/keyset position precede LIMIT. Observation bounds are
explicit and independent of Run dates; omitted bounds add no predicate. Cursors
retain exact timestamps, selected Experiment and query, without cross-request
snapshot isolation. Recorded reads do not overlay PostgreSQL coordination data.

Native log_table uses existing Bifrost registration, Arrow conversion/transport,
WAL/fences, Scribe, Forge and Oracle. Derive the destination from Experiment name
and logical output and reuse it across versions/Runs. Validate protected
experiment_card_uid/name/version and run_sequence alongside managed run_id;
caller data cannot supply them. Preserve identity Blooms on Experiment UID/name/
version and Run ID, including with optional user layouts. Existing type/limit
checks apply; incompatible definitions fail instead of silently altering/forking.
Each call appends; stable batch identity handles ordinary transport retries.
Multi-batch calls are not atomic and partial failure remains explicit. No client
Parquet publication, Data Card or per-call publication table is added.

The only ingestion acknowledgement is existing Scribe ACK with its existing
meaning and accepted gap. Client stop/drain/ACK precedes Run close; close does
not certify analytical visibility. Remove expected-row totals and complete-only
selection; do not introduce a read barrier, polling wrapper, source-coverage
protocol, completion marker or coordination cache. Use ordinary reads and
existing query terminal/degradation behavior. Client Run state and existing
resume reads avoid ordinary repeated unchanged uploads without guaranteeing
cross-client/crash uniqueness. Existing server batch retry identities remain.

Hardware and native output reads reuse authenticated Bifrost query API/UI
executors, typed binds, cancellation and limits. Hardware scopes to exact Run/
Experiment, optional name and observation bounds; page by observed_at,
run_sequence, record_ordinal and preserve loaded ranges/gaps. get_run exposes
enabled state/limitations, not unbounded samples. Native tables are not Artifact
reader files. No hardware-only route or browser-owned data store is added.

Changed built-ins follow creation-only rebuild policy: no schema migration,
backfill, alias or automatic destructive reset. Approved PostgreSQL schema
cleanup uses forward migrations. storage.objects remains completed-object
metadata authority for shared file listing/hydration/previews/downloads;
PostgreSQL upload coordination is not an object-read fallback. Existing
resource/tenant authorization and original source identity remain unchanged.
Update wyrd_client::Bifrost and thin SDK projections only for missing exposure;
no new Experiment transport/client or general row update/delete work.

## Explicit non-goals

Bifrost does not provide:

- DML through Oracle, CTAS, distributed writes, or arbitrary code execution;
- a materialized shuffle service, independent distributed scheduler, or
  detached stage runtime;
- partial successful results, automatic retry of a selected analytical query,
  or silent cross-engine fallback after analytical selection;
- a separate cluster-topology or private-infrastructure diagnostic API;
- result caching as a correctness dependency;
- cross-region query execution or autoscaling semantics;
- cross-pod Scribe assembly or coordination of one append across ingest pods;
- a second compaction planner, a managed-core catalog commit, or global Forge
  serialization;
- external-system writes through any Bifrost path;
- compatibility routes, legacy storage names, or alternate durable formats.

## Platform audit sentinel

`DataTenantId::SYSTEM_OWNER` is the durable platform tenant for security events
that cannot safely be attributed to caller-controlled tenant data, including
peer refusals made before the receiver's own query or stage state
binds a tenant. Its canonical row is UUID
`00000000-0000-7000-8000-000000000000`, slug `wyrd-system`, display name
`Wyrd System`, status `active`, and `deleted_at IS NULL`. Provisioning and boot
verification fail closed on conflicting identity or attributes. Unverified
payload bytes can never select an audit tenant.

The system owner physically owns exactly two tables: `bifrost.system.audit_log`
for those security decisions, and `bifrost.traces.spans` for the server's safe
self-collected diagnostics (`WYRD_SELF_COLLECT_SERVER_TRACES`). Every other
binding refuses the system owner. Diagnostics reach Scribe only through the
process outbox, as single-span projection-version-1 records of at most 4 KiB
under an independent 2,048-span producer cap; a full, oversized or unavailable
recording is dropped and counted, never awaited by a request. A Scribe pod
revalidates each peer-submitted system-owner spans frame against the closed
diagnostic policy before admitting it. Oracle reads the system owner only for
`bifrost.traces.spans`, only under the platform telemetry SYSTEM read authority,
and never for a token caller; follower assignments for any other system-owner
table are refused. Platform reads apply a seven-day visibility window whatever
physical cleanup has done. Physical expiry is Forge partition expiry under a
deployment-owned seven-day horizon declared for the system owner's
`bifrost.traces.spans` binding alone; every tenant's spans keep the table's
retained declaration and accept no policy.
