# Phase 1–2 re-audit findings validation

The independent validator inspected the `WORKING_TREE` subjects in
[subject.json](subject.json), current Wyrd/Vortex source and cumulative
`git diff HEAD`, governing structural-plan Phases 1–2, the original remediation
spec, the supplied re-audit, and all three selected discovery reports:
[bulk](task-review-bulk.md), [cache](task-review-cache.md), and
[behavior/layout](task-review-behavior.md). Wyrd CodeGraph was consulted before
source tracing; it did not surface some edition-test queries, which were read
directly. Vortex has no CodeGraph index. Production trees were read only.
No compilation, test, benchmark, runtime profile or historical TDD evidence was
established by this validation. Deferred Gates 1/2/4 are not new findings.

Authority is the current root/nested repository rules, Bifrost architecture
resource/visibility/terminal contracts, structural-plan Phases 1–2, and
`specs/phase1-2-remediation.md` items 1–14. The structural plan expressly
supersedes the older plan/revision-plan. Reported line numbers refer to this
candidate; Wyrd paths below are relative to
`crates/vala/vala-bifrost-redux/src/`, unless prefixed with `wyrd-server` or
`wyrd-spec`. Vortex paths are relative to the sibling Vortex repository.

## Retained findings

### FIND-R12-01 — CONFIRMED: INCORRECT memory ownership and preallocation

**Requirement:** original items 2/6; structural Phase 1 memory rules and Phase 2
bounded merge; Bifrost resource invariants require charges until bytes settle.

**Trigger and actual behavior:** a valid bulk batch crosses the Vortex queue,
is split into zero-copy slices, or passes through skewed variable-width merge
blocks. `bulk/writer.rs:283` drops its reservation after `write`; that call
reaches Vortex `vortex-file/src/writer.rs:709–730`, whose `push` returns on
channel enqueue, while the array can remain queued/layout-buffered.
`bulk/ipc.rs:96–100` splits charges by row count although either Arrow slice
retains the original backing buffers. Merge pending slices repeat that
mistake (`bulk/cluster_sort.rs:1266–1286`, `:1494–1503`). Transformation and
partition allocations precede sufficient reservation (`bulk/writer.rs:769–829`);
converted keys allocate outside the retained-block charge
(`bulk/cluster_sort.rs:188`, `:1568`). Block admission relies on row-average
size metadata and grows to actual decoded size only after decoding
(`:809–816`, `:1006`, `:1535–1563`). The remaining active work can exceed the
governed bound even if final `pool.reserved()` is zero.

**Smallest correction:** retain one shared charge per backing allocation
through every slice, merge pending-output alias, and actual Vortex retention
owner. Neither enqueue completion nor row fractions determine release.
New transformations, keys, concatenation and block decode must acquire a
trustworthy upper bound before allocation; reconcile downward afterwards.
Use actual block metadata/bounded production instead of average-size guesses.
Do not double-charge the full allocation per alias or retain all input charges
until whole-file sealing. These create false pressure rather than correct
ownership. Preserve lazy cursor activation and structured worker cleanup.

**Closure:** inspect charges while a tiny slice survives its siblings, while
real Vortex queued/layout-held arrays survive `write`, and while merge output
aliases survive cursor advancement. Last release returns the single charge.
Exercise concurrent overlap, skewed strings and preallocation refusal; prove
the refused allocation-producing step is not entered. Verify fitting work
remains exact and refusal/error/in-flight cancellation eventually releases all
charges. Final-zero-only tests cannot close this finding.

### FIND-R12-02 — CONFIRMED: INCORRECT cache representation and borrower lifetime

**Requirement:** original items 4/7 and structural Phase 1 Layer-1 cache,
stable identity and borrower-held reservations.

