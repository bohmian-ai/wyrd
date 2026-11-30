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
| Vortex allocation/backing, selected codecs/layouts/export; existing Scribe/Oracle resources and CPU lanes | Fallible selected-path reservation and lifetime charges, bounded fanout and cancellation. An allocator callback alone cannot prevent native allocation-abort paths. |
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
addition; missing/foreign/duplicate/malformed schema/tenant/edition/layout
proof; replacement-object/target-schema cache identity and retained existence
checks. Invalid identity emits no rows and requests no payload. Test persisted
Bloom insertion/probe encoding and SQL composition at the layout owner,
including all eligible types, null/empty/duplicate inputs and malformed
coverage/policy; a matching value must never be pruned.

Exercise distinct resource failures at their owning seams: initial/growing
buffers, metadata/builders, JSON/export output, codec scratch, queued work and
cache transfer. Check typed refusal, unchanged valid state, retained backing
charges through output ownership, last-owner release, queued/running
cancellation and one-lane progress. Audit every selected reachable allocation
path and record excluded codecs; primitive buffer tests cannot prove complete
session coverage. Reuse upstream/retained fork assertions for unchanged
contracts, including planner/proto/IPC/distributed regressions, rather than
re-proving dependency guarantees in Bifrost.

**Proof tier and first failure:** tier-2 file/Oracle-source integration in
`vala-bifrost-redux`, with focused inline/layout/fork tests for independent
negative logic and accounting. The candidate's absent encoder/reader/layout
integration is the initial missing behavior; a compile-only or upstream
primitive roundtrip is insufficient. This is new integration, so do not
manufacture RED for existing upstream behavior. The Parquet control must retain
its existing connected correctness/resource proof before candidate integration.

Evidence: not executed.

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

Evidence: not executed.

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
wrong physical evidence is refused. Missing optional metrics/split offsets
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

Evidence: not executed.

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
Attach the correctness/resource and selected-path allocation evidence above;
unsupported integration remains a finding rather than a hidden fallback.
No benchmark execution belongs to TASK-001; TASK-002 owns the explicitly
requested measurement. Implementation difficulty does not authorize weakening
parity, changing the selected foundation or adding a migration. Return a
material conflict for spec revision before redesigning the approach.
