---
id: SPEC-verification-engine-closeout
revision: 1
status: approved
---

# Close out the verification engine rebuild

Approve the corrections and the evidence needed to accept
[changes 1–4](../../initiatives/verification-engine/roadmap.md#delivery-order)
together. A caller can tell when a submission is safe to rely on, recover
its execution ID after a lost reply and inspect the same winning result
after restart and queue cleanup.

The [finalized design](design/notes.md) identifies three defects. Python
rejects valid status keys during type checking, the guides and diagram
promise a response too early, and a journey mistakes a history revision
for an execution attempt. This packet is separate from the
[October closeout](../../completed/2026/verification-closeout.md).

## What changes

**REQ-001 · Python status matches the wire.** Python callers of `status()`
and `status_typed()` can use `result_id` and `verifier_card_uid` as
optional string keys in the [authored ExecutionState](../../../sdks/wyrd-sdk-python/python/wyrd/verify/__init__.pyi).
Both may be absent. When present, they identify the verified selected
result and the authorized Verifier Card respectively, as defined by the
[wire type](../../../crates/wyrd-spec/src/verification/execution.rs#L393-L405).
Completion alone does not imply a visible result.

[`mise run py:typecheck`](../../../mise.toml#L1700-L1704) must pass with the
[group journey](../../../sdks/wyrd-sdk-python/tests/integration/test_verify_in_real_time.py#L619-L639)
still reading real IDs and comparing them with published rows. Check both
keys against known authorized values for the same execution. Accept a
missing result ID before visibility and a missing Verifier UID when
withheld. Preserve existing access denials.
No generated edits, new fields on the wire or SDK-side reconstruction.

**REQ-002 · Explain when the server has accepted work.** Readers of the
[overview](../../../docs/src/content/docs/understand/how-verification-works.mdx),
[production guide](../../../docs/src/content/docs/build-and-verify/verify/act-on-verdicts-in-production.mdx)
and [sequence diagram](../../../docs/src/lib/diagrams/verification.ts)
must get the same [admission guarantee](../../../architecture/wyrd-design.md#L2562-L2591).
For a new runnable `submit`, the server stages the input, Scribe acknowledges
every frame, then the queue commits admission selecting revision zero.
Only then can HTTP 202 return the execution ID. A caller who loses the
reply can retry identical content under the same key while active and
for five minutes after settlement. Direct `verify` returns a verdict
without waiting for durable recording.

Check the rendered prose, diagram playback and text alternative against
that order. The [runtime overview](../../../crates/wyrd/wyrd-server-verification/src/runtime.rs)
must distinguish the live PostgreSQL job from the history and published
status Bifrost retains after removal.

**REQ-003 · A storage stall preserves decisions, leases and claim slots.**
Repair the [hosted journey](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/settlement.rs#L122-L173)
only. A history write may contain just the start of an Assert. Its
settlement and verdict can reach a later revision on the same attempt.
Name the journey for what it proves and keep the real worker, two claim
slots and two held history writes.

- While both writes are blocked, each held job stays running at its original
  revision-zero pointer, including the digest. Each lease renews under the
  same token past its initial expiry on the PostgreSQL clock. Confirm
  the third job is already due and stays pending with zero attempts.
- Immediately before releasing either hold, after those checks, record a
  cutoff on the worker process clock. Both held terminal decisions must
  have `ended_at` strictly before that cutoff. This works because the
  [graph returns](../../../crates/vala/vala-verify/src/claim.rs#L653-L685)
  before the worker [timestamps the decision](../../../crates/vala/vala-verify/src/state.rs#L593-L608)
  on that same clock. Arrival at a write alone cannot show that the
  graph finished. The third job has no such cutoff.
- After release all three jobs must complete on attempt one. Reconstruct
  each history from the queue-selected revision and digest. Require one
  settled `answer-is-one` invocation, a passing terminal verdict and the
  same result ID as the completed row. Report the execution and pointer
  on failure. Keep the existing [one-minute bound](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L72)
  per hold arrival and completion wait. Neither a revision count nor a
  longer wait establishes correctness.

**REQ-004 · Compute returns at graph exit.** The two occupied claim slots
cannot show whether compute is free. Retain the [one-permit engine check](../../../crates/vala/vala-verify/src/engine/tests/worker/recovery.rs#L841-L865)
and [hosted check](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_deferred_evidence.rs#L910-L1014)
that expose compute held through settlement. Keep the
[lost-reply check](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/settlement.rs#L318-L363)
that exposes a second settlement. Investigate any behavioral failure
against the [settlement contract](../../../architecture/wyrd-design.md#verification-progress-and-settlement).

## What establishes closeout

**REQ-005 · Account for superseded paths.** Trace the live entry points,
workers, writers and readers against the [ownership rules](../../initiatives/verification-engine/design.md#who-makes-each-decision).
Record where direct and queued calls reach one Vala engine, where the
queue selects one history and where retained readers find the winner.
An active cumulative snapshot reader, dual write to the old format,
independent result retry or dependency on a deleted job blocks acceptance.
Distinguish legitimate lifecycle publication retries, in-memory progress
callbacks, applied migrations and pre-migration refusal fixtures. Preserve
them. Record any divergence with its owner.

**REQ-006 · Verify execution identity through recovery and retirement.**
Combine the [merged evidence](../../completed/2026/verification-retirement.md#acceptance-evidence)
with integrated checks at these boundaries. Existing journeys can cover
different boundaries. Within each, follow the original execution ID and,
once selected, its result ID across the transition. A passing verdict
alone could belong to a different execution.

| Boundary | Required observation |
|---|---|
| [Installation](../../../architecture/operations/deployment-and-release.md#verification-queue-installation) | A fresh installation serves the current schema. Rerunning migrations leaves the ledger unchanged. Unsupported populated state still fails closed. |
| [Direct calls](../../initiatives/verification-engine/design.md#shared-recovery-guarantees) | Direct execution can reply while recording is blocked and refuses exhausted capacity before effects. |
| [Queued admission](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_queued_admission.rs#L105-L180) | Outstanding input acknowledgements prevent activation. A blocked admission commit prevents 202. Acknowledgement alone cannot make work runnable. |
| [Manual retries](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/admission.rs#L515-L592) | A matching retry recovers the original ID both while active and after settlement within the five-minute window. Conflicting content returns 409 without creating another execution. Reuse after expiry starts a new execution. |
| [Restart and settlement](../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery) | A replacement worker resumes only the selected chain. Missing history or a sibling with the wrong digest cannot authorize effects. Selected work is never repeated. Cancellation that wins suppresses the losing success and its dispatch. |
| [Retirement](../../initiatives/verification-engine/design.md#integration-activation-and-release) and [access](../../../architecture/wyrd-security-posture.md#L321-L334) | Missing publication proof keeps the job. After proven removal, authorized status and [public SQL](../../../architecture/bifrost-design.md#L2660-L2684) agree on execution, result and verdict. Denied callers see no protected data and no reader sees an unselected branch. |

**REQ-007 · Record complete affected journeys on one revision of `main`.**
Run the [agreed coverage](design/notes.md#journey-coverage) once on the
integrated candidate with normal server, PostgreSQL and client fixtures.
Include negative cases and the focused migration, compute, typing and
[documentation checks](../../../docs/AGENTS.md#done-when).

- Run the complete non-ignored server target with
  `mise run dev:journey -- server_verification`. The two live credentialed
  Operator smokes stay in the release lane.
- In **each** Rust, Python and TypeScript SDK, cover real-time verification,
  durable work, deferred evidence, capacity, Verifier building blocks,
  orchestration, hosted Agent tools and scheduled drift with Operator alerts.
- Include pull-request admission, recovery and delivery in `server_registry`,
  CLI evidence and approvals, MCP verification and the Board journeys for
  execution details, Verify, scoped reviews and Query export. These paths
  submit work or consume its decisions outside the server target.

Record the pinned revision, commands, selections, actual results and
exceptions together. Count equivalent integrated runs once under
[TESTING.md](../../../TESTING.md#which-lane-do-i-run). Earlier proof can
cover unchanged checks. It cannot replace an affected journey on the
integrated candidate. Recheck changed or missing coverage. Empty,
skipped or ambiguous selections earn no credit. Resolve verification
failures and report unrelated failures separately. The prior retirement
exception does not carry forward.

## Scope and activation

Each correction can take effect when merged. Throughout delivery preserve
the existing APIs, authorization, storage formats, runtime behavior and
[read and wait budgets](../../initiatives/verification-engine/design.md#read-and-wait-budgets).
No page or endpoint changes. Added production cost per invocation or page
is zero HTTP requests, PostgreSQL or Bifrost statements and sequential
waves. There is no migration, runtime switch or change to production batching.
If the checks expose a runtime defect, keep closeout open and report it
for repair. A change to the agreed behavior requires renewed approval.

Closeout requires all seven obligations. It excludes the repository-wide
`mise run gate` and unrelated SDK stories. CI and release requirements
remain in force. Mark missing build and performance evidence unverified.
Benchmarking, optimization, release and deployment are separate decisions.
