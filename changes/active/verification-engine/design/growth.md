# Storage growth and retirement

Both workflows must pass these checks in normal verification and Bifrost
test lanes. These are acceptance criteria. They do not describe
measured production behavior.

## What one execution costs

Use [the two core tables](notes.md#2-physical-layout). Keep approvals
and deferred evidence independent. Count their bodies once at publication,
then count only references per consumer. Do not allocate a table, partition,
manifest, WAL segment or Iceberg snapshot per execution. Batch across
executions within the existing tenant and table boundaries where possible.
A forced durability boundary can still flush a singleton.

| Resource | Direct, any graph depth | Queued, including recovery |
|---|---|---|
| Private history | One logical input and final outcome, framed as needed | One input and selected batches of new facts. No repeated snapshots |
| Discovery | One completed fact on success | One narrow fact per published lifecycle change. No progress copies |
| Live PostgreSQL coordination | Zero queue rows | One existing queue row with fixed-size progress, routing and publication fields |
| Recording memory | Bounded outbox reservations, independent of step count | Bound pending bytes and in-flight batches. Release acknowledged buffers and superseded live values |

Count N distinct required facts, B bytes of new values and variable-length
identities including references, R accepted revisions after admission including the terminal decision,
and L distinct lifecycle publications. For a fixed schema and framing,
canonical logical bytes are O(1 + B + N + R + L). Count every fanout member,
retry decision and turn that changes recovery. A graph node count alone
cannot bound them. Direct recording scales with actual input and final
detail. A larger required result still costs more. For 1,000 equal-sized
new facts, flushing after every fact must encode 1,000 fact bodies across
accepted revisions, never 500,500. Count revision headers separately.

O(1) pointer space per execution does **not** mean O(1) transaction log traffic.
Charge Scribe WAL for all submitted frames including rejected candidates
that reached WAL. Charge PostgreSQL for batch fences, pointer advances, queue
transitions, lease renewals and cleanup. Use fixed-width coordination fields
and stable references. Never rewrite a growing list in a queue row.
A parked execution can accumulate coordination work over time. Track repeated
attempt bytes separately from accepted bytes. A lost reply must add zero
logical facts even when retrying costs another write. Track shared batch
and file overhead once per batch or file. Distinguish cumulative writes
from retained bytes, including abandoned writes and duplicate copies.

## Preventing recovery from getting stuck

Use the [queued recovery limits](../spec.md#resource-and-installation-proof).
Count at most 32 MiB and 50,000 logical events including input and terminal
decision. Keep 64 KiB and a terminal event available inside those ceilings.
Count headers and framing in bytes. Use existing immutable File references
for large values. Charge physical buffers, decoded values and the digest
directory to the existing shared memory governor. No extra configuration.
For encoded bytes and logical events enforce

```text
selected + frozen + pending + next worst-case addition + terminal reserve <= limit
```

Charge each value once as it moves between live buffers. Restored counters
come from the validated selected chain. Include the input. Preflight the
maximum supported result of an operation before authorizing its effects.
Charge final-only success data incrementally or reserve its declared bound.
If the minimum cannot fit, refuse before activation. If a running execution
would cross a limit, stop new effects and select the bounded error outcome
from reserved capacity. Distinguish temporary pressure from a permanent
plan limit. Do not treat a truncated query as an oversized logical history.
Check exact fit, one byte over and one event over in ordinary tests.

**Physical input and retained history have different costs.** Use the
[ordered reader](notes.md#7-reconstruction). Keep charged selected bytes
and validation state, plus the current bounded input buffers. Compare
duplicates as they arrive. Release skipped bytes with their input batch.
Do not pin a large Arrow batch through a small retained slice. Charge all
live allocations across the group, including any overlapping buffers
during the forward fold. Release encoded frames as they are consumed.

The logical cap applies to one selected execution. It does not cap Oracle
scan bytes or provide a separate memory allowance per claim. Use existing
query limits. If Oracle cannot complete, discard partial output, report
the reason privately and defer with the original pointer and deadline.
A failed read cannot prove corruption or authorize another model call.
Keep cancellation and lease renewal independent. No writer pause or
compaction is needed to select a chain.

## Retirement rules

1. **Live state.** Keep only dependencies needed by remaining work, pending
   effects and final assembly. Release consumed values after their last use.
   Charge the recovery read, selected frames and decoded state together.
   Bound live memory by the required
   working set plus page, encoder and pending byte limits. A wide join can
   require linear live state. Never retain every reconstructed prefix.
2. **WAL and receipts.** Recycle Scribe segments only after every accepted
   batch has a verified durable handoff. Apply the existing [receipt window](../../../../architecture/bifrost-design.md#L324-L331)
   and [safe cleanup rules](../../../../architecture/bifrost-design.md#receipt-handoff-and-cleanup).
   Either the hour or the 10,000-identity limit establishes eligibility, never a hard cap
   during stalled recovery. PostgreSQL manages its own WAL and dead tuples.
   Logical deletion does not imply immediate physical file shrinkage.
3. **History.** Keep immutable records under existing Bifrost retention.
   Unselected candidates, unactivated inputs and physical duplicates can
   remain indefinitely. Report these bytes separately. A refused input
   can still be an authorized [group source](handoff.md#group-selection-and-notification).
   Neither receipt expiry nor queue removal authorizes erasing evidence.
4. **Queue.** The verification queue owner sweeps settled rows in bounded
   tenant-scoped batches after terminal publication acknowledgement. Recheck
   under the queue owner's transaction that no lease, dispatch, group,
   schedule, PR or other dependency still needs the row. Preserve original
   admission identity, winner and cancellation semantics. If a scoped retry
   still requires the row, retain it until the identity expires by contract
   or an existing durable authority resolves it unambiguously. Never infer
   absence from a lagging index. Count pins by reason and oldest age. Apply
   admission pressure before exhausting capacity. Initially pin indefinite keyed admissions, group selection digests,
   last group verdict, latest binding execution, unresolved schedule, PR,
   approval, dispatch and publication dependencies. Sweep only provably
   unpinned rows. No new tombstone per run.
   Use the [VE-23 retry scopes](../spec.md#resource-and-installation-proof)
   to decide which rows can retire. Test the production sweep, since
   a fixture deleting a row cannot prove eligibility.
5. **Evidence.** Preserve [existing retention defaults](../../../../architecture/bifrost-design.md#L2265-L2288).
   Queue retirement does not authorize deleting accepted history. Total evidence
   grows with retained executions. A future expiry policy must protect live
   recovery, granted inspection and referenced values across both tables.

## Required regression coverage

- **Encoder, ordinary unit lane.** Exercise the production encoder with
  1, 16, 64 and 256 distinct fixed-size facts. Force one flush per fact,
  then coalesce. Decode every accepted frame, verify each fact exactly once
  and reconstruct the same outcome. Bound total pre-compression bytes by
  independently sized input, new entries and final-only fields plus the
  format's maximum fixed overhead per frame, revision and lifecycle row.
  Fix those constants from the wire layout, never fit them to test output.
  Vary payload size separately. Include a growing Agent conversation,
  fanout and a large early value followed by small updates to catch copying.
- **Shared engine, ordinary verification lane.** Hold final detail constant
  while varying direct depth. Assert constant staging counts, zero progress
  and zero warm coordination statements. For queued runs vary flush frequency
  with lifecycle fixed. Assert unchanged discovery count, no new facts on
  replay and one result selection. Measure high-water live and pending
  bytes through real buffer accounting, including stalled writers and
  takeover. Exercise the configured limit and refusal path without losing
  accepted work. Do not use noisy process RSS as a unit assertion.
- **Real PostgreSQL and Scribe integration lanes.** Run two successive
  cohorts through acceptance, renewal, cancellation,
  settlement and cleanup. Pin one dependency and stall one handoff. Verify
  protected records survive, then release both and advance eligibility
  deterministically. After each drain require zero eligible queue
  rows, receipts and reclaimable segments left behind. Account explicitly
  for active rows, live retry windows, selected history and retained
  evidence. Check scoped retries after receipt removal and queue
  retirement cannot reactivate work. Repeat cleanup to prove idempotence.
  Pin statement counts at 1 and 50 eligible rows within one sweep page
  and verify indexed selection with EXPLAIN on a large fixture.
- **Write accounting.** Count actual Scribe frame bytes, attempts, accepted
  batches and coordination mutations separately. Assert linear growth for
  fixed-width inputs and bounded retries, then inject ambiguous replies
  and check excess writes against the injected attempts. Report physical
  PostgreSQL WAL bytes where attributable, pending segment bytes, oldest
  protected receipt and cleanup lag. Global LSN differences, database file
  size and elapsed time cannot prove per-execution bounds.
