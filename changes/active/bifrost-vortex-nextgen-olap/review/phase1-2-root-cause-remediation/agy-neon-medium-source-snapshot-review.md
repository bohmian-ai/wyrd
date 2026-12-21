# Antigravity Neon medium: source-snapshot proposal review

Requested reviewer: `agy --model gemini-4-neon-medium --effort medium`.
Reviewer verdict: **REVISE**; implementation readiness: **NOT READY**.

## Provenance and limits

This is the external reviewer's output, preserved below without substantive
editing. Its findings have not yet been source-validated or applied. Do not
promote its claimed source defects or absolute latency statements to approved
requirements merely because the reviewer asserted them.

Two initial headless repository-review attempts produced no review because MCP
permission was auto-denied. The successful run was explicitly tool-free and
received the complete proposal, R2 packet, structural plan, original remediation,
root rules, applicable architecture excerpts and current CodeGraph source
excerpts in its prompt. The reviewer did not independently browse the repository
or primary external sources. Missing excerpt coverage is a review limitation,
not evidence that the corresponding production implementation is wrong.

No production edits, tests, builds or benchmarks were requested or run by this
review. The four pinned proposal/contract inputs remained unchanged during the
successful run. Prompts and source excerpts remain outside this review directory.

### Input identities (SHA-256)

- `changes/active/bifrost-vortex-nextgen-olap/design/distributed-persisted-only-proof.md`: `d4dbb9a4cb5810cf0b1ffddb678a8a46d089e55498625d248dce8d8a0bd6ef2e`
- `changes/active/bifrost-vortex-nextgen-olap/review/phase1-2-root-cause-remediation/phase1-2-R2-production-closure.md`: `0033fa32cbf00f100338f296475875664fdbf7840e1e55614e54f3f756252314`
- `changes/active/bifrost-vortex-nextgen-olap/structural-plan.md`: `bf88f217f63e403f90b81dae157af18f667ffb485cb3d3b4af78c336a3ee555c`
- `changes/active/bifrost-vortex-nextgen-olap/specs/phase1-2-remediation.md`: `63e2baccc5040b82f08d653c4a1a799f8d62959650c172119461a65e66357489`

## External reviewer output

### Verdict