**Trigger and actual behavior:** repeated production reads of an admitted
Zstd-wrapped segment. Vortex `vortex-layout/src/segments/cache.rs:269–300`
caches raw source bytes; Wyrd `oracle/vortex_scan.rs:338–356` stores those
compressed bytes as `UnwrappedSegment`. V1 `layouts/flat/reader.rs:79` and V2
`lowering/segment_scan/execute.rs:32` unwrap after retrieval, on each execution.
`layouts/flat/mod.rs:291–294` creates an untagged output buffer, dropping the
provenance downstream dictionaries need. A cache hit therefore still pays the
forbidden hot decompression cost.

Independent validation also confirms the reported borrower seam:
`CachedSegments::get` (`oracle/vortex_scan.rs:292`) clones only `entry.value().bytes`.
`storage/file_cache.rs:494–500` keeps the reservation separately on
`ChargedEntry`; `SegmentExternalOwner` (`storage/range_cache.rs:156–176`)
holds Bytes/ByteBuffer, not that entry. An active scan's bytes can consequently
outlive its charge after LRU eviction. This is part of this existing
representation/ownership finding, not a new scope addition.

**Smallest correction:** one shared Vortex flat-segment open/decode owner must
resolve wrapper metadata and cache the post-unwrap Layer-1 representation,
with reservation and stable tenant/object/segment identity attached to its
retained lifetime. Both V1 and V2, including follower bindings, use it. The raw
source-byte cache must not guess wrapper semantics. Reserve uncompressed space
before unwrap and retain charges through borrower eviction. Preserve
old/unwrapped reads and valid uncached fallback.

**Closure:** real new-edition files through the production reader factory,
both reader versions: exact results and one unwrap per admitted segment across
repeated/concurrent reads. Hold an actual returned buffer across eviction and
observe its charge until final release. Test tenant separation and refused
admission with correct uncached results. Object-store hit counts alone do not
prove one-time unwrap.

### FIND-R12-03 — CONFIRMED: MISSING FlatDict consumption, INCORRECT preallocation

**Requirement:** original item 4; structural Phase 1 contiguous FlatDict and
reserve-before-allocation rules.

**Trigger and actual behavior:** an immutable string dictionary is decoded by
the production registry. `storage/range_cache.rs:1788–1800` decodes, builds a
FlatDict, checks/populates its cache, and ignores the admission result. The
function still returns legacy `CachedDecodedVarBinView` (`:1802–1811`), consumed
through `german_str.rs:1527`, `vector/dictionary.rs:360` and `dict_eval.rs:955`.
FlatDict allocation precedes admission (`range_cache.rs:2376–2396`), and its
key uses literal `col_id: 0`. Cache population tests can pass without serving
one lookup from it.

**Smallest correction:** the existing shared dictionary owner serves a
reservation-pinning lookup view backed by retained FlatDict for applicable
new-edition dictionaries; route byte lookup, length and predicate consumers
through it. Derive actual column/slice identity, admit offsets/payload before
construction, and keep charge through borrowing/eviction. Preserve nullable,
legacy and refused-admission fallbacks. Do not maintain the legacy cache as the
effective duplicate owner for the same new representation, or implement the
Phase 3 engine to fix this Phase 1 seam.

**Closure:** real file → production registry → actual code/length/predicate
consumer, exact values and no second construction on reuse. Include empty
strings, distinct columns/slices, refusal before construction and held-borrower
eviction. Generic LRU admission mechanics remain tested once at their owner.

### FIND-R12-04 — CONFIRMED: INCORRECT production cancellation propagation

**Requirement:** original item 5.

**Trigger and actual behavior:** a query waits behind another query building
the same cache key, then its real query token is cancelled. Production segment,
prepared-index and dictionary callers (`oracle/vortex_scan.rs:346`, `:842`;
`range_cache.rs:1799`) choose the noncancellable wrapper. It passes `None`
(`file_cache.rs:1327`) and reaches indefinite `Condvar::wait` (`:693`). Direct
cancellable-API tests do not prove these paths.

**Smallest correction:** propagate the existing attempt cancellation context
through production reader/preparation/dictionary owners. Select async
single-flight waits from async contexts and cancellation-aware synchronous
waits only where synchronous execution is appropriate. Follower cancellation
must not abort a useful leader or start uncached work on behalf of the cancelled
query. Preserve leader failure/panic wakeup and subsequent retry.

