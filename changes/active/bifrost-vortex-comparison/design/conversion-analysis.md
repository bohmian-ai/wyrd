# Vortex conversion implementation analysis

Status: concrete implementation proposal; source-backed design, runtime proof pending

Dependency foundation update: the later
[upgrade analysis](dependency-upgrade-analysis.md) supersedes this document's
recommendation to backport Vortex to DataFusion 55/Arrow 60.0. The proposed
candidate now uses DataFusion 56.0.0, Arrow/Parquet 60.2.0 and Vortex 0.95.0,
with required behavior forward-ported in our retained forks. Read older
dependency/API references below as inspected evidence, not selected versions.
Revalidate physical/runtime contracts against the release API; native metadata,
Variant leaf handling, unstable Bloom serialization and allocator/runtime
constraints were also confirmed in 0.95.0. Include the upgraded Parquet control.

## Scope and evidence

Wyrd source and lockfile: `9acfd46d4536729ba9e87e8e2a534f61431152a6`.
Vortex source: `fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915`.
Inspected Wyrd's locally cached DataFusion, Arrow and Iceberg forks as well as
the upstream Vortex clone. All source findings below refer to these revisions.
No builds, tests, benchmarks, production changes, dependency resolution, or
platform qualification were performed.

This investigates the agreed Scribe staged/final write -> publication ->
unchanged-object Iceberg promotion -> Oracle path. Compaction, deployment
transitions, old-file compatibility and unrelated features remain excluded.

## Conclusion

Implement the candidate with four explicit integration changes: file-bound
schema validation, a Variant-aware structural layout, a stable persisted Bloom
layout, and an adapter for Wyrd's actual Variant functions. Preserve current
logical and physical-policy guarantees. Use streaming V1 and the existing
Scribe/Oracle admission owners, with fallible buffer plumbing in the Vortex
fork. These are recommended implementation decisions, not claims that upstream
supplies them or that the maintainer has approved a new storage contract.

The candidate consequently measures **Vortex plus the integration Bifrost
requires**. It does not measure untouched upstream Vortex. All integration CPU,
metadata, index bytes, validation, and promotion costs belong in its results.
No source-proven impossibility was found. Compilation, selected-path allocation
coverage, and connected correctness remain implementation proofs; they must
pass before the benchmark task starts.

## 1. Preserve the actual native dependency graph

