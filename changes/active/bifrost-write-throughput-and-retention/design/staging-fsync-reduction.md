# Staging fsync reduction

## Outcome

At 1 shard on one NVMe, Scribe ingest is limited by how many device cache flushes
the disk can complete, not by bandwidth. Cutting the staged namespace's flushes
leaves more of the disk's flush budget for the WAL fsync that durable ACKs wait
on. Afterwards we can say how much `otlp-logs-c64` throughput the staging
lifecycle costs, and whether that cost is worth a lifecycle revision.

## Evidence

Profiled run `20261127t233909120z` (VALID diagnostic, 249.5k rows/s, 1 shard,
KC3000 NVMe, ext4):

- The device completes about 39 flushes/s at about 10 ms each. It is 89%
  utilized at only 209 MiB/s.
- The WAL accounts for about 16 flushes/s. Staged records account for about
  24/s, which is about 60% of the total.
- `bifrost_scribe_stage_fsyncs_total` averages 9.4 per staged member.

Here is where each member's fsyncs come from. Code is in `scribe/`.

| Step | Where | fsyncs | Counted |
|---|---|---:|---|
| Each run file | `member_stager.rs` | 1 per run | no |
| Member dir after runs | `member_stager.rs` | 1 | no |
| `publish_record`: tmp, member dir, key dir (and the root on a key's first use) | `hot_stage.rs` | 3 | yes |
| `Ready → Claimed` | `claim_assembly.rs` | 2 | yes |
| `Claimed → Publishing` | `claim_publication.rs::publish` | 2 | yes |
| `Publishing → CleanupPending` | `claim_publication.rs` | 2 | yes |
| `retire_all` key dir | `hot_stage.rs` | 1 per claim | yes |

`Publishing` and `CleanupPending` already write all of a claim's members
concurrently (`move_each`).

## What can be cut without changing the lifecycle

Nothing that is worth the risk.

- **Dropping the member-dir fsync after runs** saves 1 uncounted fsync per
  member. The cost is that the record's rename could become durable before the
  run entries do. POSIX does not order these. Recovery validates a `Ready`
  record's runs and fails closed, so such a crash would refuse startup rather
  than replay the still-retained WAL. Rejected.
- **Every remaining record write** is the durable form of a state that
  `architecture/bifrost-design.md` lists in the monotonic member lifecycle
  ("Frozen members follow this monotonic lifecycle"). Removing any of them
  changes that contract.

## Lifecycle options (SPEC_REVISION_REQUIRED)

### 1. Claim straight into `Publishing`. Recommended first step.

`publication_operation_id` is derived only from the claim id. Every fact a
`Publishing` record carries is therefore known when the claim forms.
`StagingAssembler` would write `Publishing { claim_id, operation_id }` in place
of `Claimed { claim_id }`. That drops one write per member: 2 fsyncs, about 21%
of the counted staging fsyncs.

- **Crash argument.** Membership is still durable before the merge, as the
  architecture requires, because `Publishing` names the claim.
  - Recovery already resumes a `Publishing` claim under its original identity
    and reconciles its operation id against `file_list`
    (`a_claim_stranded_in_publishing_publishes_after_restart`).
  - A crash before the upload reconciles to "not committed" and republishes
    once. That is today's `Claimed` path with one extra catalog check.
- **Cost.** Recovery calls `begin_publication` for `Publishing` members
  (`staging_runtime.rs`, the restore loop). A crash between claim and upload
  would make live captures of that table refuse until the resumed publication
  settles. Today that only happens after a crash between `Publishing` and the
  commit.
- **Contract change.** `Claimed` leaves the lifecycle diagram, or becomes
  volatile only. The `transition` back-edge rules and the assembly tests that
  build `RecoveredMember::Claimed` move to `Publishing`.

### 2. A per-claim journal instead of per-member records

A claim writes one durable claim record that names its members and its state,
in one directory. The member records stay at `Ready` until retirement.

- **Savings.** About 3 fsyncs per claim replace 6 per member. That cuts the
  counted staging fsyncs by about 60%, and it is the only route to "about 2 per
  member".
- **Contract change.** This is a durable recovery-format change. Recovery has to
  join claim records to member records, and today's
  `CleanupPending`-without-runs and mixed-state recovery cases have to be
  redefined. It is too large to take before option 1 is measured.

## Expected effect

Option 1 removes about 5 of the 24 staging flushes/s, or about 13% of all device
flushes. The WAL's share of the flush budget grows by the same amount. This is
an upper bound: concurrent fsyncs already coalesce in ext4's journal, so the
real gain shows up only in a full `bench:l1:bifrost:writes` run against
`20261127t195032534z` (1 shard, live fixture).

## Decision needed

Approve option 1 as a revision to the member lifecycle in
`architecture/bifrost-design.md`, or keep the lifecycle and accept the
staging flush cost. Option 2 waits for option 1's measurement.
