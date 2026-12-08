# Phase 1–2 R2: complete the production ownership and read paths

> Superseded draft. Use the [complete remediation packet](../phase1-2-decision-complete-remediation/phase1-2-R2-complete-remediation.md)
> and original remediation revision 2. The former open snapshot decision is
> selected and recorded there; statements below remain historical draft text.

Status: source-validated correction proposal. Ten findings have settled
correction boundaries; `FIND-R12-05` needs a source-selection contract revision settled inside
this plan before its implementation handoff. No finding is deferred or waived.

This packet defines the remaining Phase 1–2 closure work before Phase 3.
A bulk load must stay within its governed memory while Vortex retains
data; a repeated query must consume the prepared, charged representation rather
than repeat decompression or dictionary preparation. Completion means those
properties hold through the real producers and consumers, including failure
and cancellation. Adding a cache entry, token, helper, or isolated test is not
completion of the path it serves.

## Contract and subject

- Task: `phase1-2-R2-production-closure`. This is the second corrective packet,
  not a claim that two independently identified remediation rounds have run.
- Governing contract: [structural plan](../../structural-plan.md), Phases 1–2,
  and [original remediation](../../specs/phase1-2-remediation.md), items 1–14.
  Both are unversioned; their reviewed content hashes are in [verdict.md](verdict.md).
  The structural plan supersedes the older plan and revision plan.
- Prior review: [Codex re-audit](../codex-phase1-2-reaudit.md).
- Candidate: both `WORKING_TREE` repositories and exact hashes in
  [subject.json](subject.json). Read [findings-validation.md](findings-validation.md)
  for retained `FIND-R12-01` through `FIND-R12-11` and source evidence.
- Existing owners: Wyrd `bulk/`, `storage/{file_cache,range_cache}.rs`,
  `oracle/{vortex_scan,tail_discovery}.rs`, catalog cut state, Scribe hot-source
  state, and server discovery/query service; Vortex flat/dict/zoned layouts,
  segment opening, compression cascade, and writer retention.
- Preserve architecture resource/failure, tenant, field-ID, cut/fence,
  permission, terminal-stream, and durable bulk-publication contracts. Keep
  old-edition reads and Scribe streaming behavior. No new PostgreSQL table,
  migration, hot-path statement, per-query Scribe wait, independent memory
  root, query-specific branch, or public format option is authorized here.

The supplied re-audit explicitly deferred Gate 1/2/4 execution and accepted
removal of `MAX_SORT_KEYS`. This packet does not reopen that decision or treat
unrun deferred gates as a new defect. It does not establish a Phase 1–2 gate
PASS or authorize Phase 3. Existing phase acceptance measurements remain
outstanding; benchmark execution requires the maintainer's explicit request.

## Why the prior repair did not converge

The source supports incomplete fixes, rather than a general claim about agent
intent. Reservations follow batch wrappers instead of physical allocations;
cache population occurs before the representation its consumers need exists;
the new dictionary and cancellation APIs are bypassed by production consumers;
prepared metadata stops at footer totals; and an epoch wrapper repeats the
old local-only predicate. Several fixtures test a substitute for the promised
behavior, and some cannot compile.

Correct each invariant once at its existing owner and carry its output through
all active consumers. Preserve the repaired merge-worker settlement and
equal-key rollover. Do not rewrite them to generate another RED, hold all
input reservations until file seal, or introduce parallel cache/orchestration
owners. Helpers, signatures, fixture construction, and private control flow
remain implementation decisions within these boundaries.

## Execution order and correction boundaries

### 1. Restore executable fixtures before using them as proof

`FIND-R12-09` / original items 2, 3, 11, 12. Correct the bulk and tail-discovery
fixtures using existing domain constructors, capability construction, and
tenant binding APIs. `DataTenantId::new_random`, `RequestId::new`,
`ClusterCapabilities::default`, and `TenantTableBinding::from_table_ref` are
not APIs to invent for tests. An infallible constructor must not receive
`.expect()`. Keep the assertions and scenario meaning. Compilation/setup
failure is not behavioral RED.

This is a dependency for proof, not permission to implement all later work
before writing regression assertions. For behavior still missing, establish
the expected failing assertion before its production correction, one scenario
at a time. Evidence-only gaps need adequate assertions/execution, not cosmetic
production churn. Historical test-first evidence remains unestablished.

### 2. Own retained bulk allocations across the complete writer pipeline

`FIND-R12-01` / original items 2 and 6. The shared cause spans
`ReservedBatch::split_at`, Direct and merge slices, `BlockRunCursor`, transforms
and workspace, `BifrostVortexWriter::write`, and Vortex's queued/layout-held
arrays. Vortex `push` returns on enqueue, not final release.