**Closure:** pause a production-bound leader, cancel a real follower and prove
it exits before the leader is released; another live follower still succeeds.
Observe eventual in-flight/charge cleanup. Cover materially different token
propagation paths without re-proving the shared wait algorithm per caller.

### FIND-R12-05 — CONFIRMED: MISSING production distributed proof; protocol decision unresolved

**Requirement:** original item 11 and structural Phase 1 warm persisted-only
discovery skip across distributed deployments.

**Trigger and actual behavior:** a warm persisted-only query with remote/TLS
Scribes and unchanged cut. `oracle/tail_discovery.rs:102–110` returns epoch 0
only when the previous fast proof already holds. Server
`wyrd-server/src/oracle/tail_discovery.rs:289–308` supports only empty roster or
local/non-TLS proof, and does not override the epoch method. The proof branch
in `oracle/mod.rs:3005–3027` cannot cover the intended deployment. Synthetic
epoch inputs test token comparisons rather than production revocation.

**Root cause:** no producer-to-Oracle coherence protocol owns the claimed
remote proof. `ScribeHotSourceRegistry::register_memtable`
(`scribe/hot_source.rs:425–442`) can create live authority before committed
cut or membership changes. `begin_publication` (`:579`) is another producer
transition; local `tail_rpc.rs:682` uses pending count/sticky state. `CutCache`
invalidates committed cuts/listener epochs; `ClusterRegistry` snapshots role
leases periodically and retains its last snapshot on refresh failure
(`cluster/mod.rs:524–546`, `:600–620`). Neither tells an Oracle immediately
that previously absent remote live data became readable.

**Correction boundary and limit:** keep existing Scribe hot-source,
discovery, membership and cut owners. A usable proof must bind tenant/table,
frozen incarnation/fence and cut; establish it from real emptiness, revoke
before a relying query can omit newly readable data, and lose trust on
continuity loss/restart. Merely adding a local counter or cut NOTIFY cannot
close this race. The supplied approved text does not choose the necessary
inter-node ordering/failure contract. A revocation-acknowledgement or emptiness
lease mechanism can add waits/delayed visibility on ingestion; per-query peer
verification preserves safety but fails the required warm skip. Those are
material boundary alternatives, not interchangeable helper choices. No new
per-query SQL, durable epoch service, or blocking ingest wait may be silently
invented under this finding. The caller must settle this boundary through the
existing design/spec process before describing this portion as implementation
ready; other retained repairs can proceed independently.

**Closure once settled:** real TLS multi-node journey establishes a proof and
demonstrates warm discovery skipping, then actual new live routes, cut advance,
membership/fence changes and continuity loss/recovery invalidate it. Race proof
use against route publication; assert exact visible rows and no stale reuse.

### FIND-R12-06 — CONFIRMED: INCORRECT logical numeric compression threshold

**Requirement:** original item 7's ≥10% logical numeric gate, separate from
the ≥20% disk-wrapper gate.

Vortex `vortex-compressor/src/compressor/cascade.rs:441–446` applies 10% only
when the winner ID ends with `.pco`; any other candidate wins for any shrink.
A supported non-Pco numeric winner shrinking 1% violates the contract.
Correct the shared acceptance owner for affected numeric candidates using real
type/scheme classification, scoped to the new-edition strategy; preserve
unrelated string and frozen-edition behavior. Assert below/at-threshold
selection and decoded values, with a real file proving production strategy
selection. A pure threshold predicate alone cannot prove the integration.

### FIND-R12-07 — CONFIRMED: MISSING prepared granule metadata

**Requirement:** original item 10; structural Phase 1 prepared indexes and
Phase 2 zone/file statistics.

Production `ensure_prepared_index` (`oracle/vortex_scan.rs:826–844`) invokes a
footer-only projection (`:1502`). It uses aggregate enumeration position for
`col_id` (`:1608`), fixes `dict_code_range: None` (`:1615`) and emits empty
`granules` (`:1618`). Persisting i128 partials in the writer cannot populate
this missing reader path. No production consumer of real prepared granules
was established; an existence lookup only suppresses reconstruction.

