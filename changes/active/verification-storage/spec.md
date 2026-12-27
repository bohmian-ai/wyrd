---
id: SPEC-verification-storage
revision: 2
status: approved
---

# Resume hosted verification from the queue's selected history

Approve the [fresh-install cutover](design/notes.md) for [change 3](../../initiatives/verification-engine/roadmap.md#delivery-order).
Today a [hosted worker](../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L191)
can see an older checkpoint while the answer it needs is still arriving.
After cutover, a replacement waits for the exact selected answer and resumes
the same execution. A call made before selection can still repeat and incur
spend. Recovery can wait for the original Scribe volume. Permanent loss of
unpublished WAL remains outside automatic recovery.

**Approval covers one storage transition.** PostgreSQL decides what a live
worker may resume. Bifrost keeps the facts and publishes the winning
disposition. This adds a fenced update for selected progress and complete
validation on recovery. Discovery can lag live status. Keep settled rows.
[Retirement and throughput](../../initiatives/verification-engine/roadmap.md#delivery-order),
release, deployment and comparative benchmarks are separate decisions.

## Installation and ownership

**REQ-001 — One format at activation.** Keep every intermediate merge safe
to serve the existing hosted protocol. First prove the restart in REQ-007
on isolated fresh stores. Activate the migration, SQL callers, registrations,
writers and all dependent readers together wherever a partial switch could
create competing continuations or misread a record. Remove superseded
snapshot and separate result retry paths at activation. No production toggle,
dual writes, compatibility reader, populated pre-release upgrade, import or
implicit reset. Preserve [runtime](../../completed/2026/verification-runtime.md)
and [replay](../../completed/2026/verification-replay.md) ownership. Inspect
dependencies and the active call paths. Vala retains static dispatch, graph,
canonical framing, selection, recovery and publication decisions. The host
supplies authorized resources, bounded IO and fenced transactions.

**REQ-002 — Installed queue.** Run the [ordinary leased migration sequence](../../../architecture/operations/deployment-and-release.md#verification-queue-installation)
on an empty store. One forward `verification_progress` migration first
renames `wyrd.verifier_executions` in place to `wyrd.verification_queue`.
Install the [agreed schema](../../inactive/verification-engine/spec.md#persistent-contracts)
including immutable `admission_at`, nonnegative bigint `accepted_revision`,
32-byte `accepted_digest`, monotonic `lifecycle_version`, `publication_pending`
and tenant-first partial index `verification_queue_publication_pending`.
Activated rows require both pointer fields. Unactivated rows have neither.
Keep payloads out of PostgreSQL. Update `wyrd.renew_verifier_leases` and
`wyrd.complete_verifier_executions`. Preserve indexes, grants, forced RLS
and cancellation trigger and notification function. Verify schema and RLS
before serving. Rerun unchanged with one recorded application and intact
checksums. Reject invalid pairs and demonstrate isolation, renewal, wakeup,
release and single and batched completion across two tenants.

**REQ-003 — Two physical Bifrost tables for execution state.** Inspect the
[registered layout](../../../architecture/bifrost-design.md#L496-L557)
and real writes. Private `bifrost.verification.execution_history` holds
immutable input, direct outcomes, incremental queued facts and independent
GitHub delivery records. Narrow `bifrost.verification.executions` holds
lifecycle versions with trusted parent, origin, activation digest when
present, exact identities, correlations and times. No per-step payloads in
discovery. Only terminal versions expose a selected pair when present.
Only the winning result carries result ID, verdict and execution timing.
Preserve sanitized no-result dispositions. Keep approvals, evidence, File
bytes and PR membership at their existing owners.

Both tables use the same immutable UTC admission day fixed before staging,
or reservation time for no-input cases. Cluster within tenant by execution
and sequence for history and by admission and execution for discovery.
Cross midnight during a keyed retry and verify unchanged routing and
distinct admission, ingest and finish times.

## Admission and recovery

**REQ-004 — Direct verify.** Reserve input and outcome together as two
bounded outbox items before effects. Exhaust item and byte capacity
separately and observe immediate refusal without a call or partial staging.
With capacity available, hold delivery and observe a response without
queue, checkpoint, recovery or persistence waits. Compare direct and
queued judgments, citations and ordered detail. On successful delivery
observe one logical input, outcome and summary. Count delivery loss and
verify release or transfer on success, failure and cancellation through drain.

**REQ-005 — Queued activation.** For submissions, schedules, groups and PRs,
use Vala's `submit_history` admission for activated work. Pin input, source,
window and [accepted authority](../../../architecture/wyrd-security-posture.md#L165-L187).
Only after Scribe acknowledges every input frame may PostgreSQL commit
revision zero. Only committed admission earns a submission 202. Preserve
[PR handoff and redelivery](../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery).
Interrupt before acknowledgement, before commit and after commit. Rollback
leaves schedule cursor and pending group generation intact. Commit consumes
only the selected generation. Same-key retries in scope return the same ID
without reset and changed content conflicts. Late receipts cannot activate
superseded, refused or cancelled work. Preserve truthful no-input reservations
and refusals without invented authority, verdict, claim or dispatch.

**REQ-006 — Hosted capacity.** Enforce [replay limits](../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery)
of 32 MiB and 50,000 logical facts per queued execution including root,
terminal and framing. Reserve 64 KiB and one fact inside those limits for
closure. Count selected, frozen and pending facts once. Supply and enforce
hosted `action_bound` and `check_bound` maxima before effects. Attribute
each new source to its first consuming attempt via `TenantEvidence::consumed_by`.
Show concurrent producers fitting independently, impossible plans refused
before activation and no effect starting without room for its bounded
outcome. Permanent exhaustion selects a bounded `execution_history_exhausted`
failure. Temporary pressure defers. Measure live charges for actual buffers,
decoded copies and directories through drain, including duplicate and losing
frames exceeding 32 MiB physically for an in-limit chain. Hold the shared
memory governor's byte budget fixed. When the selected chain and streaming
buffers fit, increasing duplicates must still allow completion without
retaining the scan, exceeding that budget or leaving charges after drain.

**REQ-007 — Selected restart.** On a real server with PostgreSQL and Scribe,
claim the selected pair, tenant, execution, token, admission coordinates and
remaining deadline together. PostgreSQL derives expiry from original queue
`created_at` plus execution timeout. Use Vala's shared reader for recovery
and inspection. Stream backwards, discard siblings, collapse exact duplicates,
validate all frames and predecessors through the input and require clean
stream completion before folding forward or permitting effects.

Stop after selecting `review` before parking. Give a fresh worker only
the predecessor, then a competing revision. Neither permits a call, attempt
spend, deadline reset or fallback, even on the last claim. Interrupt a
stream after valid frames, supply an unsupported version and corrupt a
selected predecessor separately. Verify zero dispatch in each case. Preserve `execution_state_unavailable` and
`execution_state_incompatible` for unavailable and unsupported state.
Confirmed corruption blocks dispatch until the original chain is verified.
Retain evidence and cancellation throughout. Restore the chain and grant
approval. Only `publish` runs next. Compare actual provider and tool calls,
remaining budgets, receipts and ordered result with uninterrupted execution.
Reuse replay's graph coverage and exercise hosted recovery across approval
wakeups, Agent compaction, tool publication and exact File associations.

**REQ-008 — Selection under takeover.** Follow the [progress protocol](../../../architecture/wyrd-design.md#verification-progress-and-settlement).
Coalesce in memory with one frozen batch per execution. Select required
facts before retry, deferral, park or settlement. Preserve approval, File
and evidence barriers. After all frame acknowledgements, advance exactly
one revision in a set-based update matching tenant, execution, running
status, token, unexpired lease at PostgreSQL statement time and prior pair.
Group ready rows without waiting to fill a batch or holding locks across IO.
Race takeover in both orders alongside healthy claims. Reclaim inherits a
committed advance or the stale writer loses alone. Drop append and commit
replies separately. Retry identical bytes and identity even after receipt
expiry. Reconcile ownership and pointer together. A matching successor
proves selection, only the still-authorized predecessor permits retry, and
divergence or ownership loss stops the writer. No loser becomes a predecessor.

## Settlement and publication

**REQ-009 — One disposition.** Release compute at graph exit and retain
claim capacity and renewal through token-fenced settlement. Restart after
terminal selection before settlement, including after deadline or attempt
exhaustion. Restore the same result ID, timing, verdict, ordered detail,
provenance, citations, outputs and explicit null versus absent values, or
the original sanitized failure. Never rejudge. Lose the settlement reply
and verify one logical disposition and unchanged dispatch identities.
Cancellation or principal revocation can win immediately in PostgreSQL
during Scribe outage, freezing the pointer and suppressing losing success
and Operator dispatch. Preserve missing-SYSTEM failure, group verdicts,
PR extraction and the accepted permission ceiling. Check protected actions
and live source availability at use, including after restart. Denial,
lease loss and IO failure cannot become judgments.

**REQ-010 — Publication survives restart.** Mark a new lifecycle version
pending atomically on admission and actual status changes. Renewals and
progress produce no discovery rows. Retry bounded pending pages after
restart and clear only the acknowledged version. Intermediate versions
may coalesce. Lose a terminal acknowledgement and deliver an older
admission acknowledgement last. Observe eventual publication without
graph retry, new result or premature clear. Collapse repeated identities
and select the greatest committed version per tenant and execution.
Conflicting terminal identities must surface an integrity failure.
Verify the published pair resolves the winner independently of arrival
order while retaining the settled queue row.

## Readers and downstream work

**REQ-011 — Authorized visibility.** Pause publication separately from
execution. Live status follows the queue. Dedicated progress, publication
and detail reads use its pair and fixed tenant-scoped SYSTEM statements
after [current parent and sensitive-content checks](../../../architecture/wyrd-security-posture.md#L321-L341).
Verify exact private File identity, deny same-digest substitution and hide
unprovable parents. Retain proven parent access after Card deletion under
surviving grants. Preserve nonblocking audit and independent evidence and
approval permissions.

Expose only `bifrost.verification.executions` and
`bifrost.verification.execution_history` for execution SQL. Remove all
superseded execution names at activation. Oracle enforces independent
summary, input, progress and output rights under current parent authority.
A history reader sees only granted kinds, even when counting every row.
Direct input and outcome follow delivery independently of the summary.
Queued input requires published activation, progress a validated terminal
selection and output a winning result. Output access confers no progress
access. Never expose private candidates or arbitrary SYSTEM SQL.
Exercise disjoint grants, another tenant and revoked access before and
after publication. Verify [source filtering](../../../architecture/bifrost-design.md#L2660-L2684)
before expressions, joins, counts and paging on local and peer paths.

**REQ-012 — Existing journeys.** Verify and Open in Query use the same
caller-authorized selection and binds over the latest published execution
per activated ID. Apply status filters after version selection. Only the
page adds continuation and lookahead. Verify and Query must agree on
running work before progress is visible. Count judgments only for rows
with a result ID. Preserve [shipped surfaces](../../../architecture/wyrd-design.md#L2470-L2600)
without new tools or wire changes. Exercise affected HTTP, CLI, MCP, Rust,
Python and TypeScript journeys through the real server and repository
PostgreSQL, including refusal and denied access. Check compact versus
detailed results, pending detail, wait timeout, cancellation, input,
invocation, publication, feedback, evidence, latest admitted binding,
reports and independent Operator status. In the [PR signoff journey](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_approvals.rs#L286),
green CI, restart and approval retry preserve one occurrence, receipt and
execution. Check [Verify admission and Home finish windows](../../../crates/wyrd/wyrd-server-analytics/src/query/executions.rs#L35-L48)
across days and preserve Drift ordering.

**REQ-013 — Group selection.** Under the [existing scheduling lock](../../../architecture/wyrd-design.md#L2378-L2440)
preserve cumulative selection, repeated source slots, ordered IDs and
missing values. Supplied inputs remain eligible after refusal. Input and
direct or winning queued summary acknowledgements schedule activity.
Private candidates never do. Count duplicates once at first ingest.
Choose the latest visible eligible result by first ingest then result ID,
strictly before the exclusive due time. Vary visibility and acknowledgement
order independently. An earlier ingest hidden at selection can join a later
snapshot. A late acknowledgement cannot backdate a result. Missing selected
input or output keeps the group pending. More than five minutes past due
by PostgreSQL time, atomically consume that pending row with one
`WYRD_VERIFICATION_409_SNAPSHOT_INCOMPLETE` refusal and no evaluation or dispatch.

**REQ-014 — GitHub delivery.** Preserve [delivery identity](../../../crates/wyrd/wyrd-server-verification/src/github_delivery.rs#L22-L32)
as [private history](../../../architecture/bifrost-design.md#L581-L600) independent of graph selection.
Reuse selected extraction without reacquiring it from GitHub. A missing
required outcome reads as pending. Recheck access and PR
generation. Restart with a missing outcome and retry only missing delivery.
Re-parking cannot overwrite a recorded outcome. Normal and cancellation
updates remain distinct even at the same selected pair. Use reservation
identity without input. Check original report references, safe metadata
and unchanged graph progress.

## Cost of changed reads

**REQ-015 — Bounded access.** Apply these [ceilings](../../initiatives/verification-engine/design.md#read-and-wait-budgets)
per operation. Allow one HTTP request per client invocation or page and zero
for internal work. A wave is one sequential round of independent reads.
Existing authority, target, selector, approval, File, dispatch and later
lease operations retain their separate limits.

| Operation | PostgreSQL statements | Bifrost statements | Waves |
|---|---:|---:|---:|
| Warm direct coordination and recovery | 0 | 0 | 0 |
| First claim with input only, or reclaim with input and history | 1 | 1 | 2 |
| Discovery page or published terminal detail | 0 | 1 | 1 |
| Live progress, publication or detail | 1 | 1 | 2 |
| Uncertain selection reconciliation per group | 1 | 0 | 1 |
| Pending publication page | 1 | 1 | 2 |

Apply the discovery ceiling to each Home or Drift verification query and
the published-detail ceiling to the group source selection under its
existing scheduling lock. Apply the live-detail ceiling to the GitHub
delivery check against a live selection. These counts cover verification
storage access, excluding independent scheduling and provider operations.

Warm Verify opens with both facets in three parallel HTTP requests and at
most five Bifrost statements, or two requests and three statements with
facets closed. Paging, sorting, regrouping or opening one uncached facet
costs one request and one statement. Closing costs none. Batch labels,
keep warm catalog reads at zero and allow one earlier cold session request.
Bound and page lists. Use StatementCapture with 1 and 50 items, expected
rows and a known lookup to expose blind probes. Verify seeded EXPLAIN plans,
indexes and pruning without unintended sorts, full scans or per-row reads.
Include finish windows crossing admission buckets. Account for every added
or moved PostgreSQL, Scribe, object storage and Vault wait.