The root [Cargo manifest](../../../../Cargo.toml) and lockfile resolve
DataFusion 55.1 from `1a0f1af...`, Arrow/Parquet 60.0 from `cc90137...`,
object_store 0.14.2, Iceberg 0.10 from `e849bc4...`, and the existing distributed
and compaction forks. Vortex HEAD requests DataFusion 56, Arrow/Parquet 60.1,
and object_store 0.14.2.
[Vortex dependency declarations](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/Cargo.toml#L109-L161).

**Proposed choice:** fork the inspected Vortex revision and retain Wyrd's
actual DataFusion/Arrow/object-store graph. Start with frozen
`core2026.08.3`, which includes Variant; do not enable every preview encoding
or disable edition enforcement to hide a missing component.
[Default edition](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex/src/editions/mod.rs#L14-L50),
[Variant edition members](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-edition/src/declarations/core/v2026_08_3.rs#L12-L27).

Confirmed dependency edits in that fork:

- Change its DataFusion dependency family to the current 55.1 fork and Arrow
  family to the current 60.0 fork. Version constraints alone are insufficient:
  all interacting crates must resolve to the same source identity.
- Its `parquet-variant` and `parquet-variant-compute` dependencies must use
  Wyrd's `bohmian-parquet-variant*` package identities. The current lockfile
  contains these 60.0 packages, not the upstream 60.1 package family.
- Vortex directly imports six DataFusion packages that the root currently
  obtains through git path dependencies but does not explicitly patch:
  `datafusion-catalog`, `datafusion-common-runtime`,
  `datafusion-execution`, `datafusion-functions-nested`,
  `datafusion-physical-expr-common`, and `datafusion-physical-plan`.
  Bind them to the same immutable fork revision as the rest of the graph;
  adding Vortex must not introduce registry copies beside git copies.
  [Adapter manifest](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-datafusion/Cargo.toml#L21-L44).

Static comparison found the important FileSource methods already present in
the rebased Wyrd fork: `create_file_opener`, `try_pushdown_filters`,
`try_pushdown_projection`, `table_schema` and `apply_expressions`; it also
contains `PushedDownPredicate`. Therefore the source does not justify claiming
that the adapter requires a wholesale DataFusion upgrade.
[Current FileSource](https://github.com/bohmian-ai/datafusion/blob/1a0f1af0bc6ce686e5fd25aaee000bd88f6ca17a/datafusion/datasource/src/file.rs#L70-L122),
[Vortex implementation](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-datafusion/src/persistent/source.rs#L519-L622).

This is a known patch boundary, not a claim that changing manifests alone
compiles every API. The first implementation proof must expose any remaining
method/type mismatch. Adding source-unification patches without changing the
baseline's selected versions does not itself require a third benchmark arm;
a genuinely changed shared stack does.

## 2. File-bound identity needs an explicit representation

Vortex's ordinary Arrow field conversion recognizes Variant's extension
metadata but otherwise converts the Arrow type and nullability. Struct fields
become names and DTypes; arbitrary Arrow field metadata and Iceberg IDs are
not preserved.
[Conversion contract](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-arrow/src/dtype.rs#L182-L208).

At this revision, `with_metadata_segment` / `finish_with_metadata` can carry
opaque file-bound metadata. Readers must call `include_metadata()`;
`VortexFile::metadata_segment` then exposes the bytes. The parser rejects
duplicate keys.
[Writer](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-file/src/writer.rs#L223-L251),
[reader option](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-file/src/open.rs#L186-L203),
[file accessor](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-file/src/file.rs#L158-L176).

**Proposed minimal contract:** retain the existing tenant key and embed the
exact original Arrow schema, including nested field IDs and extension
metadata, in an Arrow-IPC schema segment. Embed the file's immutable sealing
facts using the existing identity types: schema fingerprint, table version,
partition/spec ID, sort-order identity, and recorded physical layout policy.
Do not serialize a copy of the current catalog as a substitute for the
definition that actually wrote the file.

This is file metadata needed because the format does not carry those facts
natively; it is not a second catalog or an external companion file. Keep it
small and bounded by the existing schema/definition limits. Exact key names
other than the existing tenant key are private implementation choices.

Validation before decoding:

1. Open footer and required metadata, enforcing size/key/duplicate bounds.
2. Compare tenant with the authenticated binding and path.
3. Decode the embedded Arrow schema and validate all nested IDs against the
   retained table-version definition.
4. Convert that schema through the selected Vortex session and compare the
   resulting DType with the actual file DType; reject mismatched names, types
   or nullability. Logical Arrow distinctions that Vortex canonicalizes must
   still be retained for output/schema fingerprinting.
5. Recompute the exact Wyrd fingerprint and compare sealing facts.
6. Only then permit data-array reads and schema adaptation.

The source's `VortexReaderFactory` creates a byte reader synchronously; it has
no post-open file-validation hook. Extend that existing integration point in
the Vortex fork so the opener loads required metadata and invokes validation
immediately after `open_read`, before payload decoding/schema adaptation. It
must also let the Bifrost owner provide the validated original file schema.
A raw I/O wrapper alone does not establish this ordering.
[Factory](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-datafusion/src/persistent/reader.rs#L25-L38),
[open boundary](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-datafusion/src/persistent/opener.rs#L338-L367).

Cache the validated result under immutable object identity plus tenant/table
version, with existing stale-object behavior. Do not treat a cached footer as
proof that a missing/replaced object is valid.

## 3. Keep Scribe's lifecycle and replace its encoding boundary

Existing owners already provide most of the lifecycle:

- `scribe/parquet_writer.rs::ParquetBatchEncoder` sorts/gathers bounded Arrow
  input and feeds `RollingArtifactWriter`.
- `ArtifactDestination`, `ArtifactSink`, `RemoteObjectSink` distinguish local
  staged artifacts from streamed remote objects. The remote sink already owns
  hashing, bounded multipart buffers, confirmation and abort behavior.
- `claim_assembly.rs::ClaimAssembler::encode` owns the synchronous persistence
  half and checks the claim's exact row total.
- `claim_merge.rs::StagedRunMerge` owns one bounded cursor per staged run and
  deterministic tie ordering.
- `claim_sample.rs::ClaimVariantSample` already samples actual logical values
  and uses a seeded layout policy. Preserve it.

Use `ArrowSession::from_arrow_batch` to import the chosen physical batch and
a push writer from `VortexWriteOptions::writer`. Existing synchronous encoding
can use `.blocking(&runtime).writer(sink, dtype)`, incremental `push`, and
`finish_with_metadata` with a process-owned adapter around the existing
runtime. Vortex accepts a caller's Tokio handle; there is no need to create
a new Tokio runtime.
[Writer APIs](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-file/src/writer.rs#L867-L938),
[existing-handle adapter](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-io/src/runtime/tokio.rs#L16-L40).

Keep the current local fsync and remote upload boundaries. Vortex's blocking
sink adapter performs ordinary Write inline, so use it only on the existing
persistence/blocking lane, never a request's async executor. Do not adopt the
generic `VortexSink` publication lifecycle instead of Bifrost claims/fences.

Replace Parquet-specific artifacts/readers at their current owners; a concrete
Vortex writer is sufficient. No runtime format switch or general format-trait
framework is necessary in the candidate revision.

For staged reads, use the Vortex file scan projected to the cursor's requested
columns and drive its bounded batch stream on the existing blocking execution
context. Reuse merge ordering and row conversion. Update `ClaimVariantSample`
and `hot_stage.rs` preflight to use the same validated file owner, not separate
unchecked reader implementations.

**Resource work is required, not solved by a constructor:**

- Install a Vortex Executor using the role's existing CPU lanes and runtime.
  Native Tokio `spawn_cpu` runs the closure on Tokio workers.
  [Executor](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-io/src/runtime/mod.rs#L64-L94),
  [Tokio behavior](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-io/src/runtime/tokio.rs#L59-L73).
- Use the default strategy's compression/stat concurrency (spec revision 7).
- Hold existing `ScribeResources` leases before decoding/encoding work; account
  for each live input, scratch buffer, output and queued chunk. Batch row count
  alone is insufficient for variable-width data. Preserve byte-shaped decoding.
- Vortex's BufferAllocator is a possible ownership/accounting hook, but simply
  returning AllocError at the budget is unsafe: Allocation calls
  `handle_alloc_error`, which aborts. Its allocator trait also requires unsafe
  implementation; do not add an unsafe-policy exception in Wyrd to glue it in.
  [Allocator contract](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-buffer/src/allocation.rs#L20-L31),
  [allocation failure](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-buffer/src/allocation.rs#L250-L288).

The concrete fallible admission contract below is required. Ordinary
`BufferAllocator::AllocError` must never represent resource refusal.

## 4. Variant behavior and selective layout are separate gaps

### Operators do not match

Wyrd's `datafusion-functions-variant::VariantGet` implements variadic
`variant_get(root, key...)` and `variant_get_text(root, key...)`.
The latter returns a string as itself, other values as JSON text, and SQL null
for missing/Variant-null.
[Current contract](https://github.com/bohmian-ai/datafusion/blob/1a0f1af0bc6ce686e5fd25aaee000bd88f6ca17a/datafusion/functions-variant/src/get.rs#L39-L72),
[SQL planner](https://github.com/bohmian-ai/datafusion/blob/1a0f1af0bc6ce686e5fd25aaee000bd88f6ca17a/datafusion/functions-variant/src/planner.rs#L35-L82).

Vortex's converter recognizes the external
`try_variant_get(root, '$.path', type)` contract and leaves stricter calls
residual. Its accepted path syntax excludes literal dots in key names and array
indexes. A type cast to Utf8 is not a proven implementation of Wyrd's JSON-text
semantics.
[Converter](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-datafusion/src/convert/exprs/mod.rs#L987-L1045).

Extend the existing expression-converter seam for Wyrd's actual functions.
Map literal path elements directly to typed Vortex path elements, including
a key such as `custom.k0042` as one key. Preserve nonliteral/unsupported
operations as exact DataFusion residuals. For text extraction, reuse the
existing Arrow Variant-to-text behavior on the selected subtree or implement
an equivalent native kernel with focused semantic proof; do not infer
equivalence from function names. Record which measured predicates are native
versus residual.

### Importing shredded Arrow does not guarantee shredded-key I/O

Vortex `ParquetVariant` imports canonical and shredded Arrow storage and can
export an unshredded reference schema. That is useful semantic support.
[Import/export](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/encodings/parquet-variant/src/arrow.rs#L475-L571).

However, `TableStrategy` dispatches Struct and optionally List; a Variant
falls through to its leaf strategy. `FlatLayoutStrategy` serializes all array
buffers into one segment, and `FlatReader` requests that segment before
evaluating it.
[Dispatch](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-layout/src/layouts/table.rs#L35-L51),
[segment construction](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-layout/src/layouts/flat/writer.rs#L143-L171),
[whole-segment request](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-layout/src/layouts/flat/reader.rs#L63-L85).

Thus native encoded extraction can save compute while still reading the whole
Variant segment. It does not automatically reproduce independently readable
Parquet `typed_value` leaves. Existing Bifrost nested-leaf tests cannot simply
be relabeled.

**Chosen design:** preserve physical-policy parity with the owned structural
Variant layout described below. Do not use the default flat Variant writer.
The custom layout is additional integration work justified by the existing
independently-readable-key contract; it is not a general index subsystem.

Vortex export has explicit unsupported non-null constant Variant and layered
shredding paths. The latter concerns combined wrapper layers, not proof that
every nested Arrow Variant fails. Use actual Bifrost-shaped data to determine
reachability, and repair the source boundary if reachable.
[Export guards](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/encodings/parquet-variant/src/arrow.rs#L178-L252).

### Bloom support is not ready-made

HEAD contains a split-block Bloom aggregate, but its documentation explicitly
says not to persist its partials, and its module says the writer interface is
pending. It is absent from the frozen core aggregate set.
[Stability warning](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-layout/src/layouts/zoned/aggregates/bloom_filter/mod.rs#L261-L268),
[pending interface](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-layout/src/layouts/zoned/aggregates/mod.rs#L6-L10),
[frozen aggregates](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-edition/src/declarations/core/v2026_08.rs#L19-L37).

To preserve Bifrost's declared Bloom/FPP policy, complete a persisted Bloom
writer/pruning path in the fork, with an explicitly versioned owned wire ID
and true-negative proof. Reuse existing Bloom primitives; do not invent another
index subsystem. Do not disable all edition enforcement to write an unstable
ID. The implementation below selects that stable writer/pruner; native defaults
are not an alternative in this proposed candidate.

Keep Bifrost's claim-seeded sampling and learned cache. Replace Parquet-only
leaf-size/count discovery with the actual owned-layout child/byte evidence
described below. A recipe copied into metadata is not proof that data was
physically shredded or Bloom-indexed.

## 5. Iceberg changes are focused and truthful

Current `DataFileFormat` supports Avro/Orc/Parquet/Puffin, not Vortex.
Manifest serde uses its string conversion, so add Vortex to the actual enum,
parser/display and serialization tests; confirm file planning carries it through.
[Enum](https://github.com/bohmian-ai/iceberg-rust/blob/e849bc4fa46430e6278a4c201106cdd68dc5b244/crates/iceberg/src/spec/manifest/data_file.rs#L399-L428),
[manifest serialization](https://github.com/bohmian-ai/iceberg-rust/blob/e849bc4fa46430e6278a4c201106cdd68dc5b244/crates/iceberg/src/spec/manifest/_serde.rs#L135-L145).

Oracle's `published_files` already calls Iceberg `plan_files` for the pinned
snapshot and turns those tasks into sources for Wyrd's own scan. It refuses
deletes/encryption and does not execute Iceberg's ordinary byte reader.
See [exec.rs](../../../../crates/vala/vala-bifrost-redux/src/oracle/exec.rs)
at `published_files` and `OracleTableProvider::persisted_input`.
Keep that architecture: add Vortex file planning/format support and read the
planned files through the same Vortex source used for hot objects. A general
Iceberg Vortex Arrow reader and compaction writer are not required for this
experiment.

Change `ScribeDataFileV1::from_data_file` and
`ScribePublishedHotFileV1::data_file` so the candidate derives and reconstructs
a Vortex DataFile. Existing code hardcodes Parquet and requires row-group
split offsets. Vortex's hierarchical segments are not Parquet row groups.
Do not put arbitrary segment offsets in that field. Represent absent split
offsets honestly; the current serialized vector can be empty with the builder
omitting the optional Iceberg field. This is the selected candidate contract.

Native evidence available after close:

| Iceberg fact | Evidence source |
|---|---|
| File format | Actual Vortex magic/version plus the candidate's genuine Vortex format enum. |
| Size and row count | Observed final sink length, WriteSummary size and footer row count, checked for agreement. |
| Per-field compressed sizes | Footer::compressed_field_sizes, mapped through the embedded field-ID schema. Attribution includes auxiliary layouts; do not assume Parquet byte-accounting equality. |
| Primitive bounds/null/NaN statistics | Native file statistics, where exact/safely bounded and semantically equivalent. Respect nested nullable-ancestor omissions and inexact/truncated bounds. |
| Missing counts/statistics | Compute required exact counts during bounded writing and retain as file-bound writer evidence. Promotion independently recomputes any required metric lacking native proof through a bounded projected scan; omit optional unavailable Iceberg metrics honestly. Never fabricate zeros or use current table properties. |
| Partition, spec/sort IDs, schema IDs and table version | The exact definition and file-bound sealing metadata that wrote the object. |
| Checksum | Existing Bifrost streaming hash; Vortex WriteSummary has no checksum. |
| First row ID / sequence inheritance | Existing Iceberg v3 append/manifest assignment, preserved through the same fast-append transaction. |

[Native summary](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-file/src/writer.rs#L957-L1004),
[field statistics](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-file/src/footer/file_statistics.rs#L41-L69),
[v3 row assignment](https://github.com/bohmian-ai/iceberg-rust/blob/e849bc4fa46430e6278a4c201106cdd68dc5b244/crates/iceberg/src/transaction/snapshot.rs#L1002-L1060).

Promotion must reopen and independently derive the same available native
facts, validate schema/ID and physical policy evidence, compare against the
file-list record, and then reuse existing compare-and-swap/reconciliation.
Embedded sealing metadata is format metadata written once, not permission to
trust a supplied record without checking it against the actual object.

No necessity for a PostgreSQL table/column/index migration was found. Existing
file-list/control rows hold object paths, size, counts and JSON evidence.
Internal evidence serialization and local staged-footer types do change;
those changes still need specification, but are not automatically SQL changes.

## 6. Oracle integration: choose streaming V1 first

Use `VortexSource` inside the existing `DataSourceExec` construction, with
the Bifrost reader factory, exact table/reference schema and bounded session.
Enable supported predicate/computed-projection pushdown deliberately and record
the effective settings. Start with V1 (`scan_v2=false`), the default persistent
path. Do not introduce V2 solely because its newer cache implementation looks
attractive.
[Source API](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-datafusion/src/persistent/source.rs#L93-L125),
[options](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-datafusion/src/persistent/format.rs#L197-L236).

This avoids the inspected V2 ordered-driver branch that collects mapped
batches before returning them. It does not prove V1 is faster; it chooses the
smaller streaming integration while preserving Oracle's output semantics.
[Ordered V2 behavior](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-scan/src/execution/driver.rs#L176-L191).

Extend these existing owners rather than add another query engine:

- `TenantWarehouseReads` / `TenantParquetReaderFactory`: validated Vortex
  footer/seal cache and range reads under the same tenant and store owner.
- `hot_parquet_scan`: genuine Vortex source for staged and warehouse objects.
- `OracleTableProvider::cache_footers`, `scan_size`, `persisted_input`:
  replace Parquet row-group assumptions with Vortex natural splits/projected
  work estimates, bounded by existing query resources. Preserve uncertainty
  when statistics are unavailable.
- `ScanSizer` and worker scan diagnostics: truthful selected/decoded-byte,
  split and scan-count readings, not invented Parquet row-group counts.
- `OraclePhysicalExtensionCodec`: preserve remote-source placeholders and
  local follower source resolution. Native Vortex plans need not cross the
  wire if they stay below the existing resolved-source seam; verify that path
  before adding a codec.

Caches must be process-owned and content-identity keyed. Vortex's per-source
weak maps alone do not create persistent cross-query caching. Staged scratch
paths remain uncached/reuse-safe. Retain existing object-existence and
tenant checks on cache hits.

Use `BifrostStorage` as the object-store client and node-wide limiter.
Do not create Vortex's cloud registry/client beside it. Bound read fanout and
in-flight decoded chunks using the admitted role/query budget. Native defaults
of 192 requests per source and host-sized CPU pools are not that budget.

## 7. Recovery and failure paths

Keep canonical Arrow IPC WAL, batch identity, claim membership and operation
IDs, fencing, permission decisions, and asynchronous append acknowledgement.
File-format work must not add catalog/recording waits on request paths.

Affected local file owners include:

- `hot_stage.rs`: staged footer proof, bounded preflight, RunFooters metadata
  and replay registration.
- `claim_sample.rs`: projected staged readers and before-decode workspace.
- `claim_merge.rs`: run cursors, schema/layout validation and decode estimates.
- `staging.rs`, `staging_runtime.rs`, `persistence.rs`: publication recovery,
  object format validation and observed evidence decoding.
- `file_list_writer.rs`, `claim_publication.rs`: exact new file evidence
  through the existing fenced transaction.
- `hot_source.rs` and tail/follower consumers: preserve lease lifetimes and
  local-authority transitions with the new staged metadata.

Reject corrupt/missing/foreign metadata before row decode. Failed encoding
keeps WAL/staged custody; ambiguous upload/publication keeps the original
claim/operation identity; promotion reconciliation re-derives the same object
evidence; reader leases delay local deletion. These behaviors belong to the
existing owners, not new Vortex-specific state machines.

## 8. Implementation order and proof

The first code change should be dependency/source unification in a pinned
Vortex fork and one Bifrost-owned file/scan integration proof. Inputs must use
the actual native-event and span schemas, managed fields, binary IDs, and
canonical/shredded/residual Variant. Assert exact values and our actual
`variant_get_text`/path predicates, plus tenant rejection before decoding.
A test using only primitive columns or upstream `try_variant_get` would miss
the real adapter gaps.

Then complete the existing staged merge and publication/promotion journey.
Observe both hot-published and Iceberg-backed reads and the authority handoff;
a Vortex file being readable directly does not prove this flow.

Reuse focused owner coverage:

- `oracle/exec.rs::hot_parquet_refuses_foreign_or_missing_footer_tenant_before_any_row`
  and staged-tenant tests, adapted to genuine Vortex objects.
- `oracle/nested_pushdown.rs::variant_key_reads_decode_only_their_leaves`,
  nested/residual/list variants and typed-statistics safeguards. Preserve the
  property through the selected owned structural layout; do not weaken
  those assertions.
- `scribe/promotion.rs` deterministic evidence round-trip and exact DataFile
  reconstruction/object-mismatch tests.
- `scribe/claim_merge.rs` ordering/schema refusal, staging/publication crash
  recovery, and live-reader lease tests at their existing owner.
- `wyrd-testing/tests/bifrost/scribe/write_read.rs`,
  `forge/scribe_promotion.rs` and `oracle/distributed.rs` for connected SDK
  and participant behavior.

Available lanes, inspected but not run:
`test:bifrost:integration:redux`,
`test:bifrost:journey:scribe`, `test:bifrost:journey:forge`,
`test:bifrost:journey:oracle`, and the existing
`benchmark:l1:bifrost-reads` / `benchmark:l1:bifrost-writes`.

The harness must recognize actual Vortex files in its existing discovery,
stored-byte, residence/sizing and report owners, and prove promotion rather
than infer it from extension/size. Keep equivalent fixture and load controls.
Compaction is excluded consistently, with no failed compaction work hidden in
one arm. Do not add a benchmark runner, measurement script or threshold.

## 9. Concrete file contract

The following types are design sketches, not additional public APIs or code
already present. Implement their ownership by replacing the existing Bifrost Parquet-specific
format/file owner in the candidate; do not put these server types in wyrd-spec.

```rust
struct VortexFileIdentityV1 {
    tenant: DataTenantId,
    table_version: /* existing immutable table-version identity */,
    schema_fingerprint: /* existing fingerprint type */,
    arrow_schema_sha256: [u8; 32],
    spec_id: i32,
    sort_order_id: i64,
    partition: /* existing typed partition tuple */,
    recipe: /* exact retained writer/layout recipe */,
}
struct ValidatedVortexFile {
    original_schema: Arc<Schema>,
    identity: VortexFileIdentityV1,
    native: /* footer/layout/statistics evidence */,
}
```

Use three keyed native metadata segments: the existing tenant key (unchanged
spelling/value encoding), `wyrd.bifrost.schema.v1` (Arrow IPC Schema message,
not a stream of rows), and `wyrd.bifrost.identity.v1` (deterministic serde
encoding of the sketch above). A v1 decoder accepts exactly its defined
fields/types and rejects duplicate keys, unsupported version, malformed IPC,
and trailing data. Bound lengths by the existing accepted schema/definition
limits before allocating/decoding; reject a file exceeding those limits.
Do not invent a separate arbitrary schema-size restriction. Three keys fit
the native maximum of sixteen. IPC includes every nested field's metadata,
Iceberg field ID, Variant extension, logical Arrow type and nullability.
The recipe includes the selected edition set, structural-layout versions,
learned typed-storage schema, sort/partition recipe, and ordered Bloom
(field ID, physical type, resolved FPP) entries. It contains immutable writing
facts, not mutable table properties, live catalog state or duplicate rows.

The SHA is over exact IPC bytes. The whole-object SHA remains the existing
sink/file-list digest; it cannot be inside its own file seal. This metadata
is a file-bound consistency seal, **not a signature** and not independently
trusted authorization. Before publication the writer checks footer DType,
rows/size and physical layout against the produced schema/recipe. Promotion
repeats those checks on the unchanged stored object and compares existing
claim/file-list identity/digest evidence. Where the existing path requires
whole-object digest verification, retain that read; do not substitute the
schema digest or call the seal cryptographic authentication.

> Superseded by spec revision 6: the reader proves tenant before decode, as
> Parquet does; the validation sequence, callback contents and cache key below
> beyond that are not required. Caches stay path-keyed as today.

Post-open validation is ordered as follows: bounded footer/metadata parse;
authenticated tenant vs path vs both tenant declarations; retained table
version lookup already held by caller; exact IPC digest/schema/field-ID and
fingerprint validation; Arrow-to-Vortex logical DType equality; physical
layout and auxiliary-policy validation; native rows/size/metrics agreement;
only then data decode or schema evolution. Failure uses the existing tenant,
corruption/schema-drift or resource error projection at that owner and emits
no rows. An unknown layout/edition also fails closed. No catalog lookup,
permission check or PostgreSQL wait is added to append acknowledgement.

Patch `persistent/opener.rs` directly after `open_read` to invoke a
Bifrost-supplied validation callback before constructing the scan/schema
adapter. Extend `VortexReaderFactory` with that narrow callback and validated
original-file-schema result. The callback has the authenticated binding and
retained definition; an upstream DType-to-Arrow reconstruction is insufficient.
Use embedded IDs to map the original file schema to the current projected
schema through existing schema-evolution rules: rename by ID, add nullable
missing fields as null, permit only existing widening rules, reject ID reuse
and incompatible types. Never silently match a renamed field by position.

The process footer/schema/layout cache key is existing immutable object
identity (path + size + version/ETag or existing verified digest), tenant,
file table-version, schema digest and owned wire edition. Schema adaptation
also keys on the requested table-schema identity. A differently projected
query can reuse validation; a different tenant, replacement object or target
schema cannot reuse an adapted result. Keep existing cache-hit existence/
staleness checks. Local staged identities include generation/lease identity
and are not reusable under a replaced scratch path.

## 10. Variant layout and exact function execution

Own `wyrd.variant.v1` in the pinned Vortex fork, alongside its ParquetVariant
encoding. Extend `TableStrategy` dispatch for logical `DType::Variant`, before
its leaf fallback. The layout implements the actual `LayoutStrategy::write_stream`,
`VTable::{deserialize,nslots,slot_to_child,child_dtype,child_type,new_reader}`
and V1 `LayoutReader` interfaces. Reuse `StructStrategy`'s ordered child-stream
fanout, `SequencePointer`, `SegmentSinkRef` and `LazyReaderChildren`; do not
create another file writer or byte reader.

For each chunk, first import or build **standard shredded Arrow Variant**
using the existing Arrow/Iceberg shredding policy and claim-seeded learned
schema. Feed its corresponding ParquetVariant children to these fixed slots:

| Slot | Type and presence | Physical meaning |
|---|---|---|
| 0 | nonnull Boolean, only if logical root nullable | outer row validity |
| 1 | nonnull Binary, always | standard Variant metadata dictionary |
| 2 | nullable Binary, when present in physical storage | residual `value` |
| 3 | exact typed storage DType, when present | `typed_value` |

Metadata records presence bits and the serialized typed-storage DType; at
least residual or typed storage must exist. Every present child has the root
row count. It is not a nullable Struct around all children: metadata remains
nonnull even for invalid outer rows. Preserve canonical metadata/residual
bytes, typed null vs absent vs Variant null, and the standard rule that a
shredded object key is absent from the object's residual. A learned field
that has exceptional types retains its standard residual wrapper. Preserve
exact child nullability and scalar/struct/list storage rules accepted by
`ParquetVariant::try_new`; validate those invariants during deserialization.
Do not coerce all learned children to strings or drop residuals.

Each child uses the descended structural dispatcher. Typed objects recurse
through normal Struct layouts, including wrapper `value` and `typed_value`;
metadata and residual are separate binary leaf layouts. Arrays of objects
need independently-readable element leaves too: reuse the inspected
`layouts/list/{writer,reader,expr}.rs` element/offset/validity implementation,
freeze that implementation under **`wyrd.list.v1`** and register its own
VTable/ID instead of enabling all unstable upstream layouts. Offsets have
N+1 entries, checked monotonic/range bounds, and the same element range
mapping as its current reader. The owned wrapper is necessary because upstream
explicitly labels `vortex.list` experimental. Changes to either owned wire
shape require a new ID; never reinterpret v1 under an updated dependency.
[Structural dispatcher](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-layout/src/layouts/table.rs#L35-L51),
[list contract](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-layout/src/layouts/list/mod.rs#L42-L143).

The Variant reader's normal full-column projection reads all required children
and reconstructs a complete native ParquetVariant array, then exports the
original logical Arrow Variant schema. Repair the inspected constant/layered
export guards by canonicalizing those selected values through the same Arrow
Variant implementation; do not reject valid accepted Bifrost values simply
because one native shortcut is missing. This is bounded per chunk and counted.
A partial internal projection must never be returned as the complete Variant
column.

For literal object-key extraction, the custom reader instead requests outer
validity, root metadata and **only** the paths identified by the current
`VariantGet::required_input_fields`: typed ancestors plus final selected
subtree, or the first unresolved residual subtree. Include wrapper validity
at every traversed level. Construct the partial storage shape accepted by the
existing Arrow extraction kernel only inside that extraction; unrequested
siblings never become fabricated user-visible fields. Full selected objects
include their entire selected subtree. List projection maps to element ranges
and requests its offset/validity plus selected element leaves. Native pruning
uses only statistics whose ancestor validity and residual guards are proven;
otherwise retain the predicate. `filter_evaluation` intersects its answer
with the incoming row mask; projections produce exactly the mask's true rows.
`register_splits` delegates to required children in outer-row coordinates.
No V2 `new_plan` implementation is required for the chosen V1 path.

Implement the shared semantic helper **once in the existing DataFusion
functions-variant owner**: expose literal path parsing, required storage paths,
stored-value proof and selected-Variant evaluation/text rendering from the
current `get.rs` implementation. Both its ScalarUDF and the Vortex converter/
kernel call that helper. This avoids two definitions of JSON rendering and
shredded-leaf proof. The Vortex adapter depends on that exact fork package;
it does not import a second upstream Variant package family.

Extend `vortex-datafusion/src/convert/exprs/mod.rs` for the actual function
identities `variant_get` and `variant_get_text`. An owned in-memory Vortex
expression/kernel carries `Vec<Key(String)|Index(i64)>` and the output mode,
not a dotted JSONPath string. Literal dots, quotes and empty object keys remain
one key; integer paths retain current conversion/index semantics. The kernel
uses the shared helper on the selected Arrow-compatible storage. Its output
is canonical nullable Variant for `variant_get`, nullable Utf8 for
`variant_get_text`, with original extension metadata on Variant results.
Null root/path, missing key/index, Variant null and mixed incompatible shapes
follow current `get.rs`; out-of-range/negative indexes must follow that helper
rather than an invented native convention. Strings return their contents;
nonstring scalars/objects/arrays render through current `VariantToJson`,
including escaping, number and nested-container behavior. Arrow text casts
are allowed **only** for the exact `stored_value` proof: integer, Boolean or
string typed value, null residual, and correct ancestor validity. Floats,
decimals, temporal/binary/objects/lists are not cast-to-text shortcuts.
[Exact field and stored-value proof](https://github.com/bohmian-ai/datafusion/blob/1a0f1af0bc6ce686e5fd25aaee000bd88f6ca17a/datafusion/functions-variant/src/get.rs#L126-L254).

Computed extraction and comparisons using these kernels execute in V1 at the
source, on selected storage. Dynamic paths and expressions unsupported by the
converter remain exact DataFusion residuals. Current Parquet already requests
the whole root for dynamic paths or an array-index extraction: retain that
honest fallback, while preserving independently-readable element/key leaves
for the existing static projection cases. Unsupported **surrounding** SQL
operators may still consume a pushed static extraction; do not force the full
root merely because the surrounding operator stays in DataFusion. Record
actual native/residual placement in existing diagnostics.

End to end: accepted canonical Arrow -> unchanged claim sample/learned schema
-> standard shredded storage -> owned Variant/List structural children ->
compressed native leaves/zones -> validated footer/layout -> required child
range reads -> shared extraction kernel -> original Arrow values or Utf8 ->
ordinary DataFusion residual/output. Stage runs retain their current
unshredded recipe; final files retain learned shredding. Merge and sample use
the same validated reader, and learned-layout feedback counts actual typed
children/bytes, not the mere presence of the recipe in metadata.

## 11. Persisted Bloom policy

Own a thin **`wyrd.bloom.v1`** layout wrapper at the selected column's existing
layout strategy; its data child is the ordinary native compressed layout.
Its auxiliary directory identifies field ID, exact physical type, resolved
FPP, row-zone start/count, bitset length, algorithm version and segment ID.
The directory and filters live in the file, not an external index. Use zones
of at most 8,192 outer rows, with smaller byte-shaped chunks for oversized
rows; all zones cover the column exactly once with no gaps or overlap. Index
granularity may differ from Parquet row groups and must be reported honestly.

Reuse the current Arrow fork's public `parquet::bloom_filter::Sbbf`:
`new_with_ndv_fpp`, `insert`, `write_bitset`, `new`, and `check`. Persist raw
little-endian split-block bytes, not Vortex's unstable Bloom partial or a
Thrift header whose length must be guessed. Algorithm edition v1 means the
current Parquet split-block algorithm and its XXH64 seed-zero hash; numeric
Int32/64 use little-endian two's-complement bytes, Utf8 uses exact UTF-8 bytes,
Binary/FixedSizeBinary use exact value bytes. Implement this input conversion
once for both writer and predicate lookup. Field type in the header prevents
cross-type reinterpretation. Check length is nonzero, a multiple of 32 and
within the admitted size **before** `Sbbf::new` (which otherwise silently
ignores a remainder). Put this wrapper alongside the other owned layouts in
the Vortex fork and depend on the exact existing Arrow-fork Parquet package
for these primitives; do not copy its hash/filter implementation into Wyrd. No float/NaN/zero normalization question exists in this
policy: the current catalog permits only those five type families.
[Reusable SBBF interface](https://github.com/bohmian-ai/arrow-rs/blob/cc90137cae3ce946a77eff045df4440a800e02ae/parquet/src/bloom_filter/mod.rs#L379-L455),
[hash insertion/lookup](https://github.com/bohmian-ai/arrow-rs/blob/cc90137cae3ce946a77eff045df4440a800e02ae/parquet/src/bloom_filter/mod.rs#L548-L560).

Resolve columns and FPP from the **retained table-version's writer recipe**.
Current `PhysicalLayout` carries the ordered eligible column union and current
`parquet/writer_properties.rs` supplies `BLOOM_FPP=0.01` for all columns; it
has no per-table FPP setting. Factor that existing value into the shared
recipe owner used by both writers rather than hardcoding another Vortex
constant. If the retained recipe supplies per-column FPP, persist/use that
resolved value. Empty union means no Bloom wrappers. Size each zone with its
row count as the upper bound on distinct nonnull values and validate computed
size/FPP before allocation; avoid clamping a too-large filter while still
claiming its requested FPP. Split the zone if necessary. Nulls are not inserted;
all-null/empty zones use null/value counts for pruning and still have explicit
coverage. Duplicate insertion is harmless. Folding is unnecessary initially.

The V1 wrapper's `pruning_evaluation` recognizes only equality/IN constants
that can be exactly represented in the indexed physical type. Reject lossy
casts, collation-changing comparisons and incompatible literals as
**not prunable**, never as absent. For SQL `= NULL` rely on SQL validity logic;
IS NULL/NOT NULL use exact counts, not membership. A negative lookup removes
the zone; a positive lookup preserves it. AND may prune from any proven false
conjunct; OR only when every branch is proven false. Other expressions pass
through to normal min/max pruning/filtering. It is a necessary-condition
filter, never a substitute for evaluating the SQL predicate. Equality to an
existing value must retain every containing zone. Filter failure/corruption
is a typed read error for an invalid v1 file, not silently accepted evidence.
(Superseded by spec revision 6: an unreadable filter is skipped and the
predicate evaluated normally, as on Parquet.)

The writer holds one admitted filter per active declared column for one zone;
flushes filters and data through existing SegmentSink sequencing, then releases
them. Directory growth is charged and bounded with file rotation; reader
loads only relevant directory/filter segments under the existing range-store
limiter and CPU lane. A filter/cache entry retains its charge until eviction.
No global index service or unbounded eager load of every filter.

(Superseded by spec revision 6: promotion compares the set of columns that
actually carry filters with the policy, as Parquet promotion does.)
Promotion checks actual layout IDs and child headers, exact field IDs/types/
FPP, full row coverage and segment bounds against native row counts and the
retained policy, and compares the ordered union with the seal/file-list.
A declaration alone is insufficient. Like Parquet promotion, this verifies
physical filter presence/shape, not a mathematical membership proof by
rescanning every row. The writer and zero-false-negative regression tests own
that correctness. The unchanged object carries all Bloom evidence into the
Iceberg snapshot; no rewrite or reconstruction from today's table properties.

Register `wyrd.variant.v1`, `wyrd.list.v1` and `wyrd.bloom.v1` in one narrow
owned edition **`wyrd2026.11.0`**, enabled with `core2026.08.3`. Explicitly
include only required core encodings and owned layouts. No preview Bloom
aggregate is enabled, and edition enforcement remains active. Store the same
edition identity in the file recipe and cache key. Wire/API source upgrades
are implementation-owned only if they preserve this contract; a changed
representation gets a new owned ID/edition.

## 12. Concrete execution and memory contract

> Superseded in part by spec REQ-007 revision 5: Vortex runs under the current
> Parquet memory governance (admitted Oracle pool charged by operators above
> the scan; Scribe claim reservations). The per-allocation fallible budget
> interface, selected-path fallibility port and allocation-site audit below
> are no longer required, nor is the codec/API exclusion list or disabled
> dictionary layout they motivated: Vortex uses its default compressor. CPU
> lanes, runtime handle and cancellation remain; concurrency uses Vortex's
> default (spec revision 7). Rule:
> the Vortex path does nothing the current Parquet path does not do.

Resource integration needs a real Vortex fork patch; an allocator constructor
and optimistic byte estimate do not solve it. Use the existing process
resource root, not another pool:

- Scribe backing: `ScribeResources::try_acquire_memory(ScribeMemoryRequest)`
  with the existing category/shard/claim lifecycle and `ScribeMemoryLease`.
- Oracle backing: the admitted query's governed DataFusion `MemoryPool`,
  `MemoryConsumer`/`MemoryReservation::try_grow`; cache allocations use the
  existing process cache holder rather than surviving on a finished query.
- CPU backing: `CpuLanes::dispatch_blocking(context, closure)` for `spawn_cpu`,
  not native Tokio `spawn_cpu`. Existing synchronous Scribe work uses
  `run_blocking`; disk/cloud blocking waits use `CpuLanes::off_lane`.

The Executor's async/io tasks use the existing Tokio Handle. A CPU task returns
an abort handle controlling an async dispatcher that waits for the existing
lane then dispatches the closure. Cancellation while queued withdraws its lane
request. A started closure keeps captured leases until its bounded chunk ends;
its result is discarded on cancellation. Never block a Tokio worker while
acquiring a lane, and do not recursively wait on child CPU tasks while holding
the only parent lane: orchestration/waiting is off-lane. `spawn_blocking_io`
uses the existing blocking runtime with store/disk admission, not a CPU lane.
No ad hoc runtime, Rayon pool or new process governor.

Add a **safe fallible budget interface in the Vortex fork**, separate from
`allocator_api2::Allocator`:

```rust
trait AllocationBudget: Send + Sync {
    fn try_reserve(&self, capacity: usize) -> Result<Box<dyn CapacityLease>, BudgetError>;
}
// A lease releases on drop; resize is fallible and preserves old capacity on error.
trait CapacityLease: Send + Sync {
    fn try_resize(&mut self, capacity: usize) -> Result<(), BudgetError>;
}
// Proposed selected-path APIs; names are illustrative.
Allocation::try_allocate(layout, allocator, budget) -> Result<Allocation, AllocationError>;
Allocation::try_grow(new_layout) -> Result<(), AllocationError>;
BufferMut::try_with_capacity_in(...); BufferMut::try_reserve(...);
```

Put the lease beside allocator/layout in `vortex-buffer/src/allocation.rs::Allocation`;
retain it through freeze/slice/clone/Arrow export using the existing backing
owner (one underlying allocation, one charge). Reserve actual allocated
capacity including alignment overhead **before** allocation. For grow, reserve
the old+new transient peak if the allocator can move; only release old capacity
after success. Failure restores old allocation/charge. Map OS allocation
failure and budget refusal to errors in this path, never `handle_alloc_error`.
External Arrow input imports retain their existing root charge; copies get
new charges. Vec adoption may transfer an existing lease only from a charged
owner; otherwise reserve its capacity before adoption. Cache transfer must
acquire destination ownership before releasing source and fail/skip caching
if unavailable. No unsafe implementation or lint exception is needed in Wyrd;
raw allocator mechanics remain within the existing Vortex allocation module.

This entails a **selected execution-path fallibility port**, not only adding
three functions: propagate results through native leaf compression/decompression,
selected encoding builders/kernels, structural layout writers/readers, IPC and
Arrow export buffers reachable from this session, and the custom Variant/Bloom
kernels. Replace selected-path infallible growth/adoption with the fallible
APIs. Bound compressor sampling and codec workspaces using checked codec
upper-bound formulas and admitted scratch before calling their existing
infallible third-party routines. Metadata/Vec/string/hash structures and Arrow
builders also need admitted capacity before construction/growth; they are not
covered merely because Vortex buffers are covered. The shared Variant text
helper must preflight JSON rendering capacity from selected bytes, lengths and
type bounds (including escaping), reserve it, and produce bounded chunks.
Do not charge one whole-query upper estimate and forget retained outputs.

Freeze the session to core edition plus selected compression strategy and
(Superseded by spec revision 7: Vortex default concurrency.)
explicitly set compression/zoned concurrency to **one per admitted file scan
or writer initially**; shared CPU lanes still allow separate admitted work.
No spawned child queue may retain more than one charged chunk per active
child, and a fanout must reserve its cumulative child/scratch/output envelope
before handing off input. Byte-shaped chunking splits before admission when
possible; a single accepted large row keeps its existing intrinsic envelope
or fails with the existing resource error, not an arbitrary new row limit.
Backpressure counters may assist scheduling but never authorize allocation.
A variable-size buffer without a proven upper bound uses fallible growth.

This is the concrete patch scope and a meaningful cost of adopting Vortex.
The implementation must audit the selected session's transitive allocation
sites and prove every reachable admission failure returns a typed error.
It need not port unused codecs, GPU, V2 or Python. Any unsupported codec/API
must be excluded from the session rather than leaving an infallible uncharged
route enabled. The integration cannot be declared complete if this coverage
is missing; do not benchmark a candidate that can abort on budget refusal.

Footer/identity decode, compressed reads, coalescing buffers, index filters,
decoded arrays, selection masks, output conversion and queued batches all own
charges. The stream may release scratch after each chunk but retains output
ownership until consumers release its backing. Cancel/error drops queued IO,
leases and tasks; a running CPU chunk finishes boundedly. Upload failure calls
the existing multipart abort path; WAL/stage custody and fence/claim identity
remain recoverable. Memory failure introduces no durable state transition.
Existing admitted waits for CPU/IO remain; no new permission/catalog/audit/
publication wait appears in append/query request setup.

## 13. Connected patch and proof plan

One implementation task owns this entire connected path, including forks.
Keeping it one task is a grouping decision, not a claim that it is a small
manifest-only change. Implement in this order without an intermediate
production deployment:

| Owner | Exact change and caller/output contract |
|---|---|
| Pinned Vortex fork manifests / root Cargo source patches | Current DF55.1/Arrow60 source identity; bohmian Variant package aliases; no shared-stack upgrade. Compile proof must show one interacting Arrow/DF graph. |
| Vortex buffer/memory session, selected codec/layout/Arrow paths | Safe budget leases, fallible selected-path allocations, bounded strategy concurrency; typed refusal and retained backing ownership. |
| DataFusion `functions-variant/src/get.rs` | Extract shared existing semantics/field-requirement helper; existing UDF callers preserve behavior; Vortex kernel uses that same helper. |
| Vortex `layouts/table.rs`, new narrow owned Variant/Bloom VTables, frozen List implementation, edition registration | Native independently-readable typed/residual storage and persisted filters, no logical schema change. |
| Vortex `persistent/{reader,opener}.rs`, converter | Predecode validation/original schema callback, actual Wyrd functions, streaming V1, existing store/CPU/memory adapter. |
| Bifrost existing format/footer/recipe owner | Identity IPC/seal, exact metrics/policy validation, shared resolved FPP, conversion estimates and native layout evidence. Existing Parquet-only assumptions cannot represent the selected format. |
| `scribe/{parquet_writer,claim_merge,claim_sample,hot_stage}.rs` | Replace candidate encoder/cursors/preflight at current boundary; preserve seeded learned layout, ordering, sink hashing/fsync/upload and rotation. Rename an owner when its responsibility becomes Vortex; no format plugin framework. |
| `scribe/{promotion,file_list_writer,claim_publication,staging,staging_runtime,persistence}.rs` | Genuine format/evidence, optional absent split offsets, recovery/reconciliation and exact object custody. |
| Iceberg `spec/manifest/{data_file,_serde}.rs` | Genuine Vortex enum/string and manifest planning; unchanged fast append/v3 lineage. General Iceberg byte reader unnecessary. |
| Oracle `exec`, nested pushdown, reader/store/footer cache and scan sizing | Same source for hot/staged/manifest planned files, ID-based schema adaptation, V1 first batch, truthful projected bytes/splits; follower resolution stays at current seam. |
| Existing capacity query/harness owners | Actual extension/bytes/layout accounting for both artifacts; same fixtures and promotion assertions. No new runner. |

First vertical proof after source unification: write one actual Bifrost-shaped
batch using the owned layouts and bounded session; close/reopen through the
Oracle validation/source seam; extract a selected shredded key and full Variant;
prove an unrelated typed sibling segment was not read. Also refuse foreign
identity before any payload request. This simultaneously exercises the real
API seams instead of proving only primitive upstream examples.

Then adapt/extend the existing tests as follows; these are planned actions,
**not executed results**:

| Existing owner/setup | Actions and assertions |
|---|---|
| `oracle/exec.rs` foreign/missing tenant and staged scans | Valid file, foreign tenant, missing/duplicate seal, IPC-ID/type/nullability mismatch, altered object/cache identity: zero emitted rows and zero payload requests on refusal; cache hit preserves existence check. |
| `oracle/nested_pushdown.rs` key/nested/list/absent cases | Same learned and residual rows, mixed types/nulls, literal dotted/empty keys, nested lists and out-of-range/dynamic index paths; compare complete values and exact text to baseline helper; IO spy proves expected leaf-only reads for supported cases. |
| Same typed-statistics cases | String/integer/Boolean stored-value guards; objects/floats render exact JSON; nonnull residual prevents typed-only pruning; nullable ancestors never fabricate exact bounds. |
| Owned layout unit/integration proof | Full Variant roundtrip canonical/shredded/residual/constant/nested wrappers, slots/types/offset bounds; corrupt/unknown ID rejected under edition enforcement. Compare partial extraction against full extraction for the same rows. |
| Bloom existing recipe + new wrapper proof | All five type families, empty/all-null/duplicate values, every inserted value and equivalent exact literal retains all matching zones; absent values may prune. IN/AND/OR/null/lossy cast cases compared to unpruned SQL. Malformed sizes/coverage/type/FPP/columns fail validation; unchanged-object promotion preserves headers and digest. |
| Resource owner failure injection + current lane tests | Deny initial allocation, grow, JSON output, filter/cache transfer, compressor scratch and queued child envelope; operation returns busy/resource error, no abort/leak/poison. Hold outputs across stream polls and show charge remains; cancellation queued/running, one CPU lane and blocked IO show no deadlock (spec revision 6: no blanket Tokio-worker CPU ban). |
| `claim_merge.rs` and staging/publication crash owners | Sorted multi-run merge, schema rejection before decode; crash/ambiguous upload/publication/reconciliation preserve row count, exact object/operation identity and custody; active reader delays stage deletion. |
| `scribe/promotion.rs` exact DataFile/object mismatch | Native rows/size/metrics agree, IDs survive rename/widen/add-null evolution, absent split offsets remain absent, wrong physical policy fails; same object path/digest enters v3 snapshot with existing sequence/row lineage. |
| SDK `scribe/write_read.rs`, promotion journey, `oracle/distributed.rs` | Read actual native-event/span shapes before and after authority handoff; compare hot vs snapshot rows/text and tenant errors, distributed follower uses same bounded validated source; no lost/duplicated rows. Forge compaction stays disabled. |

Use the existing focused inline/nextest tests and integration/journey lanes
listed above, plus normal changed-fork checks at their owner. Test names for
new cases are implementation-owned; assertions above are the contract. The
allocation audit must identify tested selected paths and any excluded codecs;
a green primitive roundtrip alone is insufficient. No hook-driven unrelated
test or source edits belong to this task.

Task 2 starts only after Task 1 passes that connected correctness/resource
proof. Run the existing benchmark harness against unchanged baseline and the
complete candidate using agreed fixtures, retained layout declarations and
request controls. Include actual persisted bytes (auxiliary metadata/indexes
included), write/merge/promotion cost, first-batch/request latency and resource
accounting already available in the harness. Shared harness corrections apply
equally. Report actual native/residual predicates and physical layout choices;
no invented speed threshold or forced favorable workload.

The maintainer-facing recommendation is to adopt this **complete integration
proposal** as the candidate design. It preserves the agreed guarantees and
makes the custom work visible in the switching decision. Updating the owning
architecture's Parquet-specific experimental contract requires agreement
before implementation; routine layout slot names, callback method names and
fallible API decomposition do not require another option-selection exercise.
No other foundational design choice is intentionally deferred. All API/build,
allocation-coverage and runtime claims remain proof obligations of Task 1;
none have been represented as completed here.
