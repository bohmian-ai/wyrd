---
id: TASK-005
kind: implementation
status: approved
spec: SPEC-bifrost-vortex-nextgen-olap
spec_revision: 4
requirements: [REQ-001, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011]
depends_on: [TASK-004]
parent_task:
remediates: []
---

# Phase 5 — Retire the old engine, qualify and preserve the experiment

This is the single implementation task/plan for phase 5. Contract:
[revision 4, approved](../spec.md). Approach:
[phase-5 design](../design/phase-5-plan-proposal.md) §§5.1–5.3.

## Entry, outcome and ownership

TASK-004 supplies accepted shared selections, exact metadata contributions and
the passing intermediate stop/go on TASK-003's fused query families. Enter after
its phase-end review/remediation is accepted. Earlier journeys already retire
each replaced responsibility; this task closes the remaining actual consumer
graph, qualifies the integrated candidate and preserves the accumulated record
for a future paper. No new algorithm or layout is introduced in closeout.

Refresh the current caller graph rather than treat historical file/LOC tables
as exhaustive. Existing Oracle planning, cache restoration, execution, follower,
codec, statistics and lifecycle owners keep their responsibilities. Reuse or
relocate correct support and behavioral coverage; removal does not justify
rewriting mature code. Preserve the active packet through normal immutable
change review. Local closeout does not authorize AWS, submission, publishing,
commit/push or automatic completion.

## Ordered journeys and live evidence