Keep one governed charge for each physical retained allocation until its last
alias/consumer releases it. Zero-copy slicing and queue transfer must preserve
that ownership without proportionally shrinking the charge or charging the
same backing allocation again. Pending merge slices must retain the block's
charge when their cursor advances. Carry the lifetime through Vortex's actual
queue and layout retention; its estimator counter is not the Wyrd pool.

Before conformance, managed-column stamping, partitioning, key conversion,
sort/interleave/concat, merge output, and IPC block decoding allocate, acquire
a trustworthy upper bound from the same shared pool. Reconcile to actual
retained size afterwards. A row-average estimate is not a safe decoded bound
for skewed strings. Use sufficient existing metadata or bound the producer's
allocation step; decoding then growing is not admission. Account simultaneous
source, destination, key and workspace allocations across concurrent workers.
Refusal occurs before the governed allocation and follows existing capacity
and cancellation behavior. Keep lazy frontier activation and release exhausted
cursors; retaining all source batches until the file finishes is not a fix.

### 3. Complete the new-edition writer representation

`FIND-R12-06`, `FIND-R12-08` / original item 7 and structural Phase 2.
At the existing compression/dictionary writers, enforce the approved numeric
logical compression win of at least 10% for the affected numeric schemes,
not just Pco, and retain the separate pooled Zstd-3 disk-wrapper 20% gate.
Compare the sizes of the representation each gate governs; one layer's win
cannot substitute for the other's. Keep sorted dictionary codes logically
`u32` and physically FastLanes bitpacked; choosing U8/U16 for small NDV does
not satisfy the contracted representation.

Retain exact whole-slice dictionary admission at NDV/rows <= 0.65, including a
unique prefix followed by repeated values. Preserve front-code decoding in
both readers, clean rejected-slice flat fallback, uniform 65,536-parent-row
segment geometry with 8,192-row granules, and all supported types. This step
does not authorize changing `WYRD_2026_11_0` or Scribe's encoding policy.

### 4. Prepare once and make production readers consume the result

`FIND-R12-02`, `FIND-R12-03`, `FIND-R12-04`, `FIND-R12-07` /
original items 4, 5, 7, 10 and structural Phase 1.

At Vortex's shared flat-segment opening/decode owner, distinguish raw stored
bytes from post-wrapper Layer-1 bytes. Supply Wyrd's immutable cache, stable
tenant/object/segment identity and attempt context there. Both V1 and V2,
including follower-bound sources, must use it. Admit uncompressed retained
bytes before allocation, unwrap once per admitted segment, and return a view
that pins its charge and provenance through all borrowers and eviction. Merely
renaming compressed bytes `UnwrappedSegment`, or cloning an inner buffer while
dropping its charged owner, leaves the defect intact. Cache refusal preserves
correct uncached execution under existing execution memory governance.

Make the existing shared dictionary lookup expose the retained FlatDict to
actual code-to-value, length and predicate consumers. Derive the real field and
dictionary-slice identity from the opened layout; hard-coded column zero is
not identity. Reserve offsets and payload before construction. Retain the
charged owner while borrowed. Adapt consumers at their shared dictionary
boundary rather than building another per-consumer cache or replacing the
engine. Preserve nullable, empty-string, legacy and uncached paths.

Carry the real attempt cancellation context through segment, dictionary and
prepared-index admission. An async reader must await its cancellation-aware
single-flight path rather than block an executor in an uncancellable Condvar.
A cancelled follower exits while a blocked leader remains blocked; it does
not cancel that leader or another live follower, nor start uncached work.
Preserve error/panic wakeups, retry and in-flight accounting.

Build `PreparedFileIndex` from the opened file's actual zoned metadata as well
as footer statistics. Populate real parent-row granule ranges, field identity,
min/max/counts, persisted i128 sums and exact/overflow flags, and actual
dictionary code bounds. Follow field IDs across projection/reordering. If
required code-zone metadata is not written, repair its existing writer;
inventing it from string min/max or file totals is not valid. Legacy missing
metadata remains unknown/inexact and scan-correct. Production preparation
must retain and expose this index, not only suppress a later rebuild.

This delivers Phase 1–2 preparation. Phase 3 tile decoding/fused execution,
Phase 4 metadata SQL answers and new filter/condition-cache algorithms remain
outside this packet.

### 5. Use the existing authoritative source-snapshot boundary

`FIND-R12-05` / original item 11. The original universal distributed empty-proof
mechanism has no production coherence owner. The recommended in-plan revision
is [per-statement source snapshots](../../design/distributed-persisted-only-proof.md):
reuse the pinned published cut plus actual Scribe captures and publication
revision validation, with cheap direct acquisition for local sources and the
existing frozen-roster capture path for remote sources.

This mechanism revision is `SPEC_REVISION_REQUIRED` until approved. It retains
all final ClickBench and production-readiness outcomes, and must be settled
within this plan. It is not permission to leave an unfinished distributed fast
path or advance Phase 3. Do not implement empty grants, leases, asynchronous
notification-based emptiness, or another source registry as a guessed fix.