- **Recommendation:** **REVISE** — The core direction (replacing Item 11's universal distributed empty-proof cache with authoritative per-statement local snapshots and retained distributed frozen-roster capture) is architecturally sound and strictly simpler than a distributed lease/invalidation protocol. However, the proposal and R2 Section 5 have unresolved local-path routing, lifecycle, contract-wording, and source-evidence gaps that must be settled before spec approval.
- **Implementation-Readiness:** **NOT READY** — Blocked on (1) explicit human approval of the revised Item 11 / Structural Plan Phase 1 contract, (2) settling the TLS local-participant routing and empty-capture retention decisions below, and (3) verifying the unexcerpted `LiveCapture::take` / `hot_source` / `list_live_routes` invariants.

---

### Material Findings

#### F1. Local snapshot path is gated on `self.tls.is_none()`, disabling it on all TLS-enabled deployments
- **Location:** Proposal §"Recommended implementation proposal"; R2 §5.
- **Classification:** `design defect`
- **Requirement:** `AGENTS.md` ("Self-hosted, multi-tenant SaaS, and single-tenant enterprise cloud share one code path"); Structural Plan Phase 1 (`Q00`/`Q06 ≤ 0.6 ms` without benchmark-only behavior); `architecture/bifrost-design.md:1418` (mTLS peer auth).
- **Trigger & Consequence:** In `RegistryTailStreamDiscovery::discover` and `release`, the in-process local path runs only when `self.tls.is_none() && self.local.is_some()`. Any single-node production deployment with TLS enabled — or any multi-node TLS node querying its co-located Scribe — bypasses `list_local` and pays full loopback mTLS gRPC `list_one` + protobuf + `retain` + `release` overhead on every warm query. Optimizing only the non-TLS branch creates a silent benchmark-vs-production performance split.
- **Supplied Evidence:** `crates/wyrd/wyrd-server/src/oracle/tail_discovery.rs:357-366` and `408-417` (`if self.tls.is_none() && let Some(local) = &self.local`). `Self::list_local` itself is omitted from the excerpt.
- **Smallest Required Correction:** Specify in the proposal and R2 §5 that local in-process capture routes by **verified local participant identity and fence match** (when `self.local` is present) regardless of `self.tls`, while remote participants in the same roster continue over mTLS `list_one` concurrently.

#### F2. Empty local snapshot contract omits `publication_revision` preservation and `retain()`/`tokio::spawn` bypass
- **Location:** Proposal §"Recommended implementation proposal" ("Optimize local acquisition and the empty-result path at their current owner"); R2 §5.
- **Classification:** `decision gap`
- **Requirement:** `architecture/bifrost-design.md:1714-1722` (cut cache is untrusted; Scribe-reported `publication_revisions` validate it); Structural Plan Phase 1 (`Q00`/`Q06 ≤ 0.6 ms` warm dispatch floor).
- **Trigger & Consequence:** Two opposing failure modes are left open:
  1. **Silent data loss on stale cut:** If an "empty local snapshot" optimization short-circuits without returning `publication_revision`, a query holding a stale `cut_cache` (e.g., delayed `bifrost_cut` notification after a publication emptied Scribe memory) will pair the old cut with an empty live tail and silently drop published rows.
  2. **Warm latency regression / task churn:** Conversely, if an empty local capture still flows through `FetchLiveTailService::retain`, every warm persisted-only query generates a `Uuid::new_v4()`, inserts into `self.captures`, calls `tokio::spawn(sleep_until(deadline))`, and then aborts/removes it in `release`.
- **Supplied Evidence:** `crates/vala/vala-bifrost-redux/src/scribe/tail_rpc.rs:860-894` (`retain` spawns a Tokio timer task per retained capture); `memtable.rs:1867-1875` (`LiveCapture` carries `publication_revision: i64`); `tail_rpc.rs:804-843` (`capture` awaits `publication_settled()` when `LiveCapture::take` returns `None`). `Self::list_local` is not in the excerpt, so whether empty captures already skip `retain` is unverified here.
- **Smallest Required Correction:** Explicitly require that an empty local `LiveCapture` (`memory.is_empty() && staged.is_none()`) returns its `publication_revision` directly to `Oracle::list_live_routes` **without** retaining a capture or spawning an expiry timer, while still awaiting `publication_settled()` when a publication is unsettled and never converting capture errors into "empty".

#### F3. Contract revision omits dead `cut_cache` flag deletion and leaves remote-Scribe latency scope ambiguous
- **Location:** Proposal §"Recommended implementation proposal" & §"Decision and handoff"; R2 §5.
- **Classification:** `decision gap`
- **Requirement:** Structural Plan Phase 1 item 2 (`cut_cache` epoch-gated "no active Scribe routes" flag; `Q00`/`Q06 ≤ 0.6 ms`); Original Remediation Item 11 (`oracle/mod.rs:2992` `A || (B && A)` and "skip `discover_live_routes` safely across single-node and distributed deployments").
- **Trigger & Consequence:**
  1. Neither the proposal nor R2 §5 explicitly directs deleting the dead per-table empty-route flag beside `cut_cache` (`bifrost_catalog.rs:733`) and the `A || (B && A)` branch in `oracle/mod.rs:2992`, risking dead/misleading cache state or an implementer trying to "fix" `B`.
  2. Retaining remote frozen-roster RPCs means multi-node deployments with remote Scribes pay ≥1 network RTT on every warm persisted-only query, which **cannot** meet `Q00`/`Q06 ≤ 0.6 ms` across network hops. Claiming "All benchmark and production acceptance outcomes remain required" without explicitly scoping `≤ 0.6 ms` to single-node / local-Scribe / no-Scribe topologies hides a real scope change from Original Item 11.
- **Supplied Evidence:** Structural Plan Phase 1 item 2; Original Remediation Item 11; `tail_discovery.rs:366-388` (`join_all` RPCs to every remote Scribe). `oracle/mod.rs:2990-2994` and `bifrost_catalog.rs:733` are not in the supplied excerpts.
- **Smallest Required Correction:** Explicitly specify the exact amendments to Structural Plan Phase 1 and Original Item 11 (detailed in §"Required Contract Revisions" below): delete the `cut_cache` empty-route flag and `oracle/mod.rs:2992` branch, confirm cached `PhysicalPlanTemplate` reuse when `list_live_routes` yields an empty route set, and state that remote-Scribe topologies retain 1 RTT of discovery RPCs for read-after-write correctness.

#### F4. Concurrency, multi-shard atomicity, and `has_no_live_data_fast` lifecycle claims exceed supplied code evidence
- **Location:** Proposal §"Reference-system evidence" (MVCC/MergeTree snapshot analogy) & §"Existing owners and newly established defect"; R2 §5.
- **Classification:** `evidence gap`
- **Requirement:** `architecture/bifrost-design.md:1479-1481` (source selection validated before execution; no duplicate or omitted rows across publication overlap); R2 §5 correctness claim.
- **Trigger & Consequence:**
  1. **Snapshot analogy overreaches:** Unlike single-node MVCC or MergeTree active-part pointers, Wyrd's statement view composes an Oracle `cut_cache` entry, *N* shard `writable`/`immutable` RwLocks, `hot_sources` staged leases/revisions, and *M* remote Scribes via optimistic cut-revision validation + repinning + `publication_settled()` waits. If `LiveCapture::take` does not hold all shard read guards across `capture_staged` (or detect mid-capture transitions), concurrent append/freeze/stage across shards could still race.
  2. **Global vs. per-table wait:** `tail_rpc.rs:807` calls `registry.publication_settled()` with **no tenant or table parameter**. If `LiveCapture::take` returns `None` on an unrelated table's unsettled publication, a stall in Tenant A could block Tenant B's warm queries on the same Scribe.
  3. **Alleged `has_no_live_data_fast` bug:** The supplied code strongly corroborates the structural defect (`tail_rpc.rs:682-695` checks only `shards.pending_count() == 0 && hot.is_empty_fast()`, ignoring `writable` buckets; `memtable.rs:346-376` writes to `self.writable` without touching `hot_sources`, and checking two separate atomics has an inherent TOCTOU window). However, the full lifecycle (`pending_count` decrement vs. freeze registration) and the production caller of `has_no_live_data_fast` are cited from prior reviewers, not present in the excerpts.
- **Supplied Evidence / Limitation:** `memtable.rs` excerpt truncates at line 1878 (before `LiveCapture::take`'s body); `tail_rpc.rs:804-843`; `hot_source.rs`, `shards.pending_count()`, `Oracle::list_live_routes` body, and `tail_discovery.rs:294` are absent.
- **Smallest Required Correction:** Before approving R2 §5 for implementation, inspect and record in the design packet: (a) `LiveCapture::take`'s exact lock/staging ordering across shards, (b) whether `LiveCapture::take` returns `None` strictly per-table or Scribe-wide on unsettled publication, and (c) `Oracle::list_live_routes`'s exact cut-mismatch repinning loop and retry bound.

---

### Direct Assessment of Review Questions

1. **Soundness, minimality, and leader derivation:**
   - **Sound & minimal:** Yes. Deleting a broken negative-cache shortcut (`has_no_live_data_fast` + `cut_cache` empty flag) and reusing `LiveCapture::take` + `list_live_routes` is the smallest sound design at existing owners. It avoids an unproved distributed invalidation/lease protocol.
   - **Leader derivation:** Honestly mixed. Single-node columnar engines and local ClickHouse `MergeTree` justify per-statement local authoritative snapshots instead of caching a negative boolean, because both are single-node. `SharedMergeTree` only avoids remote RPCs by accepting asynchronous remote metadata visibility, which Wyrd's `bifrost-design.md:1334-1335` forbids. Leaders justify *rejecting* a free distributed empty-proof, not claiming remote discovery becomes free.
2. **Persisted + writable/immutable/staged correctness:**
   - Preserved **provided** (a) `has_no_live_data_fast` is removed so writable rows are always seen under `read_guards`, (b) empty local captures still return `publication_revision` to `list_live_routes` for cut validation/repinning, (c) `LiveCapture::take` holds a consistent selection boundary across shards and `capture_staged` (unverified due to excerpt truncation — see F4), and (d) `list_local` enforces participant identity/fence validation so restarted Scribes still trigger `StaleIdentity` refreeze.
3. **`Q00`/`Q06 ≤ 0.6 ms` full-SDK & production guarantees:**
   - **Plausible (requires measurement) on single-node / ClickBench:** In-process `LiveCapture::take` (a few uncontended `RwLock::read`s + registry lookup) with zero capture retention on empty results and `PhysicalPlanTemplate` reuse is plausibly well under `0.6 ms` full-SDK, with zero benchmark-specific branches.
   - **Structural blockers:** (a) `tail_discovery.rs:357` (`self.tls.is_none()`) forces loopback gRPC on TLS single-node; (b) `tail_rpc.rs:860-894` (`retain` + `tokio::spawn`) would add avoidable allocation/scheduler overhead if invoked for empty captures; (c) remote Scribes in multi-node deployments retain 1 RTT of gRPC discovery, which is a structural floor above `0.6 ms` across network hops.
   - **Guarantees:** Production correctness guarantees (`bifrost-design.md`) are **strengthened** (fixing the first-append omission bug and avoiding stale distributed negative caches). Only Original Item 11's distributed RPC-skipping *optimization* is intentionally dropped.

---

### Required Contract Revisions (Question 4)

- **Structural Plan (Phase 1, item 2, bullet 2 & Hard Gate):**
  - *Replace:* "Track an epoch-gated 'no active Scribe routes' flag beside `cut_cache` (`bifrost_catalog.rs:733`) so persisted-only tables skip `discover_live_routes` (`oracle/mod.rs:2990-2994`) on warm queries."
  - *With:* Remove the cached per-table empty-route flag from `cut_cache` and `oracle/mod.rs`; acquire a fresh authoritative per-statement source snapshot at existing Scribe/discovery owners (empty-roster zero-work path when no Scribes exist, in-process guarded snapshot with `publication_revision` and no timer retention when empty for local Scribe participants regardless of TLS mode, and retained frozen-roster RPC capture for remote Scribes). Clarify that the Phase 1 `Q00`/`Q06 ≤ 0.6 ms` gate applies to the single-node benchmark topology (not multi-node remote-Scribe fanout).
- **Original Remediation (Item 11):**
  - *Replace:* "Implement an epoch-valid distributed persisted-only proof (invalidated on Scribe route publication/cut advance) so warm persisted-only queries actually skip `discover_live_routes` safely across single-node and distributed deployments."
  - *With:* Delete `oracle/mod.rs:2992`'s dead `A || (B && A)` / cached persisted-only flag and retire `has_no_live_data_fast`; acquire authoritative per-statement local snapshots through `LiveCapture::take` (preserving `publication_revision` and skipping `retain`/`release` when empty) for local participants regardless of TLS, and preserve frozen-roster RPC capture for remote participants.
- **Reuse unchanged:** `LiveCapture::take`, `Memtable::read_guards`/`select_sources`, `hot_sources.capture_staged`/`publication_settled`, `Oracle::list_live_routes` cut-revision validation and repinning, `scribes.is_empty()` fast path, `PhysicalPlanTemplate` caching and in-memory `VortexSource` rebinding, and TLS multi-node capture/release/fence protocols.
- **Must stay unchanged:** `architecture/bifrost-design.md` read-after-write visibility, no caller-selected source mode/freshness policy, tenant/field-ID isolation, no new Postgres table/hot-path SQL, terminal-safe error/degradation semantics, and all ClickBench 100M / L1 acceptance targets.

---

### Distinct Passes

#### Simplicity Pass
- **Net simplification:** Strong positive *if* the proposal explicitly deletes `has_no_live_data_fast`, the `cut_cache` empty-route flag, and `oracle/mod.rs:2992`'s dead boolean expression, rather than layering new guards beside them.
- **Remaining avoidable complexity:**
  - Gating local capture on `self.tls.is_none()` maintains two code paths for the same local Scribe. Routing by verified local participant identity/fence unifies single-node non-TLS, single-node TLS, and co-located Scribes in multi-node clusters.
  - Calling `retain()` + `tokio::spawn` + `release()` for an empty capture does unnecessary async lifecycle work for zero held resources.
  - `FetchLiveTailService::capture` (`tail_rpc.rs:808-821`) allocates a `Vec<&Memtable>` on every call; if profiles show this matters, passing a slice/iterator at the existing owner avoids per-statement heap allocation without adding any new abstraction.

#### System-Failure Pass
- **Stale cut + emptied Scribe:** An empty local snapshot that drops `publication_revision` turns a delayed `bifrost_cut` notification into silent data loss. Revision validation is non-negotiable even on empty snapshots.
- **Error masking:** `TailReadError::State` (poisoned shard lock), `DeadlineElapsed` (stalled publication), `StaleIdentity` (restarted/refenced Scribe), or `Unavailable` must propagate through `admit()` to the existing retry/degraded/terminal failure contract — never degrade to "empty live tail".
- **Local blast radius:** Removing `has_no_live_data_fast` means persisted-only tables now traverse shard `RwLock::read`s on every query. A poisoned shard lock (`memtable.rs:996`) will fail all tables on that Scribe node (existing shared-shard ownership), and if `LiveCapture::take` / `publication_settled()` is Scribe-global rather than table-scoped (F4), one stalled publication could stall unrelated tenants' warm queries on the same node. Verify table-scoped isolation in `LiveCapture::take` before implementation.
- **Unfenced local bypass:** Decoupling local capture from `self.tls.is_none()` must preserve local participant node-ID, fence, tenant-binding, and deadline checks so a restarted/stale local Scribe still surfaces `StaleIdentity` rather than reading from an unfenced handle.

---

### Focused Falsifiable Proof (Required After Revision Approval)

1. **First-append visibility (functional):** Warm an immutable plan/template on a persisted-only table, acknowledge one small streaming batch (below rotation/freeze threshold), and immediately query through the real SDK/server. **Falsifier:** query omits the newly appended rows (proving `has_no_live_data_fast` or stale plan/empty-cache bypass is still active).
2. **Stale cut + empty Scribe repinning (functional):** Advance a Scribe publication so memory/staged sources are empty with `publication_revision = R+1` while Oracle holds a cached cut at `R`; issue a local query. **Falsifier:** Oracle returns rows from cut `R` without repinning to `R+1`.
3. **Concurrent append / freeze / publish race + tenant isolation (functional):** Overlap local captures with concurrent appends and publication transitions across shards, and stall one table's publication while querying an unrelated tenant's persisted-only table on the same Scribe. **Falsifier:** duplicate rows, omitted rows, or unrelated-tenant query blocking until deadline.
4. **TLS single-node local path & multi-node parity (functional):** Run local-Scribe queries with TLS enabled (asserting in-process capture is taken without loopback RPC and without spawning empty-capture expiry timers, while stale local fence still returns `StaleIdentity`), plus real TLS multi-node persisted+live journeys covering Scribe restart and outage.
5. **Warm latency & profile proof (measurement):** On the declared ClickBench workflow through the full SDK (both non-TLS and TLS single-node if applicable), measure `Q00`/`Q06` (`≤ 0.6 ms`) and inspect `Oracle.scribe_listing` / CPU profile to verify local snapshot acquisition is not a bottleneck and `PhysicalPlanTemplate` cache hits occur when live routes are empty.

---

### Evidence Limits

This is an evidence-bounded review of the supplied proposal, R2 context, structural/remediation specs, architecture excerpts, and truncated CodeGraph source excerpts. No tools, repository searches, builds, tests, or benchmarks were run. Essential source code **not** present in the supplied excerpts that must be inspected before implementation handoff:
- `LiveCapture::take` body (`crates/vala/vala-bifrost-redux/src/scribe/memtable.rs:1878+`)
- `hot_source.rs` (`capture_staged`, `is_empty_fast`, `publication_settled`)
- `shards.pending_count()` and the full append-to-freeze lifecycle (`insert_committed_slice`, `complete_fenced_group`, `acknowledge_visible`, `finish_stage`)
- `RegistryTailStreamDiscovery::list_local`, `admit`, and the caller of `has_no_live_data_fast` (`tail_discovery.rs:294`)
- `Oracle::list_live_routes` body and `oracle/mod.rs:2990-2994`
- `cut_cache` empty-route flag at `bifrost_catalog.rs:733`
- ClickBench and L1 harness deployment topology (whether TLS and/or Scribe are enabled during timed runs)