Reuse opened-layout/zoned-stat readers in production preparation, with
preallocation admission and cancellation, to populate actual 8,192-parent-row
granules, final partial ranges, field-ID identity, i128 sums/flags, counts and
dictionary-code bounds. Repair missing required writer metadata at its owner;
never synthesize granules from footer totals or code bounds from string min/max.
Absent old-edition metadata stays unknown/inexact and scan-correct. Phase 3
tiles and Phase 4 SQL metadata answers remain excluded.

Closure is real file → production factory/prepared-index output, compared with
source rows: multiple zones, sums beyond 64-bit, null/all-null/final partial
zones, code bounds and flags; schema reorder/project by stable field ID;
legacy absent-metadata fallback. Synthetic index construction is insufficient.

### FIND-R12-08 — CONFIRMED: DRIFT dictionary code representation

**Requirement:** structural Phase 2 sorted FastLanes-bitpacked `u32` codes.

Vortex `vortex-layout/src/layouts/dict/writer.rs:713–719` selects U8/U16 for
small admitted dictionaries and `:756–765` emits those widths. Keep `u32`
through new-edition slice remapping and the real codes child encoding, without
changing unrelated/frozen dictionary strategies. Open real small/larger
dictionary files; inspect actual codes dtype/physical encoding and decoded
values. Layout-ID presence cannot distinguish U8 from U32.

### FIND-R12-09 — CONFIRMED: INCORRECT fixture construction

**Requirement:** valid executable proof for original items 2/6/11/12 and root
test integrity rules. This is a source-proven defect, not a complaint that
deferred Gate 1 was not run.

`bulk/writer.rs:1578/:1723` calls nonexistent `DataTenantId::new_random`;
`:1586/:1731` calls nonexistent `RequestId::new` with non-UUID labels.
Owners expose `DataTenantId::new_v7` (`wyrd-spec/src/ids.rs:204`) and
`RequestId::now_v7`/valid-v7 parse (`wyrd-spec/src/request_id.rs:19`).
`oracle/tail_discovery.rs:275` calls `expect` on infallible `NodeId::new`,
`:279` requests nonexistent `ClusterCapabilities::default`, and `:284` uses
nonexistent `TenantTableBinding::from_table_ref`. The closed capabilities enum
has explicit role variants; the binding owner exposes checked facts/resolution.
Repair fixtures using those APIs; do not add aliases or weaken identity rules.
Compile the actual owning test target and execute the repaired focused tests.
Compilation errors cannot count as behavioral TDD RED.

### FIND-R12-10 — CONFIRMED, REFINED: EVIDENCE_GAP with invalid List assertion

**Requirement:** original items 1/8/9/13 and structural Phase 2 preserved-type,
custom-time and backward-read promises. This finding does not assert all
underlying production behavior is defective.

- `vortex/edition/tests.rs:707–752` covers V1/V2 projection/equality/LIKE and
  `>=`, not actual SQL ordering or SDK traversal. Add a real SDK/server
  projection/predicate/`ORDER BY` journey on the same front-coded edition,
  compared against expected values as well as reader parity.
- Exact admission now bypasses prefix probing and checks the full slice
  (`dict/writer.rs:189`, `:400–411`, `:484`), but proof omits beneficial
  unique-prefix, exact 0.65 boundary and rejected-slice fallback. Real file
  assertions must check actual admission/layout and values.
- `edition/tests.rs:422/:584` compares raw List offsets counts with parent
  row counts. N parents require N+1 offsets (Vortex List writer `:259`).
  Correct parent-boundary/terminal-offset and child-range assertions; changing
  List representation to satisfy the test is prohibited.
- `edition/tests.rs:378–390` proves layout IDs and primitive ID/URL values,
  not all preserved complex values. Assert Struct/List/Map/Variant values
  through the new-edition file seam; retain backward-read assertions at `:188`
  and existing functional Bloom evidence rather than duplicating its suite.