The local shortcut also needs correction: a first acknowledged small batch can
remain writable while pending count is zero and the generation registry has
never registered a frozen generation. The existing `has_no_live_data_fast`
predicate can therefore omit rows. Independent follow-up source tracing by the
cache and bulk reviewers confirmed this lifecycle path. Acquire the statement's
actual source view through the existing guarded capture/hot-source owners,
including writable, immutable and staged sources and publication revisions.
An empty result applies to that selection, not to subsequent statements.

Cache immutable preparation by exact identity; take a fresh authoritative
source selection per statement. Preserve existing cut mismatch/reselection,
visibility, tenant, capture release and deadline behavior. Optimize local
snapshot acquisition at its owner if measured overhead warrants it. Retain
remote captures where live sources are possible. A bulk snapshot, empty hot
file list, unchanged membership or persisted cut does not establish remote
emptiness. No public source mode, stale-read concession or new write barrier is
part of the recommendation.

Closure after the mechanism revision is approved includes querying the first
acknowledged below-rotation batch through a previously warmed plan, overlapping
local selection with append/publication, correct cut repinning, and real TLS
multi-node persisted-plus-live parity. Use existing owner tests and production
journeys, followed by the unchanged benchmark gates. Do not substitute synthetic
epoch tokens or broaden internal tests into a benchmark-specific shortcut.

### 6. Close the evidence gaps and document changed items

`FIND-R12-10`, `FIND-R12-11` / original items 1, 8, 9, 13, 14 and
structural Phase 2 type/custom-time preservation. Correct the List geometry
fixture: N parent rows have N+1 offsets; child element counts are not parent
row counts. Extend assertions where behavior already exists; do not alter
production values to match a broken fixture. Document all items changed by
this correction at their owners, including private/test helpers and applicable
invariants, `# Errors` and `# Panics`. The original named omissions alone are
not the complete documentation scope.

## Observable closure and implementation evidence

Each row maps existing requirements and findings to the smallest proof that
can detect the failure. New test names are deliberately not invented. Add
actual assertion locations, exact focused commands with positive test
selection, behavioral RED when applicable, GREEN results, and limitations to
these entries during implementation. Shared machinery is tested once at its
owner; consumer tests prove the different wiring boundary.

