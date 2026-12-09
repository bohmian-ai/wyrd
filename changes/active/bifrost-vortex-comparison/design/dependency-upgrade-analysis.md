# Dependency foundation for the Vortex experiment

Status: recommended source-based design; dependency resolution and builds unrun.

## Recommendation

Forward-port the required DataFusion/Arrow patches to **DataFusion 56.0.0 +
Arrow/Parquet 60.2.0**, use **Vortex 0.95.0**, and carry the **current Iceberg,
compaction and distributed forks forward on that same graph**. Do not rebase
our entire Iceberg fork onto the latest independently numbered Iceberg release
or replace it with the relocated integration project. This is one coherent
foundation, with the existing Bifrost semantics preserved.

This is the simpler complete *dependency foundation* because Vortex uses its
released DataFusion API family directly, Arrow remains in the same major
family, several current DataFusion fixes are already upstream, and Iceberg's
load-bearing contracts stay in their current owner. It is **not** evidence
that forward-porting all our patches requires fewer changed lines than
backporting the Vortex adapter. The latter could have a smaller initial diff:
Vortex 0.95 still implements the legacy FileOpener seam also present in our
current DataFusion. It would, however, add an intentional older-DataFusion
Vortex compatibility line while retaining fixes now supplied by upstream.
No compile evidence presently settles the exact correction count either way.

The upgrade does not eliminate the owned Variant/List/Bloom layouts,
file-bound schema validation, exact Variant function adapter or bounded
runtime work in [conversion-analysis.md](conversion-analysis.md). Those are
required by the existing behavior even on the newer graph.

## Exact inspected sources

Wyrd: `9a3cb36fe1f48e970a14cf38024724bd5530bebd`.
Current fork revisions: DataFusion `1a0f1af0bc6ce686e5fd25aaee000bd88f6ca17a`,
Arrow `cc90137cae3ce946a77eff045df4440a800e02ae`, Iceberg
`e849bc4fa46430e6278a4c201106cdd68dc5b244`, compaction
`21ceaf7172d7666e30e2f8527e70f22a7aea9741`, distributed
`bbbd1d9af4633499b736a98da62868ce32bc3d16`.