- Bulk layout literals at
  `wyrd-server/tests/integration/pg_bifrost_bulk_load_journeys.rs:1037/:1080/:2147`
  all set `time_column: None`. Extend its real SDK bulk journey with a custom
  time field; assert partition choice and persisted/query values honor it.
- New profile/lane/settled-frame branches lack focused assertions
  (`oracle/profile.rs:191`, `oracle/mod.rs:2384/:2426`,
  `wyrd-server/src/query/service.rs:278`). Prove disabled allocation avoidance,
  enabled terminal profile emission, true eligible/ineligible lane selection,
  and ready/pending authority behavior with exact frames/terminal results.
  A wrapper helper test disconnected from real dispatch cannot close wiring.

Use owner tests for mechanics, real-file tests for representation/value seams,
and focused SDK/server journeys for externally promised traversal. Do not
substitute disconnected synthetic metadata or a full broad suite for the
specific missing assertions.

### FIND-R12-11 — CONFIRMED: VIOLATION changed-item rustdoc

**Requirement:** original item 14 and root changed-item documentation rule.

New helpers `oracle/tail_discovery.rs:273/:283` and fallible
`vortex/edition/tests.rs:227` lack required documentation. Document their
purpose/invariants and actual errors/panics, plus items changed by remediation.
Original named omissions such as `StepTimer::record` are repaired. Limit the
documentation correction to changed items; no unrelated style rewrite.

## Coverage, conflicts and convergence

The selected specialists cover the material boundaries: bulk allocation and
worker/cleanup lifecycle; cache concurrency, representation, identity and
prepared metadata; primary layout/dispatch and remaining repository rules.
No extra vote-only reviewer is necessary. Stable finding IDs above are retained
once; related lifetime seams strengthen existing findings rather than expand
the issue count. No new validator-discovered blocking finding is retained.

Prior items 3 and 12 have source-backed closure worth carrying forward:
`MergeWorkerGuard::join_oldest`/Drop (`bulk/writer.rs:372–404`) cancel and join
siblings before return/cleanup; rollover waits for a strict key change
(`:688–750`) and the server journey asserts actual order/strict disjointness
(`pg_bifrost_bulk_load_journeys.rs:2037`). Runtime acceptance remains
unestablished. Preserve these paths while changing memory ownership rather
than restart their implementation.

The profiling wording raised by discovery does not justify a separate retained
defect here. Original item 13 explicitly authorizes disabled-profile allocation
gating, while `new_if_enabled` enables on DEBUG or an installed non-noop recorder
and Drop emits when enabled (`profile.rs:191–193`, `:286–336`). Production
recording remains enabled with its sink. Retain assertions that the optimization
preserves required enabled emission; do not add an unapproved metric-disabling
switch or broaden this remediation into a separate timer representation rewrite.

The distributed proof outcome is settled but its missing cross-node coherence
boundary is material. It must not be described as an executable token-plumbing
fix with unspecified revocation order. Report `SPEC_REVISION_REQUIRED` for that
portion until the ordering/wait/failure choice is approved; the remaining
source-validated findings remain `FIX_REQUIRED` under settled behavior.

Repeated shortcomings are incomplete owner-to-consumer closure: logical wrapper
lifetime substituted for backing allocation lifetime, cache insertion for cache
consumption, token comparison for producer invalidation, and nearby assertions
for required traversal/representation. Source supports those causes, not a claim
about an agent's intent. Most are incomplete original fixes; invalid new fixtures
are repair-induced evidence regressions, and u32 code drift was a missed original
obligation. No new product expectations are needed to retain them.

Run future functional proof through the existing Wyrd owner lanes and exact
nonempty selectors, with the repository Postgres wrapper for server journeys.
The Vortex repository leaves execution selection to the user. No benchmark or
broad gate is added by validation. Historical RED and candidate-bound execution
are unestablished; never fabricate RED history or churn correct production code
to recreate it.
