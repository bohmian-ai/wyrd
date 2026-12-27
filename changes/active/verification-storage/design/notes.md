# Resume hosted verification from the work the queue selected

Status: finalized

[Roadmap change 3](../../../initiatives/verification-engine/roadmap.md#delivery-order)
brings [accepted replay](../../../completed/2026/verification-replay.md)
to a fresh Wyrd installation. After a worker disappears, the caller keeps
the same execution, approvals, spend and result. A replacement can wait
for selected work to become readable. It must never repeat that work or
expose a competing answer. Effects before selection can still repeat.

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

## Where the hosted path stops today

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
   every tier. Keep independent input, event, output and summary grants.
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
- Preserve [consumer semantics](../../../inactive/verification-engine/spec.md#consumers-and-access)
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
  storage waits and memory through drain. No new caller surface.

Keep settled rows, including published rows. [Retirement](../../../initiatives/verification-engine/design.md#integration-activation-and-release)
owns deletion, retained retry proof and rebuild closeout. Throughput work,
release and deployment remain separate. Hosted performance is unmeasured
until the [agreed comparisons](../../../initiatives/verification-engine/design.md#required-benchmarks)
are explicitly requested.