| Selected component | Immutable source and compatibility evidence |
|---|---|
| DataFusion 56.0.0 | [`7e7ae72a820e2bf87da1205b96639fba334ed2f7`](https://github.com/apache/datafusion/blob/7e7ae72a820e2bf87da1205b96639fba334ed2f7/Cargo.toml): Arrow/Parquet `60.1.0` caret requirements; object_store `0.14.2`. |
| Arrow/Parquet 60.2.0 | [`5d46410e46b2f5c09fc5dbdef856efcc28541c85`](https://github.com/apache/arrow-rs/blob/5d46410e46b2f5c09fc5dbdef856efcc28541c85/Cargo.toml): same Arrow60 family; compatible with those caret requirements. |
| Vortex 0.95.0 | [`7c61ab62bd0e286e9165b042062a1eabe220fc71`](https://github.com/vortex-data/vortex/blob/7c61ab62bd0e286e9165b042062a1eabe220fc71/Cargo.toml): DF56, Arrow60.1 caret, object_store0.14.2. |
| Iceberg retained fork | Keep `e849bc4...` ancestry and APIs; advance its DF declarations from55 to56 and resolve its Arrow60 requirements against the single selected60.2 fork. Keep sqlx0.9. No unrelated upstream rebase. |
| Compaction retained fork | Keep `21ceaf7...`; advance DF55 requirement to56 and every Iceberg git reference to the new retained-fork commit. Its Parquet60 requirement resolves against the same60.2 fork. |
| Distributed retained fork | Keep `bbbd1d9...`; advance DF/proto55 to56 and keep Arrow60/object_store0.14 on the same selected sources. Preserve its worker cleanup and metrics patches. |

These manifest constraints permit the selected family; that is source evidence,
not a completed Cargo resolution. The selected fork commits do not yet exist.
Implementation must create immutable derived commits and resolve one interacting
Arrow/Parquet/DataFusion universe before claiming success.

Released Iceberg **0.11.0**, inspected at
[`20eb0feddac8f40bb9e9108a0744b7f356d69480`](https://github.com/apache/iceberg-rust/blob/20eb0feddac8f40bb9e9108a0744b7f356d69480/Cargo.toml),
uses Arrow58.4, DataFusion54 and sqlx0.8.1. It is not the matching upgrade.
The relocated `apache/datafusion-iceberg` main line targets DF56 but is a
separate integration and still does not supply our retained-definition,
catalog and lifecycle contracts. Neither fact justifies replacing our core.
The previous Vortex analysis inspected develop `fbcb7f9...`, **240 commits after
0.95.0**; use the release ref above for implementation and revalidate any
referenced API instead of equating release with develop.

## DataFusion: retain behavior, drop superseded patches

The fork starts after the shared Arrow60 upstream commit
`b631f2c7d92d0a38637a8d8ae980e2474b891f34`. Compare the final behavior of its
patch groups, not a blind replay of every commit: some commits only change
pins, format, lockfiles or revert an earlier experiment.

| Current patch group / exact commits | Disposition on DF56 and concrete patch boundary |
|---|---|
| Custom struct access `4691b04aa`; UDF requirements `df3ed885b`; policy fixes `99fe57021`, `4714abecb`; cast rebuilding `97f38de12` | **Retain/forward-port.** DF56's `ScalarUDFImpl` has `struct_field_mapping`, but lacks our `struct_field_access`, `InputFieldRequirement`/`required_input_fields` contracts. These are different responsibilities. Port expr/physical-expr hooks and projection-read-plan/nested-schema-pruning policy together. |
| Nested statistics `0ae3bf9b9`; stored typed values `603f257a5`; exact-bound guard `8d6d6bf58`, `9c724e501` | **Retain.** Port `datafusion/pruning/src/file_pruner.rs`, UDF `StoredValue`, scalar-function field access and Parquet pruning together. Unknown/inexact/nullable/residual bounds must stay conservative. A newer leaf resolver is not equivalent to these proofs. |
| External per-file planner `fc9e375f2`, `202c5e101` | **Retain API; adapt implementation.** DF56 has no fork `physical_plan.rs` public `PerFileParquetRead{Input,Plan,Planner}`. Expose the same IO-free logical/physical adaptation, projected schema/mask, row filter and row-group/page predicate output using the new opener helpers; do not copy the old opener. |
| Variant feature `b86808d88`, string-leaf fast path `2183432dd`, validation ownership `ab03f6835`, filter retention `220fc50b3` | **Retain.** DF56 has no `functions-variant` package. Port its SQL operators, JSON constructors, metadata/casts, function registration, required leaf/storage proofs and proto UDF wiring as one feature. Preserve exact `variant_get_text` semantics and never drop an unhandled filter. Use the one selected bohmian Arrow Variant family. |
| List leaf projection `bb29c006c`; Unnest element-map pushdown `c165beeb4` | **Retain.** Port list projection/requirements, lambda/accessor support and Unnest expression transformation together; current independently-readable list leaves depend on these. |
| Field-ID resolution `1eab5493e`, formatting `9c5c18bff`; scalar metadata adaptation `5f4b1713a` | **Retain semantics, adapt to new APIs.** DF56 still resolves physical scalar columns by name (`fields().find(column.name())`) in `schema_rewriter.rs`; add ID matching when both schemas carry IDs, with existing fail-closed/missing rules. Keep bare references for metadata-only scalar differences. Do not replace DF56's separate metadata-preserving literal substitution. |
| Cast target field/proto `1a0f1af0b` and cast parts of Variant feature | **Upstream equivalent; do not duplicate.** DF56 `92323f7f1` carries explicit target field and cast state through proto, including cast options. Reuse `CastExpr::target_field`, `with_new_expr_and_target_field` and native proto implementation; add only Variant-specific cast behavior still absent. |
| Lazy spill directories `ddd8602a0` | **Upstream equivalent.** DF56 `6ab30359a` creates Directories-mode working dirs lazily. Retain upstream implementation and its tests. |
| Singleton proof `8c3f18e98`, `b8ec4b1d2` | **Reconcile, not blanket cherry-pick.** DF56 `b9298572a` fixes singleton-stat uncertainty. Preserve our requirement that only sound key equalities against fixed pure expressions establish the singleton; retain any stricter missing proof after comparing that function, reuse the upstream uncertainty behavior. |
| Scalar subquery `5697cfa35`, `f059acf6c`; max_rows `75df30138` | **Carry correctness until equivalence is demonstrated.** New scalar-subquery selectivity/ordering features are not proof of our populated-subquery snapshot and multirow refusal; retain these cases and sound FULL JOIN/grouping-set/overflow bounds while adapting optimizer APIs. They are shared baseline behavior even if not the Vortex hot path. |
| Pin/manifest/lock/test-only cleanup commits (`75b11dedd`, `a4ff14550`, `fd02579cc`, `fbe115d2d`, `19796a13e`, `1396cc096`, etc.) | **Rebase-only.** Resolve once against the selected Arrow fork and retained Variant aliases. Do not replay old60.0 git pins/security lockfile snapshots or obsolete memory-test process-sampling machinery over the new upstream tree. Keep relevant regression assertions. The direct-index grouping experiment and its revert have no net feature to port. |

Source anchors: [fork UDF requirements](https://github.com/bohmian-ai/datafusion/commit/df3ed885b),
[public per-file planner](https://github.com/bohmian-ai/datafusion/commit/fc9e375f2),
[field-ID resolution](https://github.com/bohmian-ai/datafusion/commit/1eab5493e),
[DF56 cast implementation](https://github.com/apache/datafusion/blob/7e7ae72a820e2bf87da1205b96639fba334ed2f7/datafusion/physical-expr/src/expressions/cast.rs),
[DF56 UDF interface](https://github.com/apache/datafusion/blob/7e7ae72a820e2bf87da1205b96639fba334ed2f7/datafusion/expr/src/udf.rs).

The consequential API correction is **Parquet morsel planning**. DF56 moves
per-file work into `ParquetMorselizer::plan_file` and
`ParquetMorselPlanner::plan` in `datasource-parquet/src/opener/mod.rs`.
`build_projection_read_plan`, `build_pruning_predicates`,
`build_page_pruning_predicate` and `build_row_filter` remain usable internal
owners. Extract/reuse their existing logic for the public IO-free planner;
keep current `PerFileReadFallback::InvalidInputRequirements` conservative
projection/pruning behavior. This keeps Iceberg's caller-owned decoder seam
and avoids a second independent planner algorithm. Upstream's new
`leaf_resolver.rs` is an implementation building block, not permission to
drop our nested/Variant requirements.
[DF56 opener](https://github.com/apache/datafusion/blob/7e7ae72a820e2bf87da1205b96639fba334ed2f7/datafusion/datasource-parquet/src/opener/mod.rs).

Vortex0.95 `persistent/source.rs::create_file_opener` can use DF56's
`FileSource::create_morselizer` default `FileOpenerMorselizer` bridge. No
native Vortex morsel rewrite is necessary. All its direct DF packages must
resolve to the selected fork source, including the six additional packages
identified in conversion-analysis; root patches must not leave registry
copies beside git copies.

## Arrow60.2: targeted semantic/API port

Arrow60.2 is not interchangeable source with60.0 despite being the same major:
Variant builders and shredding internals changed. Start from release60.2 and
port these final invariants, not whole old files.

| Current commits | Required outcome / reconciliation |
|---|---|
| `c134488d6` | Retain unshred preallocation.60.2 `unshred_variant` still calls `VariantValueArrayBuilder::new(array.len())`; add checked capacity construction using accepted input bytes and preserve byte-shaped resource admission. |
| `0d0eb247d` | Retain exact JSON integers above i64::MAX:60.2 `variant_from_number` still falls directly from signed integer to f64. Add u64 -> exact scale-zero Decimal16 and roundtrip assertions. Its `to_json_value` already attempts i64/u64 for decimal integers; reuse that existing rendering, not the entire older JSON file. |
| `9f5d7435c`, `e0f604e20` | Retain errors rather than panics for malformed Variant rows, traversal and JSON rendering.60.2 has `try_value` and validated/unvalidated Variant APIs, but that alone does not establish the fork's complete behavior: safe cast currently catches `try_value` errors and turns them into nulls in `variant_get`. Preserve the distinction between invalid bytes and failed conversion, and port only missing fallible traversal/rendering paths. |
| `ca5feff3b` | Retain path-only validation.60.2 explicitly documents `VariantArray::try_value` as not deeply validating; use its current validated/unvalidated APIs to validate only selected path bytes and every actually decoded result, without scanning unrelated siblings. Do not mechanically recreate a separate validation flag already represented upstream. |
| `a11acb83a`, `394d4b075` | Retain top-level residual preallocation and zero-copy ownership when bytes survive shredding unchanged.60.2 still builds row by row and finishes a newly built residual. Port `StoredValue` buffer/offset/len tracking and current accepted Binary/LargeBinary/out-of-line BinaryView source cases, with ownership retained until outputs drop. |
| `d0c75b582` | Retain Binary-child builder output where Bifrost requires it and rollback to completed rows after failure.60.2 has a separate upstream failed-object rollback fix `2a22dd743` and removed `TopLevelRowSink` (`0727b45d3`). Reuse those changes; adapt our capacity/checkpoint/Binary-output additions onto current builder state, never restore obsolete sink plumbing. |
| `eb0ea0e26`, `3978b6dad` | Retain bohmian package identities consistently for variant, variant-compute and variant-json, advancing all to60.2.0 together. DataFusion, Iceberg/Parquet reexports, Vortex and Wyrd must refer to these same packages; mixing upstream and bohmian variants creates incompatible Rust types even if bytes match. |
| `864ed411f` | Retain cached Arrow-schema derivation in `ParquetMetaData` unless the exact cache/accessor is present upstream. It supports existing footer-cost behavior; an unrelated new metadata decoder is not equivalent. |
| `f349772c3`, `cc90137ca` | Retain `StreamEncoder::{try_new_with_context,finish_with_context}`, context `retained_bytes`, reusable compression scratch and exact-length output.60.2 has IpcWriteContext but lacks those fork reuse/accounting methods. Current WAL/framing ownership depends on them even in the Vortex candidate. |
| `ad9b76c5d` | Retain exact Plain byte-array/page presizing and codec-bound compression buffers. Both Parquet baseline and compiled Forge writer still need these; preserve new upstream writer fixes while applying the small capacity changes at the current owners. |

[Arrow60.2 unshred](https://github.com/apache/arrow-rs/blob/5d46410e46b2f5c09fc5dbdef856efcc28541c85/parquet-variant-compute/src/unshred_variant.rs),
[Variant getter](https://github.com/apache/arrow-rs/blob/5d46410e46b2f5c09fc5dbdef856efcc28541c85/parquet-variant-compute/src/variant_get.rs),
[builder](https://github.com/apache/arrow-rs/blob/5d46410e46b2f5c09fc5dbdef856efcc28541c85/parquet-variant-compute/src/variant_array_builder.rs),
[JSON number conversion](https://github.com/apache/arrow-rs/blob/5d46410e46b2f5c09fc5dbdef856efcc28541c85/parquet-variant-json/src/from_json.rs),
[fork residual ownership](https://github.com/bohmian-ai/arrow-rs/commit/394d4b075).

Known API correction: current shredding uses `VariantCastMode` rather than
the previous shredding-cast flag, and `StructArrayAssembler` moved into
arrow-array (`a1daa4a10`). Adapt the retained fork helpers to those owners.
Keep upstream missing-index null fix `4ea4d225e`, duplicate object-key rejection
`fedfd0dbb`, Variant storage validation `e28432bd5` and specification-version
handling; do not overwrite whole modules with60.0 versions. New public
`Sbbf::insert_hash/check_hashes/union` are available in60.2, but the designed
owned Bloom wire contract does not depend on introducing them.

## Iceberg, distributed and compaction: advance the existing owners

Keep Iceberg fork history at `e849bc4...`; its core is already on Arrow60.
The required change is a targeted graph/API forward port, **not** replaying
its long RisingWave/Wyrd history onto upstream0.11. Preserve these contracts:

| Existing commits / symbols | Why they remain and upgrade action |
|---|---|
| `bc01647` SQL sqlx0.9; `3712abb` pointer-only location read; `330fe33` idle-reused ping | Wyrd's process links one sqlx and uses pointer coordination. Keep APIs/SQL behavior; do not take upstream sqlx0.8.1. |
| `0ceeb50`, `cd3a721`, `a34f388`, `850d308`; retained metadata refs/version-intended edits | Preserve atomic table-version pointer publication, enumeration and rejection of unversioned/no-op definition changes. These are not replaceable by upstream current-schema catalog defaults. |
| `08a0970` raw table-updates action; `9a1b0ee` retained-schema scans; `486273c` retained-spec append | Preserve exact caller-selected schema/spec/update authority. Adapt integration's DF56 expr/planning calls while keeping core retained-version APIs. |
| `702b27c` `Transaction::commit_once`, bounded `expired_files_between`, exact manifest rewrite and rolling observer/cancel seams | Preserve compiled Forge/control-plane behavior, including reconciliation and output custody. No need to alter semantics or implement Vortex compaction. |
| `2c8f959` v3 row lineage; fork `snapshot.rs` assignment/inheritance; DataFile metrics | Preserve native first-row/sequence lineage, snapshot assignment and exact DataFile metadata. Add genuine Vortex format separately as already designed; a dependency upgrade is not a reason to change these contracts. |
| `ef2e1eb` external metadata loader, `b0a88c3`/`9ec4f03` `ParquetFileReadPlanner`, `087c430` learned sampling, `0b1a066` nested shredding, `2902554`/`e849bc4` selected-value sampling | Preserve caller-owned metadata/decode narrowing and layout learning. Rebuild Oracle's external per-file planner caller against the forwarded DF56 API; retain Iceberg's separate caller-owned narrowing seam. Adapt Arrow60.2 builder/type APIs in `writer/file_writer/variant_shredding.rs` and reader reconstruction; retain exact sampled-value behavior. |
| Binary/fixed timestamp/Bloom corrections (`1ccadbf`, `36e3762`, `0f47bc3`, `6b6581c`, `0991fef`), explicit snapshot expiration `97c32f6` | Keep existing behavior. No source evidence that merely choosing0.11 supplies all of these fork contracts. |

[Current Iceberg dependencies](https://github.com/bohmian-ai/iceberg-rust/blob/e849bc4fa46430e6278a4c201106cdd68dc5b244/Cargo.toml),
[minimum fork contract](https://github.com/bohmian-ai/iceberg-rust/commit/702b27c),
[retained-schema scan](https://github.com/bohmian-ai/iceberg-rust/commit/9a1b0ee),
[retained-version publication](https://github.com/bohmian-ai/iceberg-rust/commit/0ceeb50).

Advance all DataFusion declarations in that fork together: core integration,
CLI, FFI and sqllogictest currently request55. Remove/replace stale internal
DF `202c5e101...` patches in its independent workspace as well as installing
root Wyrd patches; Cargo ignores a dependency workspace's patch table when
building Wyrd, but independent fork verification must resolve the same family.
Keep all Iceberg packages on the same new immutable revision, including SQL,
DataFusion integration, memory/rest catalogs and storage packages referenced
by compaction. Preserve sqlparser's existing fork behavior when updating its
version requirement to match DF56; do not silently introduce a second parser
family or discard Wyrd-specific parser changes. No unrelated dependency
upgrades are proposed.

For **datafusion-distributed**, retain the current fork and update its
workspace `datafusion`/`datafusion-proto` declarations and standalone patch
pins to56. Its Arrow60 and object_store0.14 requirements are compatible with
the selected family. Preserve:

- `8647526` at least one task per stage and desired-task lower bound;
- `75af8e8` `aggregate_plan_metrics`, used for plan-wide accounting;
- `b5cbfe5`/`8fac2a9` explicit worker-stream release when query closes;
- `bbbd1d9` retirement of ended-task cache entries, including
  `single_write_multi_read` cleanup.

These are functional lifecycle/accounting changes, not version-bump noise.
The earlier `22a395f` Arrow60 adaptation already covers metrics byte counters,
operator statistics/complexity, sampler and grpc boundaries. Keep those
changes, adapt only actual DF56 signature differences encountered in
`ExecutionPlan`/properties/statistics/proto/task-context callers. DF56 still
exposes the legacy FileOpener bridge; it does not force a distributed protocol
or worker lifecycle rewrite. Exact remaining compile corrections are unproven
until the retained fork builds against56; source inspection does not justify
promising a manifest-only upgrade.
[Distributed current manifest](https://github.com/bohmian-ai/datafusion-distributed/blob/bbbd1d9af4633499b736a98da62868ce32bc3d16/Cargo.toml),
[worker stream lifecycle](https://github.com/bohmian-ai/datafusion-distributed/commit/b5cbfe5),
[cache retirement](https://github.com/bohmian-ai/datafusion-distributed/commit/bbbd1d9).

For **iceberg-compaction**, retain `21ceaf7...` and its caller-owned spill/temp
file factory, bounded memory, selection and commit lifecycle. Its root
manifest still requests DF55, Parquet60 and multiple exact `e849bc4...`
Iceberg packages. Advance these references together, including examples/test
workspace packages for independent resolution. The compiled core's `DataFusionExecutor`, `DataFusionTaskContext` and managed
context/processor callers must resolve the new DF56 runtime, plan and metrics
types; preserve spill lease ownership. Oracle's separate
`oracle/nested_pushdown.rs` caller owns the public per-file planner adaptation
and its projection masks, row filters and pruning metrics.
Compaction remains excluded from **experiment execution**, but cannot be
left on a second Arrow/DF graph or removed merely to make the candidate build.
[Compaction dependency graph](https://github.com/bohmian-ai/iceberg-compaction/blob/21ceaf7172d7666e30e2f8527e70f22a7aea9741/Cargo.toml).

## Implementation sequence and comparison control

This is a proposed foundation step within the complete implementation task:

1. Create the Arrow60.2-derived fork retaining the classified semantics and
   accounting APIs; then DF56-derived fork with remaining required features,
   dropping proven upstream equivalents. Bind all Variant package aliases to
   the selected Arrow source and version.
2. Advance the **existing** Iceberg/distributed/compaction forks to that exact
   graph, adapting the public per-file Parquet planner at its current owner.
   Update root declarations and source patches only after immutable derived
   revisions exist; include every direct Vortex DF/Arrow package.
3. Establish a **Parquet control on this upgraded foundation** through the
   existing Bifrost correctness/resource journeys. Preserve unchanged current
   Bifrost as the original baseline. Only then attach Vortex0.95 and the
   designed format/runtime integration to the same upgraded foundation.
4. The benchmark task compares original baseline to complete Vortex candidate.
   Because the shared stack actually changed, also run the upgraded **Parquet
   control** on the same agreed existing harness fixtures/settings. That
   separates dependency-upgrade effects from format effects. It is not a new
   standalone workload or benchmark system. If implementation ultimately keeps
   the current stack, that control is unnecessary; this recommended forward
   port requires it.

No speed claim, time estimate or arbitrary acceptance threshold follows from
source inspection. The control is required because source-level compatibility
cannot show that changing DF/Arrow leaves baseline latency or memory unchanged.

## Proof still required, with a concrete disposition

The source supports the selected manifests and identifies the consequential
patch boundaries. It cannot prove exact compilation or runtime parity. The
implementation task owns these bounded obligations before benchmarking:

- Cargo resolution must show one selected Arrow/Parquet/Variant and DF family,
  one sqlx links owner, and coherent Iceberg package revisions. A version bump
  with duplicate registry/git types is a failure, not a supported alternative.
- Retained fork regression assertions must cover required UDF leaf policy,
  list/Unnest, ID rename/missing columns, residual guarded statistics, exact
  Variant/JSON/corrupt-byte behavior and cast proto roundtrip. Verify stricter
  singleton/max_rows/subquery cases against56; carry missing semantics rather
  than accepting a weaker new default.
- Existing connected Bifrost Parquet journeys prove retained-version schema/
  spec publication, unchanged-object promotion, v3 lineage and distributed
  worker cleanup on the upgraded graph. Existing resource tests prove IPC
  context accounting and output/residual buffer ownership remain sound.
- Compile the retained compaction core against the same graph even though no
  compaction workload runs. Verify its planner/spill adapter with the focused
  owner cases already present; no new compaction feature is included.
- Revalidate Vortex APIs against **0.95.0**, including native keyed metadata,
  V1 layout interfaces, reader callback placement and fallible memory patch
  sites. Develop-only conveniences must be ported explicitly or omitted if
  not required, never assumed present in release.

A failure in these obligations should produce the smallest concrete API or
semantic correction in the named owner. If a source/API conflict makes the
forward port materially broader than this map, report the actual conflicting
contract before changing the foundation; do not silently downgrade behavior.
No such source-proven impossibility was found in this analysis. The remaining
uncertainty is implementation proof, not an unanswered maintainer version menu.

Only this document was written. No manifests, forks, code, tests, lockfiles or
other design documents were changed; no builds/tests/benchmarks were run.
