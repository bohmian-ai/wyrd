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
proved registered local success and database-free refusal checks. Verify
visibility and revocation across local and peer sources with the scoped
reader below.

### First proof and cutover

Verify and Open in Query share one caller-authorized selection over
`executions` with the same typed binds. Only pagination and lookahead
differ. Reauthorize reruns. With no visible progress, both reads must
return a running ID once. After completion and a late older running fact,
both must omit it. Reject denied-kind leakage through counts, revoked
grants or peer reads. A history scan for a summary or an extra round trip
fails the design.

Use `result_id IS NOT NULL` before judgment counts, ordering, limits and
joins. Preserve Verify admission windows, Home finish windows, Drift
ordering and pruning, and group cutoff and supplied-input rules. Keep
the serving format intact until one fresh-install cutover of registrations,
permissions, readers, writers, Verify, Query, Home, reports, SDKs, CLI,
MCP, examples and documentation. Update saved-query guidance explicitly.
Prove each consumer with its owner. Confirm production wiring on the
ordinary installation at activation. The [reference research](../../../inactive/verification-engine/design/research.md)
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

## Remaining delivery after TASK-007

[Approved revision 2](../spec.md) stands. TASK-001 through TASK-007 landed
through `54e481ff5`. Replace the combined TASK-008 assignment with the five
consumer PRs below and one [activation PR](#activation-and-acceptance).
Use its unfinished diff only as reference. Start each PR from integrated
`main` and land it with its own working consumer and focused proof.

Keep ordinary installs serving the current format. Exercise the real
owners on the [isolated installation](../../../../crates/wyrd/wyrd-testing/src/server.rs#L5735)
with repository PostgreSQL and Scribe. Confirm the selected queue and
both registered sources actually ran. Extend that composition at the
consumer's existing fixture, without another runtime, production switch
or duplicated journey. Carry the same assertions onto ordinary startup
when the isolated setup is removed.

### 1. Evaluate and inspect the selected group

[005](../tasks/TASK-005-consumer-selection.md) selects and activates the
group. The [selected runner](../../../../crates/wyrd/wyrd-server-verification/src/runner/selected.rs#L123-L141)
still returns `InputUnreadable` for that claim. Finish this path first.
After the scheduling transaction, the worker and detail reader resolve
the same [pinned selection](../../../../architecture/wyrd-design.md#L2436-L2447).
Read supplied inputs even after refusal and only the named winning
outcomes. Resolve nested groups in batches across each level. Preserve
order, repeated slots and missing values. Never select again on reclaim.

Charge buffers, decoded values and repeated copies while they coexist,
before retaining them. Temporary pressure or incomplete reads defer work
without judgment or dispatch. Keep the existing five-minute rule for
incomplete selection under the scheduling lock separate from worker retry.

Extend [the existing snapshot and size cases](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_groups/selected.rs).
Run the selected snapshot after later evidence arrives, interrupt and
reclaim, then compare judged and returned slot values. Exercise nested
reuse and memory refusal at the reader. Check release through drain.
At 1 and 50 sources capture the whole detail request, including the initial
history read. Report the total and the [separate selector cost](../spec.md#cost-of-changed-reads).
Keep one Bifrost statement for published detail itself and one for
selection under lock. Show one batched read per nonempty selector level
independent of member count, a known hit, expected rows and seeded pruning.

### 2. Keep a review tied to its admitting generation

Use the real webhook, reservation, approval and delivery owners. In
[the signoff journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_approvals.rs#L286),
open PR 1 at `H1`, publish green CI, restart, approve and retry. Require
one execution, occurrence and receipt. Redelivery must reuse extraction,
send only missing delivery and preserve separate cancellation identity.
Reuse [006's delivery failures](../tasks/TASK-006-github-delivery.md).

A refused member has no input. Resolve its review from the frozen PR
membership under current parent access. Keep it out of execution SQL.
Use the existing Chromium case `Reviews open from Verify and an execution
at the admitting set` for the cancelled, queued and page-two refused
members. Require the original generation and the page containing the
selected member. Fix the association or fixture at its owner without
substituting an admitted member or extending a timeout.

### 3. Grant and enforce scoped SQL access

An administrator binds only the needed [logical rights](sql-grants.md).
Use the authenticated User's [tenant_id](../../../../crates/shared/wyrd-client/src/principals/handle.rs#L261)
and the existing [ExecutionGrant derivation](../../../../crates/vala/vala-sql/src/queries/olap_catalog.rs#L109-L156)
in a tested grant example. Use the tenant UUID from `Principals::me`,
never the route key. Derive each UID from the catalog namespace and
`<tenant UUID>/<right>` as the owner does. Bind `bifrost_query:read` at
that table scope alongside the required parent access. Server validation
remains authoritative. Keep the wire shape and role defaults unchanged.
Publish the example with the SQL switch.

Exercise the example with a User administrator. Use the resulting rights
in the [cross-pod reader](../../../../crates/wyrd/wyrd-testing/tests/bifrost/oracle/distributed.rs#L2061).
Use the same isolated store on the producing and querying pods. Prove a
peer actually executed the query. Compare local and remote results over
live and persisted rows. Output alone permits only winning outputs before joins,
counts and paging. Check another parent, another tenant, revocation and
physical UIDs. Reuse the local grant matrix and capture refusals from
004 and 007. The new proof is the real grant through peer execution.

### 4. Carry the same selection from Verify to downloaded CSV

Reuse the grant setup from 3 with a reader scoped to one parent and
granted summary access. Extend the [existing Verify budget case](../../../../crates/wyrd/wyrd-server/wyrd-ui/tests/board.integration.test.ts#L2880)
for Status and Verdict open together. Observe one shared values request,
three overlapping warm requests with facets open and two with them closed.
Keep its paging, sorting, regrouping, opening and closing checks.
In the same filtered Chromium run, open a running filter in Query, execute,
edit, rerun and download. Compare exact IDs against a stable authorized
population and actual CSV headers and cells against the executed result.
Include a hidden execution. Reuse 007's query counts and scan plans.

### 5. Deliver the scheduled verdict independently of publication

[The selected schedule case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/admission.rs#L286)
already proves cursor movement, frozen membership and publication.
Complete the path from that settlement to the [existing Operator journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_operator_delivery.rs#L773).
Use its local receivers to show that a failed destination cannot change
the judgment, repeat the occurrence or block a sibling. Distinguish live
completion from SQL visibility by observing the published result ID.
Reuse the existing retry and provider cases. Do not add another scheduler
suite or require external notification credentials.

### Order and verification scope

Land 1 first. Reviews, grants and scheduled delivery then depend only on
landed owners. The Verify browser PR follows grants. Coordinate shared
server fixtures and the browser case registry in merge order. Each PR
keeps its own setup and assertions together. Do not schedule a separate
test-only integration PR.

Use the named cases above as the starting set. Select browser cases with
`WYRD_UI_BOARD_FILTER` through `mise run test:board:ui` and check that
each intended case ran. Extend an existing case only where it would let
the stated failure pass. Keep required gates and count equivalent CI
evidence once. After repair, repeat only invalidated evidence, including
affected sibling paths. A failing aggregate is evidence to triage by case,
never a reason to replay all families.

Exclude the proposed general Oracle rewrite and unrelated timing changes.
A reproduced ordering failure belongs in a separate Oracle fix with the
failing ordered query over live and published rows before its dependent
consumer lands. No speculative optimizer work is part of this change.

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

[001](../tasks/TASK-001-hosted-restart.md) established this result in
isolation. Reuse its trigger on the installed server. A writer-only rollout would leave readers interpreting the wrong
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
   each new source to its first consuming attempt. Prove concurrent producers
   can fit independently and an over-limit effect cannot start. Reuse Vala's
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

After the five consumers land, switch the installed format once. The
migration renames a relation that serving callers still query. A writer
switch alone leaves readers interpreting a different record. Keep those
changes atomic. Any missing consumer behavior lands separately first.

Use the [ordinary leased migration](../../../../architecture/operations/deployment-and-release.md#verification-queue-installation)
to rename `wyrd.verifier_executions` in place to `wyrd.verification_queue`.
Switch every caller, including approvals, PRs, Drift baselines, target,
dispatch and workspace deletion. Activate the two [Bifrost registrations](../../../../architecture/bifrost-design.md#L496-L557),
grants, outbox, runtime, queue-only hosting, scheduler, worker, publisher,
Oracle and dependent readers together. Remove the [serving-only inventory](../tasks/TASK-007-discovery.md#serving-only-uses-left-for-008),
cumulative recovery, separate result retries and isolated switches.
Update saved SQL, grant guidance, examples and generated surfaces with
their consumers. Preserve independent stores. No populated-store upgrade,
implicit reset, compatibility reader, dual writes or import.

**Minimum integrated evidence.** Use the following to close installation
and wiring gaps. Keep [required journeys](../../../../TESTING.md#which-lane-do-i-run)
on the integrated candidate. Do not repeat the owner matrices locally.

| Boundary | Evidence that must survive the switch |
|---|---|
| Fresh install | Use `test:sql` to prove the normal empty-store sequence twice, one application with unchanged checksums, schema and RLS rejection, invalid pairs, grants, isolation, lease, cancellation, completion and index checks across two tenants. Inspect startup and actual registrations. |
| Execution and recovery | Run 001's lost-worker trigger through normal startup. Compare direct and queued judgments, citations and ordered detail in [the existing route journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L3562). Exercise direct and worker targets. Retain the existing hosted compaction, artifact and deferred-evidence cases covering authority loss, missing SYSTEM, publication and exact File identity. |
| Consumers | Confirm the five paths above through ordinary wiring. Keep Home finish and Verify admission windows, Drift pruning, exact result identity and retained queue rows. Reuse unchanged takeover, held publication, receipt, duplicate and corrupt-history proof from 001–007. |
| Shipped surfaces | Match actual HTTP, CLI, MCP, Rust, Python and TypeScript cases to success, refusal and denial, including timeout, cancellation, pending detail and feedback where supported. Use selected CI first and run uncovered cases only. Keep docs, generation, dependency, tenancy, formatting and lint checks. |

For the stopped candidate's failures, require the existing Rust and Python
grouped refund journeys to return all four IDs after publication with
dispatch only on verdict changes. Confirm Rust's scoped predicate denial
and direct refinement without queue state. The Python scheduled example
must read passing and failing windows. A catalog outage cannot establish
either verdict. The review-link failure belongs to PR 2. Results from
the stopped worktree alone cannot accept a newly composed candidate.

Keep settled rows, including published rows. [Retirement](../../../initiatives/verification-engine/design.md#integration-activation-and-release)
owns deletion, retained retry proof and rebuild closeout. Throughput work,
release and deployment remain separate. Hosted performance is unmeasured
until the [agreed comparisons](../../../initiatives/verification-engine/design.md#required-benchmarks)
are explicitly requested.
