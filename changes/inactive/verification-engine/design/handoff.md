# Verification engine implementation handoff

[Revision 7](../spec.md#approval) governs the [engine](engine.md),
[infrastructure interfaces](interfaces.md) and [storage protocol](notes.md).
Start with the [initiative roadmap](../../../initiatives/verification-engine/roadmap.md).
The [original plan](../acceptance.md) and sequence below describe the
earlier proposal. Follow the [current benchmark decision](../../../initiatives/verification-engine/design.md#required-benchmarks)
when designing successor changes. Earlier reviews do not establish readiness.

## Authority before implementation

The [execution contract](../../../../architecture/wyrd-design.md#verification-progress-and-settlement)
and [Bifrost durability](../../../../architecture/bifrost-design.md#durability-and-visibility)
distinguish byte custody from queue selection. Follow the
[security boundary](../../../../architecture/wyrd-security-posture.md#security-principles),
[recovery rules](../../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery),
[installation sequence](../../../../architecture/operations/deployment-and-release.md#verification-queue-installation)
and [operator runbook](../../../../architecture/operations/runbooks.md).
Keep the [approved migration scope](../spec.md#persistent-contracts).
The crate split requires no migration of its own.

Vala chooses the transition and interprets the committed result. Only
authorized host adapters commit production transitions. They reject stale,
unauthorized or invalid requests. Vala has no direct storage dependency.
For direct calls, test [one logical reservation](interfaces.md#3-verificationrecording)
in the engine and atomic admission of two items in the Scribe adapter.
Prove completion under backlog, immediate refusal on exhaustion before
effects, and accounted loss after delivery failure through the real host.

## Contract owners

Follow the [ownership agreement](notes.md#ownership) and
[interface contracts](interfaces.md#interface-ownership). Keep reusable Agent primitives in Skald. Verify graph
attempts independently of model turns and replay selected continuation
through Vala's session bridge. No server executor router or duplicate
Agent loop is part of this change.

| Owner | Required change or invariant |
|---|---|
| [Verification](../../../../architecture/wyrd-design.md#verification-progress-and-settlement) and [recovery](../../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery) | Replace latest-readable snapshots and stale in-flight inheritance with selected chains. Name the new queued progress commit and pending publication sweep. Preserve 202, lease capacity, original deadlines, dispatch and direct recording semantics. |
| [Bifrost layout](../../../../architecture/bifrost-design.md#L496-L558) and [durability](../../../../architecture/bifrost-design.md#durability-and-visibility) | Name two physical destinations, private framing and projections, pruning and provisioning. Scribe acceptance is durable byte custody. Ordinary WAL, batch fences, receipt expiry, publication and failure domain stay unchanged. |
| [Security](../../../../architecture/wyrd-security-posture.md#L317-L352) | Preserve separate field grants and same-transaction principal cancellation. Raw candidates are internal. Enforce identity on reads, writes, maintenance and reconciliation. |
| [Queue SQL](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs) | Use `wyrd.verification_queue` for the existing queue. Rename in place in the single `verification_progress` migration. No standalone rename migration or data copy. Add the accepted pair and immutable admission timestamp to the existing row, a bounded lifecycle publication version and pending bit and tenant-first partial pending index. Preserve RLS and all existing claim, token and idempotency predicates. No PostgreSQL evidence. |
| [Verification packages](engine.md#crates-and-dependency-direction) | Vala owns the lifecycle, executor selection and construction, one evaluator, one coalescing writer per claim, history validation, selected-chain reconstruction, terminal redelivery and Agent integration. |
| [Server resources](engine.md#infrastructure-contracts) | Bind authority, routes, caches, Python workers, workspaces, gateway, scoped tools and data access. Supply IO, fencing, existing batch lanes and cancellation. Remove graph and recovery policy from server handlers and workers. |
| [Verification tables](../../../../crates/vala/bifrost-storage/src/tables/verification/mod.rs), ingest and Oracle | Update destinations, writers, authorized projections and discovery together. Stream private history to the shared Vala reader. Keep storage maintenance unchanged. |

Preserve the existing HTTP, CLI, MCP, Rust, Python, TypeScript, report,
Operator, PR, schedule, group and SQL journeys under [VE-15–20](../spec.md#consumers-and-access).
Expose no raw physical replacement, compatibility route, new mutation or UI.

## Admission and delivery exceptions

- [PR reservation](../../../../crates/wyrd/wyrd-sql/migrations/20261114000000_pull_request_admission.sql#L12-L18)
  can precede input ACK. Keep it non-runnable, with both pointer fields
  null, until the activation transaction checks the frozen membership,
  installs revision zero and the exact acknowledged digest and makes it
  eligible together. Input IO never holds the reservation lock. Serialize
  activation with cancellation, supersession and refusal. Late ACK cannot
  reactivate a lost reservation. Preserve the direct/queued activation marker.
- [Group refusal](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L311-L335),
  refused PR members and cancellation before activation can terminate
  without input. Publish their authorized disposition with no pointer or
  invented result. Preserve original authority gaps. Never recover or claim
  an unactivated row. Enforce both columns absent or both present, digest
  length and nonnegative sequence. Runnable and previously activated work
  requires the pair. Reject a missing pair on such a row. Test
  pre-ACK cancellation, late ACK, duplicate activation and refusal.
- Preserve [GitHub delivery](../../../../architecture/bifrost-design.md#L589-L599)
  as independent private history facts outside the graph chain. Key by tenant,
  execution, selected revision, digest and event kind. Keep
  `github_delivery` and `github_delivery_cancelled` distinct at the same
  sequence. A cancelled PR reservation without a pair uses its reservation
  identity and an explicit no-input discriminator, never a fictitious zero. Keep first recorded
  outcome, safe reason and refused anchors. Never copy the report body or
  advance progress. Recheck current access and generation on each attempt.
  Missing required outcome remains pending and redelivers, including
  principal cancellation on restart. Preserve the [delivery owner's](../../../../crates/wyrd/wyrd-server-verification/src/github_delivery.rs#L22-L32)
  retry behavior. Include both variants in authorized reads, cleanup pins,
  recovery and same-revision cancellation tests.
  Neither fact is an unselected candidate.

## Group selection and notification

Preserve [the existing group owner](../../../../architecture/wyrd-design.md#L2347-L2464)
and its one bounded Bifrost selection while holding the scheduling-row lock.
The no-lock-across-IO rule applies to the new progress and publication
transactions. Do not change the independent group preparation protocol.

- A supplied input ACK continues to schedule source activity. Preserve
  eligibility even if queue activation later refuses the staged input.
  This exception concerns source membership only. Never launch the refused
  execution. Internal group reads retain source authorization. Protect all
  eligible cumulative inputs and pinned selections across queue retirement.
- A direct summary ACK or first winning queued summary publication ACK
  schedules result activity through the existing outbox owner. A private
  candidate, progress ACK, cancellation or losing result cannot do so.
  Collapse repeated publication identities. Keep original first ingest time
  and result ID across retries. Preserve the known ACK-to-
  scheduling crash window. No new activity ledger or history scan.
- Keep the exclusive PostgreSQL due-time cutoff on actual Scribe ingest,
  cumulative input order, latest eligible result by ingest then result ID,
  selection digest and pending generation protection. Queued result
  eligibility now starts at winning publication after settlement. This
  intentional change can shift a result to a later group. Never backdate it
  to the private terminal batch. For a visible summary missing input or
  selected detail, retain pending and the five-minute incomplete-snapshot
  refusal path. Test a publication straddling the cutoff, refused input
  selection, late siblings, duplicate ACK and re-resolution after restart.

## Reads and grants

Dedicated status, progress, publication, report and detail reads resolve the
trusted retained parent and enforce the caller's current rights and sensitive
content checks. Only fixed tenant-scoped statements may use narrow SYSTEM
storage access. Preserve the exact File association. A live pointer can
select progress before its lifecycle publication. Retired rows require the
published anchor. Never run caller expressions under SYSTEM authority.

Public SQL has no live PostgreSQL join. Use closed, typed projection sources
for the following access classes. Enforce the [managed source boundary](../../../../architecture/bifrost-design.md#L2660-L2684)
on all peers before user expressions. Authorize only the contributing public
fields under the original input, event, output or result permissions. Internal
assembly never grants raw access. Hide unknown parents. A result-only caller
can see granted summaries without acquiring an intermediate grant.

| Surface | Live availability | Published availability |
|---|---|---|
| Discovery and summary SQL | Latest published lifecycle version, may lag current queue | Selected terminal fields only, no verdict for cancellation |
| Input SQL | Direct input on delivery. Queued input after published activation identifies the exact root | Preserve the root digest on each activated lifecycle fact, including terminal |
| Queued progress and publications | Dedicated authorized reads follow the queue pair | SQL progress awaits terminal selection and validated history. Return no unselected rows |
| Output SQL | Direct output after delivery. Queued output awaits winning terminal publication | Only selected details for a result-bearing winner |
| Approval and deferred evidence | Existing owner and grants | Unchanged |

Document queued SQL visibility in the query guide and exercise it in surface journeys.
Use dedicated authorized reads for live progress. Never
substitute a scan of all candidates. Preserve access to direct input and
outcome even when their summary delivery lags.

## Statement and wait budgets

Budgets cover changed data access per operation. Retain existing permission,
target, selector, File and approval resolution separately. Report these separately from the [VE-20 budgets](../spec.md#ve-20--read-and-wait-budgets). No added client round trips. One wave
means all listed calls can run independently.

| Operation | HTTP calls from client | PostgreSQL / Bifrost reads | Waves |
|---|---:|---|---:|
| Warm direct execution | 1 | 0 / 0 coordination or recovery | 0 |
| First claim | 0 | Existing claim returning pair / 1 selected input, 0 progress | 2 including claim |
| Reclaim | 0 | Existing claim returning pair / 1 bounded range including input | 2 including claim |
| Discovery page | 1 | 0 / 1 narrow set query | 1 |
| Terminal detail with published selection | 1 | 0 / 1 set query joining selection to history | 1 |
| Active authorized detail | 1 | 1 set lookup for pointers / 1 bounded range | 2 |
| Uncertain progress commit | 0 | 1 batched reconciliation / 0 | 1 per uncertainty |
| Pending publication page | 0 | 1 indexed page / at most 1 set read for selected details | At most 2 |

If the queue row disappears during active lookup, use terminal selection
within the same Bifrost read. Never guess the highest sequence. Bound pages
and reject an incomplete envelope before dispatch. Check StatementCapture
at 1 and 50 items including mixed ownership, and EXPLAIN large fixtures for
indexed lookups, pruning, bounded bytes and no unintended full scan or
sort. Never issue a query per step, fact or list row.

Additional writes are one set-based conditional update per ready group after
Scribe ACK and a batched conditional pending-marker clear after publication.
Reuse a single fixed-size, monotonic lifecycle version and pending bit on
the existing row. Increment and set pending atomically on admission, actual
status changes (including release and retry), and settlement. No increment
on renewals or progress. Version is independent of revision and refunded
attempts. The publisher reads status and version together, publishes the
latest state with its stable source identity, and clears only that exact
version. A newer pending state may subsume an unpublished intermediate one.
This is a current-state index. It does not promise a record of every transient
lease change. Each fact repeats the small admission dimensions required for
discovery. An old ACK cannot clear later work. Use the existing status owner
for live authoritative polling and dispatches while discovery catches up.
On queue retirement fall back to published status. Keep projection content
stable per version. Only terminal versions carry a selected pointer and
result. For cancellation the pointer may identify a prefix containing an
undelivered decision but the projection suppresses that decision.

Use [TenantConn and RLS](../../../../crates/wyrd/wyrd-sql/AGENTS.md) for
tenant-local groups. No manually appended tenant predicates on that path.
Do not widen a query to batch across tenants. Reuse only authorized typed
operator capabilities for cross-tenant groups. PostgreSQL statement time
governs expiry. Do not hold the progress or publication connection across Bifrost IO. Lease loss
stops new work and releases waiting resources. Queued barriers are background
work. Record every moved or added wait. No direct, gateway, ordinary ingest
or Oracle catalog wait is introduced.

## Proof required in the spec and tasks

Require [standalone execution and build evidence](engine.md#evidence-of-success)
alongside real infrastructure proof. Move each test with the behavior it
protects. Replace latest-readable fallback assertions with selected-tail
deferral, snapshot equality with equivalent reconstructed state and growth
bounds, and separate queued result ACK assertions with terminal selection
and pending publication.
Keep real storage and permission failures visible in their original journeys.

### Normal unit and integration tests

Write each behavioral test before its production change. Run it against
the current engine and record existing passes and expected failures.
Keep passing coverage and show each intended failure turning green.

| Category | Required evidence |
|---|---|
| Storage efficiency | [Encoder fixtures](growth.md#required-regression-coverage) show linear growth and one copy of each outcome in selected history. Compare encoded bytes for identical outcomes and flush schedules before and after. |
| Metadata growth and retirement | Vary graph depth at fixed execution count. Assert constant live coordination space per execution. Measure metadata bytes separately from payload and WAL. Drain two cohorts and verify eligible records retire while pinned records survive. |
| Durability and recovery | Exercise [every crash boundary](notes.md#6-crash-and-takeover-behavior) with real PostgreSQL and Scribe. Include takeover, duplicates and expired receipts. Reconstruct the same result without repeating selected work. |
| Architectural simplicity | Check the registered layout has two core tables and no new coordination tables. Run the same graph through both modes and compare outcomes. Verify one evaluator in review. Capture statements at two graph depths to exclude per-step reads and warm direct coordination waits. |

### L1 verification benchmark

The maintainer requires [VE-26](../spec.md#proving-improvement) for this
change. Extend the [existing verification L1 suite](../../../../benchmarks/README.md)
before production edits. Preserve every existing direct case. Run matched
single-step and canonical multi-step fixtures in both modes.

| Measure | Direct | Queued |
|---|---|---|
| Throughput | Completed responses/s | Unique durably settled executions/s, excluding submission ACKs and retries |
| p99 latency | Request to result | Submission through durable settlement, including queue wait |
| Server CPU | CPU ms per completion | CPU ms per settled execution, including background work |
| Memory | Opening and peak server RSS | Opening and peak server RSS |

Original engine commit: `d7d81b501930508cdf38680e3ef962417d508d2a`.

The first test-only change must record its own clean commit ID in task
evidence alongside this original source revision. Keep that commit runnable
with the original engine. Carry the identical benchmark harness forward.
Run both full clean sweeps at integration before acceptance. Require VALID
results on the same host. Each queued case must gain at least 5% capacity.
No direct throughput, p99 latency, CPU per completion, peak RSS, refusal
or loss regression is allowed. Apply the same cost, refusal and loss
limits to queued work. Evaluate each case independently. [VE-30 build
targets](engine.md#evidence-of-success) are separate.

## Delivery order and evidence

1. **Establish the baseline.** Follow [source preparation](../acceptance.md#before-task-001).
   Keep the original VE-26 runtime baseline separate from the combined
   pre-extraction build measurements.
2. **Extract the engine.** Follow the [refactor order](engine.md#order-of-work).
   Bind in-memory and production adapters under the current storage protocol.
3. **Encode incremental history and record direct calls.** Prove golden
   vectors, reconstruction, limits, [growth](growth.md) and delivery behavior.
4. **Fence queued progress.** Install the final queue schema, admit work, select acknowledged
   progress and reclaim from the exact selected chain. Test both lease race
   orderings and mixed batches against real Scribe and PostgreSQL.
5. **Settle and publish.** Exercise cancellation, dispatch, pending versions,
   redelivery and [crash boundaries](notes.md#6-crash-and-takeover-behavior).
6. **Switch consumers.** Verify authorized projections, group selection and
   GitHub delivery with delayed, duplicated and unavailable records.
7. **Retire queue rows.** Release eligible coordination rows and preserve
   retry identities, group sources and evidence. Measure the storage cost
   of unused writes. No verification-specific physical deletion.
8. **Qualify the integrated engine.** Use a fresh installation, restart
   the process, verify the integrated flow, compare builds and run both
   L1 sweeps. Full journey suites run only at change review.

Implementation owns private Rust helpers, statement layout within the
approved budgets and fixture organization. No UI milestone gates execution.

## Scope of earlier reviews

Earlier reviews evaluated a design with physical repair. Revision 7
supersedes that approach. The [reader](notes.md#7-reconstruction) and
[retention rules](growth.md#retirement-rules) govern this packet.

Preserve the two visibility decisions approved in revision 4. Live
queued progress remains available through dedicated authorized reads while
public SQL waits for terminal selection. Group result eligibility moves to
the winning published summary and can cross a due-time boundary. Carry
both into the change summary and acceptance journeys.
