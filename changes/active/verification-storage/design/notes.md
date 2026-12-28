# Resume hosted verification from the work the queue selected

Status: finalized

[Roadmap change 3](../../../initiatives/verification-engine/roadmap.md#delivery-order)
brings [accepted replay](../../../completed/2026/verification-replay.md)
to a fresh Wyrd installation. After a worker disappears, the caller keeps
the same execution, approvals, spend and result. A replacement can wait
for selected work to become readable. It must never repeat that work or
expose a competing answer. Effects before selection can still repeat.

## Public SQL

The maintainer approved exactly two execution names under
`bifrost.verification`. Oracle exposes authorized rows under each name.
Only the two [physical stores](../../../inactive/verification-engine/design/notes.md#2-physical-layout)
receive execution writes. Neither exposes its raw records to caller SQL.

| Name | What the caller can ask | Why this shape |
|---|---|---|
| `executions` | Which admitted executions are running, how did each end, and which produced judgments? | One latest published row per execution. Lists and aggregates read narrow lifecycle facts without decoding history or contacting the queue. |
| `execution_history` | What was admitted, what happened, and what did the winner produce? | Many authorized records per execution. A closed `kind` distinguishes input, progress and output, with typed detail only for that kind. Progress belongs here. |

At activation remove all superseded execution registrations, SQL names,
schemas, writers, readers and grants. No aliases, compatibility views,
data import, dual writes or additional materialization.

The [initiative](../../../initiatives/verification-engine/design.md#integration-activation-and-release)
keeps approval decisions and deferred evidence independent. Retain
[`approvals` and `evidence`](../../../../architecture/bifrost-design.md#L622-L645).
[Destination delivery](../../../../architecture/wyrd-design.md#L3550-L3563)
owns reaction attempts in `deliveries` under its own access rules.
Those attempts are distinct from GitHub delivery facts in execution history.
The two-table count describes execution storage only.

### Selection and access

Follow the [original read handoff](../../../inactive/verification-engine/design/handoff.md#reads-and-grants).
Deduplicate lifecycle versions and choose the greatest committed version
before filters. Reject conflicting terminal identities. Exclude unactivated
reservations and refusals from discovery. Preserve activated errors and
cancellations without a verdict. Expose identity, attribution, origin,
admission, published status and applicable winning summary fields only.
Dedicated reads retain live queue status and progress. SQL can lag.

For direct work, input and outcome each become readable on delivery even
if summary publication lags. For queued work, expose the exact admitted
input after published activation. Progress and publication facts require
a validated terminal selection. Only a result-bearing winner yields output
detail. A readable summary can precede detail. Exclude competing branches,
raw frames, private File locations, digests and recovery pointers.

The [security contract](../../../../architecture/wyrd-security-posture.md#L321-L334)
requires independent input, progress, output and summary access.
[Oracle already owns authorization](../../../../architecture/bifrost-design.md#L2648-L2684).
Use its shared permission checker, pinned source identities, trusted parent
filter and peer validation. Apply tenant and sensitive-content checks.
Keep raw storage inaccessible to caller SQL, even with broad grants.

Preserve the [closed grant and profile decisions](../../../inactive/verification-engine/review/acceptance-dec16-r2/domain.md#closed-decisions-and-carried-scope)
from FIND-007-1 and FIND-007-2. The catalog assigns stable tenant-scoped
`TableUid` identities to summary, input, progress and output. These are
permission metadata. They create no additional SQL names, storage,
writers or maintenance work.

Oracle resolves the [grant mapping](sql-grants.md) in the pinned catalog
before planning or reading. The summary identity authorizes `executions`.
For `execution_history`, intersect the caller's effective grants with the
input, progress and output identities. Refuse a source with no applicable
grant, including in joins. A single combined history grant would expose
unrelated data. Restrict rows to permitted kinds and trusted parents
before caller expressions. An output-only reader counts only outputs,
even with no predicate. Internal assembly confers no intermediate rights.

A grant on `executions` includes unfinished and unsuccessful work. Require
explicit grants for the new surface. Never widen a winner-only role by
default. Verify search and Query require the same source and parent rights.
Parent-only callers keep dedicated reads.

### Live capture authorization

An output-only caller can count winning outputs for authorized parents
on any Oracle node. Oracle may use lifecycle records to select those
outputs. That use grants no summary or progress access. The same limits
apply to joins, cached plans, later pages and stream output. Recheck
current authority before further disclosure and on profile reopen. Restricted
plans and profiles may show `RestrictedExec` and the final authorized row
count. They must hide physical estimates and intermediate metrics that
distinguish hidden records from absent ones.

**Oracle decides what the caller may read.** Bind the verified tenant,
operation, authorization revision, ceilings, trusted parent scope and
contributing logical rights to the query and its pinned sources. Include
each physical `TableUid` separately from the [logical grants](sql-grants.md).
Only an explicit SYSTEM principal may request raw execution reads. Neither
an absent revision nor the cluster certificate confers that authority.

**Scribe validates before listing.** Even an empty `ListActiveStreams`
response reveals a publication revision. Send the authorization boundary
once per listing. Apply the same [receiver checks](../../../../architecture/wyrd-security-posture.md#peer-identity-and-distributed-oracle)
locally and over the peer connection. Validate the attempt, tenant, scope,
target and fence, deadline, body digest, protocol and resource limits.
Compare the pinned physical UID with Scribe's registration before opening
metadata or capturing live data. Use private peer v6 for listings and
fragments. Membership continues to advertise tail capability v1.

**Fragments reuse the capture.** Scribe computes the permission digest
and retains it with the attempt, tenant, table identity and expiry for
each nonempty capture. Each fragment carries the digest alone as evidence
of the delegated permissions. Check every assignment against retained
state before plan decoding or provider access. Never reopen lost captures.
A refusal takes precedence over a sibling outage. Release sibling captures
and audit each security refusal once on the system-owner chain until
trusted receiver state binds a tenant, then on that tenant's chain.

#### Receiver catalog cost

Per Scribe, table and attempt, reject locally invalid requests before SQL.
A cold listing costs one catalog statement even when empty. Retain the UID
in the existing registration cache across publication, including on idle
Scribes. Definition edits and listener loss invalidate that reuse. A UID
alone cannot supply schema or layout. A warm listing costs zero statements.

Defer document reads until an authorized fragment needs a schema. Reuse
the schema or immutable metadata reference from listing. If only the UID
was warm, share at most one first-use lookup across the capture. A schema
fingerprint mismatch permits one fresh read bypassing both caches. Reject a
changed UID before opening the document. A second mismatch ends the read.
These internal waits add no verification query, RPC or role lookup.
[Discovery budgets](../spec.md#cost-of-changed-reads) remain unchanged.

[007 remediation](../tasks/TASK-007-remediation.md#acceptance-and-execution-record)
owns the focused proof, including the registered local success case and
database-free refusal checks. [008](../tasks/TASK-008-activate-storage.md)
owns integrated visibility and revocation across local and peer sources.

### First proof and cutover

At TASK-007 candidate `3cb740f31`, Verify reads published lifecycle while
Open in Query infers status from withheld events. A running execution
disappears under the exported running filter. Use one caller-authorized
selection over `executions` with the same typed binds for both. Only
pagination and lookahead differ. Remove the discovery bypass. Reauthorize
reruns. With no visible progress, both reads must return that ID once.
After completion and a late older running fact, both must omit it.
Reject denied-kind leakage through counts, revoked grants or peer reads.
A history scan for a summary or an extra round trip fails the design.

Use `result_id IS NOT NULL` before judgment counts, ordering, limits and
joins. Preserve Verify admission windows, Home finish windows, Drift
ordering and pruning, and group cutoff and supplied-input rules. Keep
the serving format intact until one fresh-install cutover of registrations,
permissions, readers, writers, Verify, Query, Home, reports, SDKs, CLI,
MCP, examples and documentation. Update saved-query guidance explicitly.
Prove selection and grants locally first. Reserve cross-surface journeys
for integration. The [reference research](../../../inactive/verification-engine/design/research.md)
supports incremental history, batching and committed selection. SQL name
count alone establishes no throughput or latency improvement.

## Which record answers each question?

- **What happened?** `bifrost.verification.execution_history` holds private,
  immutable inputs, direct outcomes, queued changes and independent GitHub
  delivery records. It may contain competing writes. Arrival order has no
  authority.
- **What can a live worker resume?** PostgreSQL's `wyrd.verification_queue`
  owns the lease, live status and selected revision and digest. Scribe
  acknowledgement alone cannot select a continuation.
- **What was published?** `bifrost.verification.executions` holds narrow
  lifecycle versions for discovery. The winning terminal version preserves
  the selected pair when present. After queue retirement, readers follow
  that pair into history to reconstruct detail without rerunning the graph.

## Hosted baseline before storage integration

In the [PR signoff journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_approvals.rs#L286),
opening PR 1 at `H1` creates a pending `signoff`. Publishing green CI
preserves the approval ID. An authorized approval returns a receipt that
a retry can retrieve, and the same execution finishes with a passing verdict.

On replay's accepted main revision `c45b9f468`, the [PR admission owner](../../../../crates/wyrd/wyrd-server-verification/src/github_pull_requests.rs#L840)
still submits a pinned input through the cumulative recording path.
[HostedClaim::stored_state](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L191)
asks for the newest readable snapshot. That read cannot tell whether a
later selected answer is temporarily hidden. Vala already knows how to
make this distinction given a claim and a stream of frames. The remaining
work is to supply those resources and make every consumer honor the choice.

## First useful result

Run one queued verification through a real worker, PostgreSQL and Scribe
on isolated fresh stores. Select the `review` answer, stop the worker
before it parks, then reclaim on another worker. Show only the predecessor,
then a sibling at the selected revision. Neither permits a call. Restore
the exact chain and grant approval. Only `publish` runs next. Count actual
provider and tool calls and compare receipts, remaining budget and ordered
detail with uninterrupted execution. Restart again between terminal
selection and settlement. The original result ID and timing must survive
even on an expired final attempt.

Use this journey to prove the adapters together before switching hosted
traffic. A writer-only rollout would leave readers interpreting the wrong
format. A second reader or dual writes would create competing recovery
paths. Keep the existing hosted path intact while isolated work lands,
then replace all inseparable producers and consumers together.

## One execution through storage

1. **Admit.** Use Vala's `submit_history` for queued activation. Pin the
   admission bucket before staging. Acknowledge submission only after
   Scribe accepts every input frame and PostgreSQL commits revision zero.
   Preserve keyed retry and conflict behavior, schedule cursors, group
   generations and PR reservation fences. A late ACK cannot activate a
   refused, cancelled or superseded member. Never fabricate a missing input.
2. **Bound real effects.** Supply `action_bound` and `check_bound` from
   hosted execution limits. Have `TenantEvidence::consumed_by` attribute
   each new source to its first consuming attempt. The current default
   charges every attempt for all sources. Prove concurrent producers can
   fit independently and an over-limit effect cannot start. Reuse Vala's
   [capacity and recovery rules](../../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery),
   including reserved closure, temporary deferral and charges through drain.
3. **Select and resume.** Keep canonical encoding, selection decisions and
   the shared streaming reader in Vala. Scribe takes custody. PostgreSQL
   advances exactly one revision from the prior pair under the running
   tenant execution's current token and unexpired lease. Batch independent
   updates. A stale row loses alone. Retry ambiguous appends identically
   and reconcile uncertain commits against ownership and the pair together.
   Claim the original deadline and bucket with the pair. Validate through
   the pinned input before effects. Preserve unavailable and incompatible
   errors, block on corruption and keep cancellation available.
4. **Settle and publish.** Keep renewal through fenced settlement after
   releasing compute. Cancellation or revocation can win while Scribe is
   down and suppress both success and Operator dispatch. Replace separate
   result delivery with selected terminal history. Admission and status
   changes mark a lifecycle version pending in the same transaction.
   Retry bounded pages after restart. Clear only the acknowledged version.
   Progress and renewal produce no discovery rows.
5. **Read.** Keep live status and selection on the queue. Dedicated reads
   check current access to the trusted parent and sensitive content before
   resolving selected detail through fixed tenant-scoped SYSTEM queries.
   [Public SQL](../../../../architecture/wyrd-security-posture.md#L321-L337) filters before expressions on
   every tier. Keep independent input, progress, output and summary grants.
   Queued input requires published activation, progress a validated published
   terminal selection, and output a winning result. Direct records follow
   delivery. Preserve separate approval and evidence access and exact private
   File associations. Conflicting terminal identities are integrity failures.

Direct verification keeps its single nonblocking reservation for both
outbox items, immediate pressure refusal and asynchronous delivery. Change
the destination of its records without adding queue work or durability waits.

## Activation and acceptance

Use the [ordinary fresh installation](../../../../architecture/operations/deployment-and-release.md#verification-queue-installation)
and [original physical and queue contracts](../../../inactive/verification-engine/spec.md#persistent-contracts).
One forward `verification_progress` migration first renames
`wyrd.verifier_executions` in place to `wyrd.verification_queue`. Install
its final constraints, pending index, lease and completion functions with
all callers. Preserve forced RLS, grants and cancellation notifications.
Switch [Bifrost registrations](../../../../architecture/bifrost-design.md#L496-L557),
writers and readers together to private `execution_history` and narrow
`executions`. Verify an unchanged migration rerun and startup checks.
No production toggle, populated-store upgrade, implicit reset or import.

Prove the following at the hosted boundary, reusing replay's graph tests.

- Race takeover in both orders and drop replies at append, selection,
  settlement and publication. Delay an admission ACK past terminal
  publication. Verify one logical winner, healthy sibling progress and
  no graph retry. Exercise duplicate-heavy streams and partial reads.
- Pause publication independently. Compare live reads, public SQL and
  discovery before and after release under disjoint grants, revocation
  and another tenant. Exercise the signoff journey above. A leaked sibling,
  duplicate approval or premature output fails acceptance.
- Preserve [consumer semantics](../../../initiatives/verification-engine/design.md#integration-activation-and-release)
  across Verify, Home, Drift, binding and report reads. Cross midnight
  between admission and finish. Keep repeated group slots and supplied
  inputs even after refusal. Select visible winners by actual first ingest
  strictly before the cutoff, breaking ties by result ID. An earlier ingest
  hidden at selection can qualify next time. ACKs only schedule activity. Resume
  only missing GitHub deliveries after checking generation and access.
  Keep cancellation delivery distinct and outside graph history.
- Exercise affected positive and negative HTTP, CLI, MCP and SDK journeys.
  Pin [read and wait budgets](../../../initiatives/verification-engine/design.md#read-and-wait-budgets)
  at 1 and 50 items with statement capture and seeded plans. Account for
  storage waits and memory through drain. Update the public SQL contract at activation.

Keep settled rows, including published rows. [Retirement](../../../initiatives/verification-engine/design.md#integration-activation-and-release)
owns deletion, retained retry proof and rebuild closeout. Throughput work,
release and deployment remain separate. Hosted performance is unmeasured
until the [agreed comparisons](../../../initiatives/verification-engine/design.md#required-benchmarks)
are explicitly requested.