Add actual source/assertion locations, commands, RED/GREEN observations and
limitations directly under these entries. Use TASK-003's
[shared protocol](TASK-003-phase-3.md#shared-execution-protocol).

### 1. A caller retains complete query behavior after legacy retirement

REQ-001, REQ-007, REQ-008. Starting with the accepted phase-3/4 candidate and
real current/old-edition files, the tenant SDK caller executes and repeats
representative scalar, grouped, dictionary, distinct-rider and Top-K queries,
including applicable follower Partial→Final plans. Cold planning, warm cached
source rebinding, exec recognition and follower decoding/fusion all reach the
surviving owner. General joins/windows and unsupported forms remain DataFusion.
Nested/Variant, field-ID evolution and persisted-plus-live reads preserve
existing behavior; permissions/non-blocking audit and cancellation/failure
terminal/resource ownership remain intact.

Finish migration of any remaining consumers, then remove
`crates/vala/vala-bifrost-redux/src/oracle/vortex_engine/` entirely. No consumer,
codec or restored plan depends on deleted types. Old-edition readability stays
with Vortex/general DataFusion, not a legacy-engine adapter. Source inspection
and compilation prove directory/caller closure. Trace the persisted data paths
through Scribe, BulkIngest, Forge and Oracle to verify that the final candidate
uses Vortex at each owner. Resolve any remaining active Parquet path against
REQ-007 before claiming qualification. Existing real-file seams and
tier-1 SDK/Oracle local/warm/follower journeys prove behavior. Keep necessary
regression tests at the actual owner. Do not add deletion-count unit tests or
manufacture failing SQL solely to obtain RED. Record verification-only or
NOT_APPLICABLE for already-correct/static behavior; genuinely changed existing
behavior follows test-first discipline. Zero LOC is not performance proof.

**Required acceptance 5.1**

Before removal, record the exact accepted Phase 3–4 selectors to replay
as part of this journey. Include prepared scalar cold/warm rebind, remote
Oracle Partial→Final, dictionary and distinct riders, two-pass eligibility
and split-worker decline, ordered payloads, interrupted condition reuse,
mixed metadata/scan, and delete-file refusal. Reuse the accepted fixtures
and exact assertions. Assert selection of every mandatory case. Before
removal, also name the accepted owner tests and exact focused commands for
old-edition decoding, field-ID/Variant results, permission refusal, the
streaming terminal contract and generic fallback. Record the assertions
relied on for each, including the older file's expected rows, the expected
adapted field values, the denied caller's error and absence of rows, the
single terminal after a partial stream, and the general plan's exact
results. Re-execute those assertions on the pinned final Wyrd and fork
candidate and attach positive selected-case evidence inline. If an existing
test does not exercise the named boundary, pin the missing focused assertion
before removing its legacy owner. For persisted-plus-live rebinding, use
current and supported older
Vortex editions with one persisted marker each, plus one live marker under
the pinned source contract. Use marker IDs 101 and 202 for the persisted objects and 303 for the live
source. Require exactly [101, 202, 303] in ID order. Advance the live source
or cut with marker 404, repeat identical SQL, assert actual template reuse,
and require exactly [101, 202, 303, 404]. Assert
the physical sources and distinguish local, Scribe and actual remote Oracle
paths where the accepted cases require them. Use source and compile evidence
for legacy-graph closure.

### 2. A researcher can trace and reproduce retained and rejected outcomes

REQ-010. Starting from the actual evolving experiment log, official-run ledger,
compact records and Wyrd/fork/workload identities accumulated throughout all
phases, another engineer opens `research/bifrost-vortex-nextgen-olap/`, follows
the method to supported record readers, and identifies what changed, what was
held fixed, what was observed and why an optimization was kept or rejected.
Preserve the curated narrative, ledger and compact reproducibility evidence
there before normal active-packet removal, repairing links. Do not replace
failed attempts with a success-only retrospective or create a new experiment
service. Keep canonical L1 records with `benchmark-records`; identify immutable
records rather than copying them onto the code branch. Large raw captures stay
outside Git under benchmark policy; disclose missing captures and limitations.

The journey's proof is document/source/link inspection: follow at least the
record types actually used, verify identities/commands/verdicts resolve, and
check links remain valid without the active packet. Preserve lasting rationale
needed to interpret results rather than linking only to soon-deleted design
or task files. Keep existing active artifacts present for final review; their
later removal belongs to the normal completion workflow. This is static
curation, so no synthetic runtime test or fake RED is required. Record purpose,
validation, learning and any unavailable evidence in its experiment entry.

**Required acceptance 5.2**

Open the durable handoff without relying on the active packet. Resolve the
official run ledger, exact candidate/control identity, supported reader
command, and artifacts for at least one retained and one rejected or failed
experiment where such an attempt exists. Validate every required durable link
under that same constraint. Plain document and link inspection is the proof.

## Qualification and experiments

REQ-009 verification follows journey 1; these runs are verification, not extra
user scenarios. Before retirement/qualification/curation parts, update
[experiment-log.md](../experiment-log.md) with the current hypothesis or
non-measurement purpose, planned validation and candidate/control identities.
After tests, mini runs, profile diagnosis, full runs and remediation, update
actual results, failures, verdict, learning and next step; retain all attempts.
Append official full-run records to [results/ledger.jsonl](../results/ledger.jsonl).
Close the phase entry by reconciling its parts, not reconstructing their history.

Run Gate 1, Gate 2A (one file, `--debug`), Gate 2B (five files plus separate
CPU profile, `--debug`), read-only Codex diagnostician against
implementation/task/spec and profile, then Gate 3 (quiet-host `dist` 100M,
three repetitions, all43 verification, plus `32/64` phase-exit scaling check),
using TASK-003's existing-task commands and rules — with Gate 2A and Gate 2B
**always** using `--debug` (`bench:build:debug`:
`mise run benchmark:bifrost:clickbench -- --debug --files 1 --runs 3 --verify`,
`--debug --files 5 --runs 3 --verify`, and
`--debug --files 5 --runs 3 --verify --profile cpu`) to quickly surface
correctness/activation issues before building `dist` (`bench:build`) for
Gate 3. Final local closeout also owes
`mise run verify:bifrost` and complete current L1 sweeps on the final Vortex candidate:

```sh
mise run benchmark:l1:bifrost-reads -- --list-cases
mise run benchmark:l1:bifrost-writes -- --list-cases
mise run benchmark:l1:bifrost-reads
mise run benchmark:l1:bifrost-writes
```

Discover current coverage; do not substitute historical labels or favorable
subsets. Run sequentially on a quiet host via owner tasks, with the candidate,
forks and dirty patch identities recorded. Confirm actual physical format with
the existing writer/reader and published-object evidence. Show the write
sweep creates Vortex objects and the read sweep consumes persisted Vortex
objects. Record that evidence alongside each relevant case or shared fixture.
REQ-011. Before either sweep, assign the exact routine cases or shared fixtures to
the physical-format proof and identify intentionally live-only cases.
Bind the record to the exact final Wyrd/fork candidate and build. For
each applicable case or shared fixture, link its saved L1 case record to
the owning physical-format evidence. For writes, link the published
Iceberg data-file record for the case's input to the Vortex writer or
format verification evidence for that same object identity. For reads,
link the query-correlated decoder evidence to the consumed persisted
Vortex object and the case's query execution. Name the actual supported
artifact and the assertion it establishes. If the evidence cannot bind
the case to the observed storage work, leave that case's format proof
open. An extension, a
warehouse containing Vortex, or a VALID result alone cannot establish it.
Keep the evidence scoped to Bifrost publication and serving paths. The
ClickBench input and its independent reference verifier can read Parquet.
Reuse the accepted phase 3–4 work assertions in the retirement replay and
keep new query work capture off for final qualifying timings.
Keep full saved summary tables and
read through the canonical readers. Follow [benchmark policy](../../../../benchmarks/AGENTS.md):
L1 Comparison is not available because its quantitative comparison reader is
undefined. VALID is protocol/correctness evidence, not proof of speedup or
zero regression. Preserve actual observations/spread and diagnose regressions
without inventing a tolerance or comparison parser. Required language/HTTP/MCP
journey coverage comes through `verify:bifrost`; kernel variants are proved
once at their owner rather than duplicated in every SDK.

The final **fresh-load** Gate-3 record must meet all REQ-009 targets: hot sum
≤1.39 s, raw hot geomean ≤8.7 ms, metadata-inclusive storage root ≤7.0 GiB,
dead data-object bytes 0 B, fresh durable sorted load/publication ≤75 s.
Use 9950X/16 effective CPUs/32 GiB, default tuned=no and the official
100-file/99,997,497-row input; verify all43 in every repetition. Raw hot uses
the smaller successful second/third repetitions; retain both. Reused-state
queries cannot qualify new load time. Distinguish live data from total root
and applicable submission costs. A miss remains unmet acceptance.

Use the phase-3 corrected leaderboard reader for any official-score comparison;
disclose cohort/category/hardware/tuned and same-host ClickHouse baseline. If
the needed baseline is absent, label that comparison unproven. Local targets
remain raw metrics, cross-host scaling remains a projection and no local pass
establishes public #1. Exact unchanged-candidate evidence may be reused across
closeout parts; changes invalidate affected proof and qualification, not all
unrelated history by default. Do not repeat expensive runs for headings.

## Exit

The old tree/callers are gone, required query behavior and full surface checks
pass, final numeric targets and current L1 coverage are established, and the
research record survives eventual packet cleanup. Provide the immutable
candidate and inline scenario/gate evidence for the maintainer's
`$wyrd-task-review` with Codex at this plan's end. That review is separate from
the pre-Gate-3 diagnostician. Do not launch final change review/completion
automatically. Agent execution ends at local closeout; AWS E5/public ranking
proof remains manual maintainer work.

---

## Mandatory 4-Pillar Like-for-Like Mechanics Contract & Frozen Retirement Replay Manifest

Phase 5 introduces **no new algorithms or layouts**. It retires `crates/vala/vala-bifrost-redux/src/oracle/vortex_engine/`, proves that all 13 inherited Phase 1–4 execution, cache, storage, and security families survive retirement intact across all four pillars below, qualifies the final candidate, and preserves the reproducible research record.

### 0. Frozen Entry References & Comparison Discipline

1. **Pin three distinct references:**
   - **Historical execution control:** `c7c693caa2` (with recorded forks).
   - **Immediate retirement control:** accepted post-remediation Phase 4 candidate (explicitly inheriting all 5 tracks of the accepted Phase 3 execution-parity remediation and all Phase 4 invariants).
   - **Final Phase 5 candidate:** after complete deletion of `oracle/vortex_engine/`.
2. **Freeze method & replay before/after deletion:** Record corpus, schema, physical layout, selected cut, cache/warmup state, build profile/features, resolved forks/dependencies, CPU/memory limits, `tuned=no`, instrumentation status, and dirty patch identities. Execute the entire 13-family replay manifest **before** deleting `oracle/vortex_engine/` and repeat the exact same unmodified assertions **after** deletion. Any weakened, skipped, or modified assertion blocks acceptance without explicit independent review.

---

### Pillar 1: Like-for-Like Mechanics & 13-Family Frozen Retirement Replay Manifest

Every family below MUST be verified by exact test selector plus work, allocation, and concurrency evidence (work counters alone are insufficient where they cannot distinguish serial execution or redundant copying):

| Family | Surviving Wyrd Owner | Valid (Required Preservation) | Violation (Automatic Reject) |
|---|---|---|---|
| 1. Parallel execution | `MorselScheduler` + `JoinSet` (`oracle/fused/`) | Multi-morsel eligible input runs across bounded spawned CPU workers (`W >= 2`) for scan, both two-pass passes, radix merge, and large distinct-bucket dedup; `Partial` partition filters preserved. | Sequential `for file in files` loop, unspawned CPU `.buffer_unordered()`, or futures-in-flight proxy without real parallel worker overlap. |
| 2. Prepared decoding | Vortex `PreparedPrimitive<T>` & prepared dictionary tiles | Prepared tiles reach consumers with zero per-tile heap allocation and zero Arrow materialization on supported encodings; old-edition / unsupported fallback preserved via Vortex/DataFusion (no legacy adapter). | Re-materializing Arrow arrays per tile on supported encodings, reconstructing IO/context per tile, or retaining a legacy-engine fallback shim. |
| 3. Group tables / radix | `GroupKeyTable` & partitioned radix merge (`oracle/fused/`) | Compact flat key/state layout, borrowed probes, cached hashes reused on merge, bounded charged partition buffers, parallel radix merge across workers. | Boxed per-row composite `Vec`/`String` keys, re-hashing strings on merge, or serial final merge on large group tables. |
| 4. Front-light dictionaries | `oracle/fused/dictionary/front_light.rs` | Retain `(cnt, touched)` buffers across consecutive spans sharing dictionary identity; flush at dictionary boundary; clear only touched slots; cross-slice identity per spec REQ-003 (routing collisions compare the complete key image: both 128-bit fingerprint words without representative decompression for eligible dictionary strings, exact bytes for non-fingerprinted keys, NULL distinct, no cross-dictionary code identity). | Zeroing/reallocating a full dictionary-sized array on every span, resolving a routing collision by routing hash or one fingerprint word alone, or decompressing representatives during eligible probes. |
| 5. Countwalk / expressions | `oracle/fused/dictionary/countwalk.rs` | Transform and byte-length work scales with live-code domain, not selected rows; preserve weighted multiplicity, NULL/error semantics, non-injective merging, and deferred `MIN` legality (`Q27`/`Q28`). | Per-row regex/transform evaluation when code-domain applies, approximate URL parsing, or losing unmatched/escape/NULL semantics. |
| 6. Distinct + riders | `oracle/fused/distinct*.rs` | Zero rider stream on rider-free global/grouped distinct (`Q04`/`Q05`/`Q08`/`Q10`/`Q13`); compact null-only group presence; worker-local immediate rider folding on `Q09`; generation-based dict-code dedup before string copy/hash. | Scattering per-row tagged rider records across partitions, dropping null-only groups, or copying/hashing repeated dictionary codes per row. |
| 7. Two-pass Top-K | `oracle/fused/top_k.rs` | Scalar-only prepared Pass 1; exact tie/NULL/`OFFSET` proof; scalar-probe-first Pass 2; explicit profitable admission AND unprofitable/cheap-fixed-key decline (`Q14`/`Q16`/`Q40`/`Q41`). | Two full composite scans, rewriting cheap fixed-key aggregation, or breaking `OFFSET`/tie completeness. |
| 8. Unordered grouped LIMIT | `oracle/fused/` (`Q17`) | Pilot rows counted exactly once; parallel fixed-key-first (`UserID`) rejection before string lookup; complete counts for all chosen groups. | Double-counting pilot rows, unbounded serial pilot scan, or incomplete counts for emitted groups. |
| 9. Ordered Top-K | `oracle/fused/top_k_scan.rs` | Preserve wide/narrow costing (`Q23` wide late gather admitted; `Q24`–`Q26` guarded); prepared primary sort tiles; borrowed secondary-key tie checks; payload gather limited to winning locators; full tie/NULL/`OFFSET` parity. | Forcing narrow queries through slower custom gather, materializing rejected-row payloads, or assuming global sort across overlapping parts. |
| 10. Cache & metadata | `ImmutableFileCache`, `vortex/evidence.rs`, typed planner | Warm dictionary/condition reuse + forced hash-collision misses; `Unknown` stays incomplete (`part_total() == None`); delete/visibility refusal precedes reuse; exact metadata + scan fold once; global pre-substitution `AVG` proof (`Q02`/`Q03`/`Q06`/`Q29`). | Hash-only key equality, unconditional `part_total()`, fold-then-rescan, per-worker `AVG` qualification, or bypassing delete refusal via cache. |
| 11. Consumer retirement | Surviving `oracle/fused/` & Oracle owners | `oracle/vortex_engine/` completely deleted; cold planner, warm template restoration (with fresh accumulators/metrics/pool/cancel state), exec recognition, Scribe follower, persisted Oracle worker, codec, and terminal owners all hit surviving owners. | Residual references to deleted types, stale task-local state surviving warm template reuse, or hidden legacy delegation. |
| 12. Storage & maintenance | Scribe, BulkIngest, Forge, Iceberg/Vortex/Postgres | Accepted edition, sort, field-ID, exact statistics, Bloom, partition, seal, fenced atomic commit, WAL/fsync, and safe cleanup/retention policies preserved end-to-end; `0 B` dead data bytes measured safely without manual deletion or omitted metadata. | Treating `.vortex` file extension alone as format/policy proof, weakening fences/WAL for load speed, or deleting uncertain outputs to fake `0 B` dead bytes. |
| 13. Security & resources | `bifrost-design.md` authority | Two-tenant cold/warm isolation, foreign-seal refusal before decode, authentication before plan/cache/source access, cancellation during scan/merge, follower-stream drop, eviction with live borrowers, sibling-query survival. | Cross-tenant cache hit, decoding before seal proof, or leaking reservations/handles on cancel or error. |

#### Journey 5.2 — Research Custody & Reproducibility Handoff
- Every experiment verdict justifying keeping or removing an optimization in `research/bifrost-vortex-nextgen-olap/` MUST record: principal variable, falsifier, exact candidate/control/fork/build identities, workload/layout/cache state, disclosed confounds, supported reader command, and actual per-query outcomes.
- All required durable links and artifacts MUST resolve with the active packet removed; failed/rejected attempts remain preserved honestly.

---

### Pillar 2: Memory Layout & Pre-Admission Accounting

Retirement MUST NOT regress or bypass any inherited memory-layout or accounting invariant across all 13 families:
1. **Flat/compact layouts:** Zero per-row or per-group heap `Vec`/`String` bloat; chunked slab arenas with exact slab/tail/header pre-admission (`try_grow` before allocation); retained per-worker scratch and `(cnt, touched)` buffers without per-tile shrink/regrow thrash or per-span full-dictionary clearing.
2. **Unified cache accounting:** Single CLOCK budget in `ImmutableFileCache` with zero static `%` namespace walls, zero query-lifetime pinning past borrower release, retained charge on evicted entries until the last borrower drops, and cache-refusal fallback strictly within admitted query memory.
3. **Exact transfer & 0-settlement:** Exact byte-charge transfer on merge/handoff/publication; every operator, cache builder, and follower settles query reservations to `0` on completion, boundary OOM, cancellation, or error.

---

### Pillar 3: Algorithm Flow & Concurrency Design

Retirement MUST preserve the shared concurrency architecture across every surviving operator:
1. **Shared query-wide CPU worker budget:** Bounded `MorselScheduler` + `tokio::task::JoinSet` workers (`W = target_partitions.max(1).min(morsels.len())`) with zero nested `P x W` or `W x 8` thread/task explosion, zero sequential `for file in files` loops, zero unspawned CPU-bound `.buffer_unordered()`, and zero unbounded serial pilots or serial coordinator bottlenecks.
2. **Cooperative cancellation & sibling error abort:** Every CPU scan, decode, hash, build, and merge loop polls `CancellationToken` cooperatively; first sibling worker error cancels the child token immediately so peer workers terminate cleanly and settle reservations to `0`.
3. **Lock-free cache concurrency:** Single-flight dictionary/condition builds execute outside CLOCK/map locks; condition-cache partial publication remains monotonic and idempotent (`OnceLock` + `CAS` Release/Acquire).

---

### Pillar 4: Non-Cheatable Test Coverage & Qualification Honesty

**Mandatory Shared Test Harness (`crates/vala/vala-bifrost-redux/src/oracle/fused/test_support.rs`):** All Phase 5 pre-deletion and post-deletion concurrency overlap, in-flight cancellation/error, boundary-OOM, and zero-work replay proofs MUST run through the shared `#[cfg(test)]` harness:
- `ControlledObjectStore` (`with_overlap_barrier`, `with_park_gate`, `with_fail_on_read`, `with_fail_on_path`, RAII active-worker guard),
- `PeakTrackingPool` (exact peak reserved bytes + `grow_calls`/`shrink_calls` for boundary-OOM pre-admission and zero-alloc/0-settlement proofs),
- Zero-work and zero-fallback counters (`WorkDiagnosticCounts`),
- SQL-level plan-admission and bound-pushdown assertions through `ProjectionExec` and real DataFusion wrappers,
- Ordered-output parity against independent reference oracles, and
- Live OOM + live cancellation 0-settlement on every surviving operator.

Any per-file ad-hoc proxy (participation counter, pre-cancelled token, trivial fixed-byte OOM limit, or output-only SQL check) is an **automatic Codex FAIL**.

### Qualification, Regression Disclosure & Stop Condition

- **All-43 Per-Query Regression Disclosure:** Report all 43 paired per-query deltas against both `c7c693caa2` and the Phase 4 candidate alongside the binding fresh-load Gate 3 targets (`<= 1.39 s` hot sum, `<= 8.7 ms` raw hot geomean, `<= 7.0 GiB` total root, `0 B` dead data bytes, `<= 75 s` load). Global PASS cannot conceal an unexplained family regression. Debug diagnostics prove correctness/activation only and are never compared to `dist` timings.
- **32c/64g Scaling Evidence (`mise run benchmark:bifrost:clickbench:32c64g -- --runs 3 --verify`):** Record actual admitted workers, effective CPU/memory limits, per-query timings, and oversubscription observations; distinguish successful completion from demonstrated scaling.
- **L1/L2 Honesty:** Discover and run all current routine L1 cases (currently 7 reads + 12 writes in `crates/wyrd/wyrd-capacity/src/bin/capacity/cases.rs:477`) with object-correlated physical-format proof linking published Iceberg data-file records and query-correlated decoder evidence to actual Vortex objects; explicitly state **"quantitative L1 comparison unavailable"** and **"L2 `bench:l2:bifrost` performance preservation unproven"** unless explicitly run.
- **Hard Stop Condition:** *A missing inherited mechanism, an unexplained execution/performance regression, or a weakened storage/security/resource assertion prevents retirement acceptance. Return implementation defects to the owning task for remediation. Phase 5 does not authorize a new algorithm, changed threshold, weakened proof, or unsupported performance-parity claim.*

---

### Hard Verifier Exit Gate

Phase 5 (and each individual journey 5.1 and 5.2) is **NOT complete** until:
0. TASK-004's maintainer-accepted end-of-phase review/remediation, its intermediate stop/go (or a recorded maintainer decision after a miss) and Phase 1–2 prerequisite acceptance are on record, AND
1. All 13 families in the Frozen Retirement Replay Manifest pass identically **before** and **after** deleting `oracle/vortex_engine/` via `test_support.rs` (including live OOM, live cancellation 0-settlement, multi-worker overlap, zero-work counters, and persisted-plus-live `[101, 202, 303] -> [101, 202, 303, 404]` template reuse), all Gate 3 / `32c/64g` / `verify:bifrost` / L1 format proofs are recorded, and the research handoff resolves without the active packet, AND
2. A **read-only Codex (`gpt-6.1-sol` medium) verifier** audits the pre- and post-deletion replay evidence, actual diff, all-43 regression disclosure, L1 format proofs, and durable research handoff and signs off **PASS (0 P0, 0 P1)** across all 4 pillars, AND
3. The maintainer's end-of-plan `$wyrd-task-review` with Codex accepts the candidate; the verifier above never substitutes for it.

Any P0 or P1 finding blocks Phase 5 exit until remediated and re-verified to **PASS (0 P0, 0 P1)**.
