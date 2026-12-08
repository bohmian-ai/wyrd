# Final Phase 1–2 remediation packet readiness

**Verdict: WITHDRAWN after maintainer rejection of the PostgreSQL-session recovery design.**
The historical review below does not approve the replacement cleanup design.
See the current [remediation packet](phase1-2-R2-complete-remediation.md) and
[cleanup amendment](../../specs/phase1-2-bulk-orphan-cleanup.md).
Blocking findings: 0. Implementation acceptance: not reviewed/passed here.

Subject: [complete remediation packet](phase1-2-R2-complete-remediation.md),
original remediation revision 2, structural Phase 1–2 requirements, and proposed
[bulk recovery amendment](../../specs/phase1-2-bulk-recovery-amendment.md)
revision 1, BR-1–BR-5. The snapshot mechanism is the maintainer-selected
contract. The new bulk recovery authority is a concrete **draft amendment**
requiring approval before implementation; readiness does not supply approval.

## Independent review and proof scope

| Reviewer | Scope and result |
|---|---|
| `snapshot_closure_validation` | Independently traced full capture/revision/fence/repinning/terminal ownership and reconciled AGY; [source report](snapshot-validation.md). |
| `phase12_coverage` | Mapped all fourteen original items, eleven retained findings and actual gate/task ownership; [coverage report](coverage-validation.md). |
| `packet_simplicity` | Fresh simplicity pass plus focused recovery delta: no material unnecessary machinery. |
| `packet_system` | Fresh deployed-system failure pass: found the missing process-crash recovery owner; focused recheck confirmed BR-1–BR-5 closes the design gap. |
| `packet_readiness` | Fresh cold implementation rehearsal and independent source validation; initial Revise on PR-R2-01, final Ready after the explicit recovery/timeout contract. |
| `final_packet_reader` | Independent agreement/task comprehension without source/author conversation; checked initial packet and recovery delta, with no remaining material ambiguity. |

Root orchestrated and authored the packet. Reviewers inspected sources and
artifacts read-only; they did not implement or run runtime checks. Wyrd and
Vortex source/build digests remained unchanged during authoring, recorded in
[subject.json](subject.json) and [document-checks.json](document-checks.json).
Changes here are documentation/contract proposals, not an immutable
implementation-acceptance audit or another failed implementation round.

## Reconciled external review

AGY's tool-free review used bounded source excerpts. Its observations were
validated against full current source before changing the final packet:

- **F1 confirmed:** TLS incorrectly bypasses the in-process local path; mixed
  rosters need per-participant identity/fence routing, including empty results.
- **F2 revised:** empty captures already retain publication revisions and skip
  retained IDs/timers. Preserve/test this path; no duplicate special case.
- **F3 revised:** retire the actual current epoch/proof/catalog flag machinery,
  not a stale historical Boolean expression. Reject the unsupported absolute
  network-RTT claim; retain the declared benchmark topology/target and existing
  distributed correctness contract.
- **F4 resolved:** source holds all shard guards through staged/revision
  selection; publication refusal is tenant/table-scoped. The global Notify
  is only a wakeup mechanism. No new notifier subsystem is justified.

The earlier Codex findings retain their IDs and material scope. The final task
specifies correction and execution proof for all of them; none is claimed
closed in implementation merely because its remediation is now specified.

## Initial finding and focused closure

**PR-R2-01 — Major, MATERIAL_DECISION_GAP: closed at proposal level.**
The first packet's S9 demanded process-crash object reclamation “under existing
orphan rules.” That was not executable: BulkIngest's uploaded-key list is
process-local, replay inspects committed lineage, and Forge's GC is explicitly
limited to Forge output identities. Snapshot absence cannot authorize deletion
against a live/paused writer that could still commit.

The selected amendment now fixes the owner and exclusion boundary:

1. BulkIngest holds operation-scoped advisory ownership on one dedicated
   tenant-constrained SQL backend before upload, across table versions for
   the same operation identity.
2. The final catalog CAS uses that **same backend**; session loss never permits
   the old attempt to commit via a replacement connection. Healthy release
   follows worker settlement and reconciliation.
3. A bounded BulkIngest recovery worker uses canonical paths, nonblocking
   operation ownership, then existing exclusive table-maintenance/reference
   protection, authoritative retained roots and exact unreferenced deletion.
4. Active/committed/uncertain references remain safe. Later scans handle late
   PUTs and uncertain deletes. PostgreSQL/storage failure delays affected
   recovery without shutting down unrelated query capabilities.
5. Sessions are bounded by existing bulk concurrency plus one active recovery
   session per process and do not occupy the shared query pool across upload.
   One `commit_timeout` bounds new connection/lock acquisition and each
   recovery candidate pass. Existing idle-read and final-commit bounds remain
   separate; no nonexistent whole-request deadline is assumed.

The scheme introduces no table, clock-expiry lease service or expanded Forge
grammar. It does introduce a typed session capability and supervised bulk
recovery duty, which the draft names explicitly in its proposed architecture
amendment. The reviewer did not grant that authority on the maintainer's behalf.

## Architecture, execution and cold rehearsal

All A–G/S1–S11 paths were covered. Reviewers verified that the selected safe
`Bytes::from_owner` → Arrow Buffer → Vortex backing chain can retain shared
allocation charges without Wyrd unsafe code. The IPC producer/consumer bounds
account for LZ4 decoded lengths and reader initialization; cache preparation
reaches actual dictionary/index/read consumers; the snapshot replacement
uses existing guarded captures and current error/degraded behavior.

The cold walk followed fixture repair, backing ownership, pre-admitted spill
decode, writer representations, prepared/cache consumers, cancellation,
local/TLS/mixed selection, physical bulk output, crash recovery and the actual
managed functional/measurement runners. The first material gap was S9. The
focused second walk through BR-1–BR-5 reached only private capability/helper
names, bounded batch sizes, transaction-helper wiring and actual test names.
No material architecture, source-visibility, deletion or proof choice remains
assigned implicitly to the implementer.

The simpler alternatives were challenged: batch wrappers do not retain buffer
charges; side-effect FlatDict population does not serve lookups; negative
proofs/leases and a new publication notifier duplicate source ownership;
request cleanup alone cannot survive crash; broad Forge/prefix-age deletion
is unsafe; exclusive table locking for the whole upload needlessly serializes
unrelated operations. None satisfies the same contract more simply than the
selected boundaries.

## Acceptance and limits

The eleven connected scenarios and mandatory phase gates cover all original
fourteen items, the eleven Codex findings, the agreed snapshot behavior and
the missing crash-recovery boundary. They retain full-SDK warm latency, fresh
100M durable load, total-storage/dead-data accounting, all-query verification,
backward/type/sort/custom-time/tenancy/memory/cancellation/recovery proof, and
the existing final whole-plan gates. Earlier static-audit execution deferral
does not defer completion evidence.

No build, test, benchmark, runtime profile, historical RED or actual leaderboard
result is established by packet authoring. Document checks pass; production
sources were not changed. Full Phase 1–2 completion still requires implementing
the approved contracts, executing the packet, resolving any actual failures,
and obtaining maintainer-initiated independent acceptance with its evidence.
