---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-comparison
spec_revision: 4
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009]
depends_on: []
---

# Implement equivalent Bifrost with Vortex

## Outcome and handoff

Produce a complete experimental persisted-file path that can be measured
against current Bifrost: native/OTLP input -> Scribe -> published hot object
-> unchanged-object Iceberg promotion -> Oracle -> existing SDK results.
Preserve the unchanged Parquet baseline (A), upgraded Parquet control (C), and
complete Vortex candidate (B) as reproducible snapshots. TASK-002 consumes
these snapshots, passing correctness/resource evidence and the existing harness
with truthful format/accounting support. This task produces no performance
conclusion or adoption recommendation.

The [approved spec](../spec.md) defines behavior. Follow the finalized
[design flow and task split](../design/notes.md#connected-implementation-flow),
[upgrade analysis](../design/dependency-upgrade-analysis.md), and
[conversion design sections 9–13](../design/conversion-analysis.md#9-concrete-file-contract).
The upgrade analysis supersedes the earlier current-stack/backport statements
in the conversion research, including its section 13 dependency row.
The [architecture authorization](../../../../architecture/bifrost-design.md#persisted-format-experiment-authorization)
is limited to this experiment; all spec exclusions remain in force.

## Inputs, existing owners and selected approach

Capture the actual starting Wyrd source/lockfile and each fork's starting SHA
before implementation; historical research SHAs are evidence, not an invented
current baseline. Work in one dedicated Wyrd worktree on `wyrd-vortex`, with
dedicated checkouts on that same new branch name in every modified fork.
Preserve original branches and Cargo caches. Git commits/pushes remain subject
to the repository's caller-authorization rule; immutable checkpoint delivery
requires actual commit identities, not names of moving branches.

First forward-port required behavior to DataFusion 56.0.0 and Arrow/Parquet
60.2.0, keeping object_store 0.14.2 and advancing the existing Iceberg,
distributed and compaction forks on the same graph. Use the immutable upstream
bases and retained/upstream-equivalent patch dispositions in the upgrade
analysis. Establish and preserve a passing Parquet control before building B
on that foundation with Vortex 0.95.0. Revalidate release APIs; the research's
later develop revision is not interchangeable with the release. Preserve
retained SQL/parser/Variant package behavior and coherent package identities.
Compile the retained compaction core and verify its affected existing adapters;
do not run a compaction workload or implement Vortex rewriting.

The existing owners below supply the inputs and consume the replacement;
paths guide discovery rather than prescribe private file structure. Bifrost
paths are relative to `crates/vala/vala-bifrost-redux/src/`.

| Existing workflow owner | Change carried forward from the design |
|---|---|
| `scribe/parquet_writer.rs`, `claim_merge.rs`, `claim_sample.rs`, `hot_stage.rs` | Replace encoding and corresponding staged cursors within the current bounded assembly/sample flow; retain claim-seeded shredding, ordering and existing learned-layout policy. |
| `scribe/persistence.rs`, `staging*.rs`, `claim_publication.rs`, `file_list_writer.rs`, `promotion.rs` | Carry native format/evidence through current fsync, hashing, multipart upload, fenced publication and recovery; do not duplicate this orchestration. |
| Existing format/footer/recipe owner and `parquet/writer_properties.rs` | Native tenant/schema/identity metadata, retained policy validation and shared resolved Bloom FPP. Arrow metadata/field IDs cannot be recovered from Vortex DType alone. |
| Vortex structural layouts, persistent opener/factory and expression converter | Owned `wyrd.variant.v1`, `wyrd.list.v1`, `wyrd.bloom.v1` layouts in `wyrd2026.11.0` with frozen `core2026.08.3`, predecode validation/original-schema seam, native extraction/filtering and streaming V1 source. Default Variant layout and unstable Bloom partials do not supply the agreed persisted behavior. |
| DataFusion `functions-variant/src/get.rs` | One shared definition of paths, required storage, stored-value proof and exact selected-value/text semantics, used by existing UDFs and Vortex. |
| Selected codecs/layouts/export; existing Scribe/Oracle resources and CPU lanes | Current Parquet memory governance (spec REQ-007 revision 5), bounded fanout and cancellation. |
| Iceberg `spec/manifest/{data_file,_serde}.rs`; `forge/scribe_promotion.rs` | Genuine Vortex format/manifest evidence, truthful metrics and absent split offsets, unchanged fast append and v3 lineage. General Iceberg byte reading is unnecessary because Oracle already owns it. |
| `oracle/exec.rs`, `nested_pushdown.rs`, existing cache/store/read sizing owners | Same validated source for staged/hot/manifest-planned files, ID-based adaptation, process-owned caches, current shared store limiter and resource admission. |
| `crates/wyrd/wyrd-testing/src/bin/capacity/query/` and existing recorder/readers | Recognize actual files, all metadata/index bytes and real residence/promotion. Preserve fixture/query/load/phase semantics and report existing measurements; no separate runner or recorder. |

Keep canonical IPC WAL and append acknowledgement intact. Replace only the
candidate's format-dependent behavior at these owners. Preserve resolved
geometry/policies where applicable; encoded size is not an Arrow-byte claim
threshold. No runtime format selector, general format framework, new public
surface, PostgreSQL migration or excluded feature belongs to this task.

## Ordered behavioral scenarios and implementation evidence

Implement the first scenario before extending the slice into the connected
journeys. Keep this list as the live evidence record: append actual assertion
locations, exact focused commands, observed RED/GREEN results and limitations
in place. New test names are implementation-owned and must be recorded before
RED; already-correct behavior needs existing proof, not manufactured failures.

### 1. Read exact and selective values from an actual Bifrost file

Maps REQ-001, REQ-003, REQ-004, REQ-005, REQ-006 and REQ-007.

**Actor and input:** the Oracle reader receives actual accepted native-event
and span Arrow batches and their retained table definitions, including learned
and residual Variant data, from existing Bifrost fixtures. On the upgraded
foundation, the integration writes a real bounded Vortex file and reopens it
through the same validation/source seam Oracle will use.

**Trigger and observation:** extract a learned key, apply predicates and read
complete Variant values. Assert exact values/types/field IDs and text against
the existing semantic helper/full-read reference. An IO observation at the
reader boundary proves an unrelated typed sibling is not requested for a
supported selective read. Full/dynamic unsupported reads remain exact.

**Cases inside this outcome:** mixed/residual/null/constant/nested/list data;
literal dotted/quoted/empty keys and existing index behavior; required
ancestor/residual/type guards; ID rename, permitted widening and nullable
addition; missing/foreign/duplicate tenant proof and retained existence
checks. Invalid tenant proof emits no rows and requests no payload. Test
persisted Bloom insertion/probe encoding and SQL composition at the layout
owner, including all eligible types and null/empty/duplicate inputs; a
matching value must never be pruned.

Exercise the existing resource refusals at their owning seams (admitted
Oracle pool, Scribe claim reservations): typed refusal as on Parquet,
unchanged valid state, queued/running cancellation and one-lane progress.
Reuse upstream/retained fork assertions for unchanged
contracts, including planner/proto/IPC/distributed regressions, rather than
re-proving dependency guarantees in Bifrost.

**Proof tier and first failure:** tier-2 file/Oracle-source integration in
`vala-bifrost-redux`, with focused inline/layout/fork tests for independent
negative logic and accounting. The candidate's absent encoder/reader/layout
integration is the initial missing behavior; a compile-only or upstream
primitive roundtrip is insufficient. This is new integration, so do not
manufacture RED for existing upstream behavior. The Parquet control must retain
its existing connected correctness/resource proof before candidate integration.

Evidence (B `f800bd481`, Vortex fork `5c66fada0`):

- File/source proof: `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/^vortex::/) | test(/^oracle::vortex/)'`
  39/39 (sealed write/reopen, tenant seal refusal, Variant extraction and
  `wyrd.variant_get` cases, Bloom insertion/probe, selective IO, compound
  Variant pruning `vortex::variant::tests::compound_variant_predicates_prune_zones_for_and_or_between_and_in`,
  manifest parity `vortex::evidence::tests::{nested_struct_and_variant_data_file_matches_parquet,variant_inside_nullable_struct_matches_parquet,utf8_exact_and_truncated_bounds_match_parquet}`
  against iceberg-rust `parquet_to_data_file_builder`). Full lib 1066/1066
  (Postgres-backed, `scripts/postgres/with-test-postgres.sh`).
- Fork (`cargo test -p vortex-array -p vortex-layout -p vortex-file -p vortex-datafusion`,
  clippy `-D warnings`): array 5471, layout 712, file 257, datafusion 1223
  pass. Fork additions over 0.95.0 (77 commits): footer/metadata cache and
  validate_file hook, FixedSizeBinary pushdown, VortexPhysicalCodec,
  bytes_scanned/pruning metrics with Parquet semantics, exact zone maps and
  file stats under nullable structs (lockstep ancestor validity), exact
  Binary/Utf8 bounds (BoundedMin/MaxV2), all-null pruning for strict
  functions, Utf8 to int/bool cast kernel matching arrow-cast.
- Resources: existing Parquet memory governance (spec REQ-007 rev 5);
  decode CPU on the spawner's lane (STATE 32); refusal/cancellation proven
  by the Scribe/Oracle journeys below.
- Limits: list/map element manifest metrics absent (maintainer decision,
  STATE 90: upstream Vortex keeps List/Map opaque in file stats);
  `array_element` not built (STATE 46), so
  `peer_network::analytical::stage_graph_executes_representative_query_styles`
  keeps its Parquet leaf assertion and fails on B.

### 2. Append, publish and recover the caller's rows

Maps REQ-002; carries the first scenario's validated file and resource owners
through the actual lifecycle.

**Actor and input:** a caller uses the existing Rust SDK and OTLP ingress
against `WyrdTestServer` with repository Postgres and fresh storage, using
native rows and spans from existing journey fixtures. Append through the real
admission/WAL path, then drive existing staging/direct-claim and publication
transitions and query through the SDK.

**Observation and cases:** exact acknowledged rows and Variant values remain
queryable through the real candidate staged and hot readers. Include ordered
multi-run merge/ties and the existing direct-publication path. Interrupt or
fail encoding/upload/publication, restart and reconcile definite/ambiguous
outcomes using existing fault seams. Verify recoverable WAL/staged custody,
original operation identity and exact rows; an active staged-reader lease
prevents premature deletion. Refusal/cancellation releases resources without
silently committing a new authority transition. Append ACK retains its existing
WAL-fsync/batch-fence meaning without an encoding/promotion/audit wait.

**Proof tier and first failure:** tier-1 SDK -> server -> SDK in existing
`wyrd-testing` Scribe/OTLP journeys; tier-2 and inline Scribe owners cover
crash positions and merge ownership that have no distinct wire result.
Existing journeys currently write/read Parquet; format/residence assertions
must expose an unconverted stage or silent Parquet fallback before declaring
the connected candidate correct. The first scenario's file fixture alone
cannot establish this lifecycle.

Evidence: `mise run test:bifrost:journey:scribe` 67/67 (+1 skipped),
`mise run test:bifrost:journey:otlp` 21/21, `mise run test:bifrost:journey:sdk`
39/39, `mise run test:bifrost:journey:server` 65/65 (Bloom layout assertions
in `verification_runtime.rs` now read sealed Vortex objects and assert a
non-zero count; they failed on B while filtering `.parquet`, fixed `f800bd481`).
Staged/hot reads, merge, recovery and ACK use the existing owners with Vortex
encoding (STATE 11, 30, 43).

### 3. Keep the same query result across real Iceberg promotion

Maps REQ-008 and the harness-support portion of REQ-009; consumes actual
published objects from the preceding journey, not separately fabricated files.

**Actor and input:** the same SDK caller queries published native rows/spans;
Forge then promotes those exact hot objects unchanged through its normal
fenced append and authority handoff. Query again through Oracle, including an
existing distributed-participant journey.

**Observation and cases:** native manifests identify Vortex and truthful
DataFile evidence; object path/digest and row identity survive promotion, and
the snapshot-backed scan actually consumes that object. Assert equal exact
rows/text before and after handoff with no loss/duplication, including retry,
ambiguous catalog completion, restart/reconciliation and the catalog-to-SQL
interval. Retained definition/spec/sort/Bloom evidence governs older files;
Bloom columns that differ from policy are refused, as on Parquet. Missing optional metrics/split offsets
remain absent, never fabricated. Existing tenant isolation holds on leader
and follower readers. No data rewrite or compaction is used to make promotion
succeed.

Extend existing capacity setup/accounting to observe this same actual format
and residence; all stored bytes include native auxiliary indexes/metadata.
Apply measurement-only changes consistently to A/C/B without changing A's
server behavior. Validate the existing recorder/readers at their owner rather
than introduce alternate timings or discard publication debt.

**Proof tier and first failure:** tier-1 SDK/Scribe/Forge/Oracle journey in
`wyrd-testing`, with owning promotion/manifest integration for evidence
refusals. The absent Vortex manifest/evidence path and existing Parquet-only
harness assumptions must be exposed before the candidate is accepted; a hot
read or renamed file extension cannot pass this proof.

Evidence: `mise run test:bifrost:journey:forge` 14/24;
`mise run test:bifrost:integration:redux` 1110/1141;
`mise run test:bifrost:journey:oracle` 64/70. Promotion of unchanged Vortex
objects passes, including
`scribe_promotion::mixed_specifications_preserve_partition_and_sort_truth`
through its promoted stage (helper converted from Parquet, `f800bd481`).
Every failure is Forge managed rewrite/compaction, which reads only Parquet
(deferred by maintainer, `design/follow-up-vortex-compaction.md`): redux 31
(managed_rewrite 13, compaction_admission 8, publication 4,
production_routes 4, orphan_cleanup 2), forge 10, oracle 5
(held_query_survives_cleanup_until_the_retention_window_passes,
canonical_signal_rows_survive_publication_recovery_and_compaction,
bloom_policy_versions_answer_exactly_through_compaction,
iceberg_filtering_mechanisms_cover_all_table_kinds,
struct_and_variant_share_physical_pushdown), plus stage_graph (scenario 1
limit). Manifests carry Vortex format, exact-only bounds, sizes and counts
per field id matching C except list/map elements; split offsets absent.
Capacity harness (`TASK-001-R1`) is format-neutral across A, C, and B:
`capacity/query/format.rs` + `mod.rs` discover both `.parquet` and `.vortex`
objects (ignoring metadata JSON and other tables); `telemetry.rs::shredded_keys`
and `ui/workload.rs::published_rows_in` inspect actual Parquet and (on B) sealed
Vortex footers and reject renamed/corrupt files; `isolated.rs::Isolated::prepare`
for `Experiment::Parquet` waits for Forge Iceberg promotion across all four L1
read tables (`traces.spans`, `logs.records`, `datasets.events_ingest`,
`datasets.events`), proves declared `DataFileFormat` + physical footers + zero
unpromoted hot disk files, and sets `wyrd.forge.enable-compaction=false` on each
table. Cross-arm portability uses six byte-identical shared files
(`format.rs`, `mod.rs`, `isolated.rs`, `telemetry.rs`, `ui/workload.rs`,
`competing.rs`) plus a minimal `arm_format.rs` adapter (Parquet-only on A/C
where `vala_bifrost_redux::vortex` and `DataFileFormat::Vortex` do not exist;
Parquet + sealed Vortex on B).
- RED on B before implementation: `mise exec -- cargo nextest run --locked -p wyrd-testing --bin capacity --no-capture -E 'test(=query::tests::parquet_bytes_count_only_the_tables_own_objects) | test(=query::telemetry::tests::shredded_keys_reads_parquet_and_rejects_corrupt_files)'` — 0/2 (`left: 4, right: 7` missing `.parquet`; `invalid magic bytes, got [80, 65, 82, 49]` rejecting Parquet in Vortex-only reader).
- GREEN on all arms (`mise run fmt`, `mise run lints`, `mise exec -- cargo nextest run --locked -p wyrd-testing --bin capacity -E 'test(/^query::/)'`): B 45/45 (`c9226cf4bcd434cb5befa3b0223fbcab155dba22`), C 44/44 (`6f65e7af5e60820b9c3234449954768b8f381d51`), A 44/44 (`563c863baa15826321af7152ce408cf450187773`).

## Verification and immutable outputs

Use focused commands for actual tests added/changed above, recorded in their
scenario before execution; do not invent test selectors here. Run the affected
owner lanes and repository checks sequentially, with repository-managed service
setup. Existing runners and final commands are listed below. Fork verification
uses each repository's own instructions and focused affected regressions;
record those commands and results with scenario 1, including actual resolved
graph evidence. No broad `gate`, optional-feature union or unrelated test repair
is prescribed by this task.

```sh
mise run test:bifrost:integration:redux
mise run test:bifrost:journey:scribe
mise run test:bifrost:journey:otlp
mise run test:bifrost:journey:forge
mise run test:bifrost:journey:oracle
mise run test:bifrost:journey:sdk
mise run check:deps
mise run check:tenant-isolation
mise run fmt
mise run lints
```

Use the existing harness owner tests when its accounting/readers change;
record the actual focused commands under scenario 3. These are capability
lanes, not a mandate to run full `verify:bifrost` again. Integrated change
review owns full shipped-language journey coverage. Run the Python/TypeScript
owner lanes earlier only if those bindings/tests are changed. No generated
contract is proposed; `mise run codegen:check` is required if implementation
actually changes a generator or its consumed projections.

The existing unit-level encoder check is a focused baseline/forward-port
regression (record a new exact selector if an in-scope rename changes it):

```sh
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=scribe::parquet_writer::tests::generation_encoding_preserves_sort_tenant_and_artifact_identity)'
```

Fork tests are selected at their owning repositories after inspecting their
instructions; record concrete existing/new selectors rather than guessing
package or test names. The root `check:deps` plus resolved Cargo graph proof
checks source coherence; neither replaces connected correctness.

Before handoff, inspect the diff and inventory every added/moved hot-path wait
against its sanctioned existing boundary; no new downstream wait is authorized.
Preserve C before format integration, then B, with exact immutable fork pins,
Wyrd SHA, lockfile and active format/edition/settings. Record A's original SHA
and any identical measurement-only patch separately. The output record must
let TASK-002 create clean measurement worktrees without consulting a moving
branch, downloading Cargo-cache edits or guessing missing configuration.
Attach the correctness/resource evidence above;
unsupported integration remains a finding rather than a hidden fallback.
No benchmark execution belongs to TASK-001; TASK-002 owns the explicitly
requested measurement. Implementation difficulty does not authorize weakening
parity, changing the selected foundation or adding a migration. Return a
material conflict for spec revision before redesigning the approach.

Evidence (checkpoints):

- **A** Wyrd `66269308abd8ec9c8e0366aec9fda08c0753ff62`, Cargo.lock sha256
  `cc502db7cd6f0feaab38cd1bc7d8de50cbcbec7be947333b58ea48635f80c091`; old pins
  DF `1a0f1af0b`, arrow `cc90137ca`, iceberg `e849bc4fa`, compaction
  `21ceaf717`, distributed `bbbd1d9af`, sqlparser `016ff514`.
- **C** Wyrd `8875e825806d44fc8907b3626cc4abb2957aaca3` (local commit on
  `wyrd-vortex`), Cargo.lock sha256
  `d096f959f2ef986fab1a7b5ec207f8f87609a72fd3b3469d2a5d17efcb38f139`. Pins
  (`git = "file:///home/thorrester/Documents/GitHub/<repo>"`, full-SHA rev):
  arrow-rs 60.2.0 `47e2d999bbdb3f675dbe3bb673a260711600d812` (17 arrow/parquet
  + 3 variant crates), datafusion 56.0.0
  `735b25be4816b2315e2b457c8408bf544c8eeb97` (35 crates), distributed
  `7f0aa22cb7904c08c263ec1e7a146f112609db73`, iceberg
  `d1293e413e659823178ed5105c5f272165a838d8`, compaction
  `1feca4f551b4c04cd4d684158873eebded9e958d`; sqlparser `016ff514`,
  object_store 0.14.2 unchanged. `cargo tree -d` shows one package per
  Arrow/Parquet/Variant/DataFusion/iceberg/sqlparser/object_store family; no
  path sources.
  - Lanes on C: `mise run fmt`, `mise run lints`, `check:deps`,
    `check:workspace-hack`, `check:tenant-isolation` pass; encoder selector
    above 1/1; `test:bifrost:integration:redux` 1096/1096;
    journeys scribe 67 (+1 skipped), otlp 21/21, forge 24/24, oracle 70/70,
    sdk 39 (47 filtered by lane).
  - Diagnosis (redux first run 1094/1096):
    `oracle::follower::tests::scribe_staged_scan_prunes_non_matching_row_groups`
    — **Symptom:** scanned row groups 0, expected 1. **Evidence/Cause**
    (read-only Codex diagnostician): DataFusion `102a16285` (#25822, in 56)
    records Bloom metrics only for evaluated groups, skipping groups
    statistics fully matched; `parquet_pruning` used `bloom_matched` as the
    scanned count. **Fix site:** `oracle/exec.rs::parquet_pruning` (shared by
    interactive scan stats, follower footers, analytical participant metrics)
    now uses `statistics_matched - bloom_pruned`.
    `oracle::codec` plan fingerprint: `ORACLE_DATAFUSION_REVISION` bound to
    `735b25be4`; peers built on the old revision are refused at preflight as
    designed.
  - Mechanical deviations: the manifest-revision test matches the
    `datafusion` git line by exact `rev` rather than the exact GitHub URL
    while pins are local `file://` revs (restore the exact URL line when
    pins are published); `SanityCheckPlan` (deprecated in DF56, planner now
    runs the final sanity check) replaced by `check_plan_tree_sanity` in
    `live.rs`/`analytical.rs` tests; `into_overall_row_selection` replaced
    inline in test-only `nested_pushdown.rs`.
- **B** Wyrd `f800bd481fb4dfb98415f8a7d8442becd4fdf08c` (local, `wyrd-vortex`;
  66 commits over C), Cargo.lock sha256
  `3ab13587230aea0addf83e23a0f5508c79fda0bf01877b44aebc852c190688d7`. Pins as C
  except vortex `5c66fada0bde5d9779fa8b954cc0ac4da4e3e7b4` (0.95.0
  `7c61ab62bd0e` + 77), iceberg `9850dfd7161fb7f654ad6ef02625142775ad5189`
  (Vortex DataFileFormat), compaction `f06b5efd0c9ba6e066eee134db5a2c1eb9b4e196`;
  `ORACLE_VORTEX_REVISION` matches. Edition `wyrd2026.11.0` over frozen
  `core2026.08.3`.
  - Checks on B: `mise run fmt`, `mise run lints`, `mise run codegen:check`,
    `mise run check:deps`, `mise run check:tenant-isolation` pass.
  - TDD: VIOLATED for early scenario 1/2 work (production conversion preceded
    tests; 13 C tests weakened then restored, STATE 39-40). Later fixes
    (STATE 69 onward) and `TASK-001-R1` were RED then GREEN.
- **Measurement-only harness patches (`TASK-001-R1`, `crates/wyrd/wyrd-testing/src/bin/capacity/query/` only; zero server, fork, or `Cargo.toml` changes):**
  - **A** branch `bifrost-vortex-arm-a` (worktree `/home/thorrester/Documents/GitHub/wyrd-worktrees/bifrost-vortex-arm-a`), commit `563c863baa15826321af7152ce408cf450187773` over `66269308abd8ec9c8e0366aec9fda08c0753ff62` (`fmt`, `lints`, `capacity` `test(/^query::/)` 44/44 PASS).
  - **C** branch `bifrost-vortex-arm-c` (worktree `/home/thorrester/Documents/GitHub/wyrd-worktrees/bifrost-vortex-arm-c`), commit `6f65e7af5e60820b9c3234449954768b8f381d51` over `8875e825806d44fc8907b3626cc4abb2957aaca3` (`fmt`, `lints`, `capacity` `test(/^query::/)` 44/44 PASS).
  - **B** branch `wyrd-vortex` (worktree `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex`), commit `c9226cf4bcd434cb5befa3b0223fbcab155dba22` over `4acb12a853d8279e37305d5121a16e5c5d8d6c02` (`fmt`, `lints`, `capacity` `test(/^query::/)` 45/45 PASS).
  - Shared files byte-identical across A/C/B: `format.rs`, `mod.rs`, `isolated.rs`, `telemetry.rs`, `ui/workload.rs`, `competing.rs`. Arm adapter `arm_format.rs` is byte-identical between A and C (Parquet-only) and adds sealed Vortex + `DataFileFormat::Vortex` support on B.