| Scenario and starting state → action → required observation | Findings / authority | Cheapest credible tier and owner |
|---|---|---|
| Retain a tiny Arrow slice after dropping its source/sibling; carry merge slices across cursor advance and real Vortex enqueue/layout buffering. Charge remains once for the retained backing allocation until final release. Exercise skewed variable-width blocks and concurrent merge workers under finite memory; refusal precedes allocation; drain/error/in-flight cancellation return reservations to zero. | 01; original 2/6 | Inline bulk owner tests plus real Wyrd→Vortex writer seam. Inspect retained peak while consumers are paused, not only final zero. |
| Write numeric values around the logical 10% boundary through real Vortex file writing; inspect the selected physical representations and read exact values. Reuse sufficient existing wrapper 20% proof; add it only if absent or affected. Write an admitted low-NDV dictionary and inspect logical U32 codes and actual FastLanes encoding. | 06/08; original 7, Phase 2 dictionary contract | Writer/compressor owner boundary tests and real-file integration. `TestSegments` alone is insufficient for write-strategy changes. |
| Read a real wrapped current-edition file twice through production V1 and V2 factories, with concurrent first readers. Values are exact and each admitted segment unwraps once. Keep a borrower across eviction: charge survives until release. Repeat with another tenant using identical labels, and with cache admission refusal. | 02; original 4/7, Phase 1 cache invariants | Inline `oracle::vortex_scan` real-file seam plus shared cache lifetime/isolation tests. |
| Read real multi-column/multi-slice string dictionaries through the shared production registry; code lookup, length and predicate results use retained FlatDict, including empty/null values. Repeat reads avoid reconstruction; refusal and eviction preserve values and accounting. | 03; original 4 | Shared dictionary-owner test plus real-file consumer seam. Cache population or existence alone cannot pass. |
| Pause a real production cache leader. Start followers through reader/dictionary/preparation context propagation; cancel one attempt while the leader stays blocked. Cancelled follower exits promptly; another follower receives the later result; terminal ownership is released. | 04; original 5 | Focused production-wiring tests for materially different propagation paths; reuse single-flight owner tests for common mechanics. |
| Open a written file with multiple granules, partial final granule, null/all-null values, dictionary codes, and exact integer partials outside 64-bit range but inside i128. Production preparation exposes correct ranges, values, flags and code bounds. Reordered/projected fields retain IDs; an old-edition file remains scan-correct with unavailable metadata. | 07; original 10, Phase 1 prepared index | Real writer→opened layout→prepared cache test beside `oracle::vortex_scan`; synthetic prepared structs cannot close it. |
| After approval of the item-11 mechanism revision, select real local sources through the guarded snapshot owner; a previously warmed query returns the first acknowledged small writable batch before rotation/publication. Exercise selection/publication races and cut repinning. Real TLS multi-node queries retain frozen captures and exact persisted-plus-live results. | 05; original 11 replacement proposed in section 5 | Existing capture-owner tests plus focused SDK/`WyrdTestCluster` journeys. The revised contract must be approved before these replace the old distributed-skip criterion. |
| Front-coded current-edition rows return exact projections, equality and LIKE matches and actual sorted `ORDER BY` output through V1/V2 and real `wyrd_client::Bifrost`→server/Postgres→client. A `>=` filter does not prove sorting. | 10; original 1 | Existing edition real-file parity test plus focused SDK/server query journey. |
| Exact slice admission accepts a unique prefix followed by duplicates when final NDV ratio qualifies, accepts exactly 0.65, rejects just above it, and reads rejected flat output exactly. Inspect the real layout, not a synthetic admission predicate. | 10; original 8 | Existing dictionary-writer owner test through real file output. |
| Compare parent-row segment boundaries across numeric/time/dictionary/Struct/List/Map outputs, respecting N+1 offsets and empty/null/variable-length children. Read complete Struct/List/Map/Variant values and verify Bloom-enabled queries preserve results; retain backward-edition reads. | 10; original 9, Phase 2 preserved types | Correct/extend edition real-file tests; decoded-value equality rather than layout IDs alone. |
| Bulk-load with an explicitly selected supported custom time column through the real SDK/server; partition/policy behavior and returned rows match that column. Retain actual file order, strict sibling disjointness including equal keys across batches, and existing pre-commit cleanup behavior. | 10; Phase 2 custom-time/sorted bulk; carried original 3/12 | Focused existing bulk server journey. Internal physical file assertions stay in its owning Rust tier. |
| With profiling disabled, no per-query profile allocation occurs; with a metrics recorder enabled, required profile emission remains. A truly eligible analytical single-batch/metadata plan avoids lane wrapping; noneligible multi-batch/pending plans retain it. Settled authority bypass preserves rows/terminal state; pending/revoked authority enforces existing checks. | 10; original 13 | Inline profile/lane/query-service tests observing actual branch behavior, plus existing query seam where required. Avoid timing thresholds or a fabricated single-batch hint. |
| Corrected regression fixtures compile and selected assertions execute; changed helpers/items carry meaningful required rustdoc. | 09/11; original 14, repository rules | Owning focused test targets; source/rustdoc inspection and required format/lint checks. |

### Runners and proof limits

Discover tasks with `mise tasks ls --hidden` before execution. Credential-free
Wyrd inline tests use `mise exec -- cargo nextest run --locked -p
vala-bifrost-redux --lib -E 'test(=<actual fully qualified test>)'`; use
`wyrd-server` and its required feature set for server-owned inline tests.
These are command forms, not runnable selectors: record each actual name
after adding it and before RED. Every named test must select and execute.

Use the existing Postgres-owning `mise run test:bifrost:integration:server`
for bulk integration, `mise run test:bifrost:journey:sdk` for SDK queries,
and `mise run test:bifrost:journey:oracle` for distributed journeys. Narrow
iteration keeps the owning lane's managed setup/migrations, package, test
binary, profile and features, adding the exact test selector; never bypass
setup with a bare PG-dependent nextest call. Real-file redux checks use the
owning focused tests or `test:bifrost:integration:redux` as appropriate.

For sibling Vortex tests, use its applicable AGENTS and discovered task/check
ownership; verification there is user-selected. When execution is requested,
scope it to the affected compressor/layout/file crates through `mise`; do not
invent a mandatory upstream workspace gate. Ensure Wyrd tests resolve the
reviewed fork content, including its existing local path patches. A git pin
alone does not identify uncommitted fork content. Record both repository
identities with execution evidence; do not commit or repin without instruction.

Run the affected Wyrd format/lint and boundary checks required by repository
policy when implementing. Generated-output checks apply only to affected
projections. Do not add full journey suites, `gate`, L1 sweeps or benchmarks
to this task merely because it touches hot paths. Keep existing phase gates
separate and report unexecuted gates honestly. Audit any added/moved wait
against the architecture; this packet authorizes no new wait category.

Whole-packet `IMPLEMENTED` remains unavailable while any finding, including
05, is open. Record completed unaffected work without claiming packet closure.
`IMPLEMENTED` evidence covers every retained finding and preserved behavior;
the maintainer then initiates independent task review. Do not launch the next
review, Phase 3, commits, pushes, or benchmarks automatically.
