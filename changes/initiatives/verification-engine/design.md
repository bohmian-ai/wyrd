# A verification engine that can run and recover without the server

Status: finalized

A developer should be able to run a Verifier, stop after a recorded model
answer, discard the engine and resume in a fresh process with only a claim,
recorded bytes and supplied resources. The same Rust engine must run behind
Wyrd's existing routes. A caller gets the same ordered checks, evidence and
result identity without paying for a selected model answer twice.

The [roadmap](roadmap.md) separates the rebuild into four changes. A fifth
change improves direct throughput after the hosted switch. The [interactive
diagram](architecture.html) shows the target architecture, direct and queued
flows, recovery and Agent execution. This initiative records shared decisions
for new change packets. Implementation and measured gains remain to be proven.

## Why split the work

Today [Vala walks the graph](../../../crates/vala/vala-verify/src/blocks/engine.rs).
The host [admits direct calls](../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L708),
[drives attempts](../../../crates/wyrd/wyrd-server-verification/src/runner.rs)
and [writes cumulative checkpoints and loads the latest readable state](../../../crates/wyrd/wyrd-server-verification/src/state.rs#L498).
Even a retry change brings in the host. A replacement worker can see an
older checkpoint and repeat work. [ExecutionSelection](../../../crates/wyrd/wyrd-server-analytics/src/query/executions.rs#L145)
also uses checkpoint JSON to decide which result won.

Separate the engine and prove recovery before changing production storage. Switching only the writer would
strand workers and readers. Keep the production switch together and defer
removing eligible queue rows until retained reads can replace them.

## Who makes each decision

The server resolves the authenticated tenant, checks current permissions,
pins the target and supplies shared resources once. It hosts routes, role
supervision, cancellation, pools, Python, workspaces, gateway and storage
access. Its adapters perform authorized IO and enforce transaction fences.
The [execution contract](../../../architecture/wyrd-design.md#verifier)
puts verification decisions in Vala.

| Owner | Responsibility |
|---|---|
| `vala-verify` | The only engine entry point. Compose executors, drive both modes and decide admission order, retries, recovery, settlement and publication. Define `ExecutionResources`, `VerificationRecording` and `VerificationQueue` for the host and in-memory implementations. |
| `vala-verify-eval` | Walk one graph, apply budgets and checks, derive readiness and return ordered judgments. |
| `vala-verify-history` | Encode facts and validate, fold and project exactly the selected history. Recovery and inspection share this decoder. |
| `vala-verify-agent` | Bind declared tools and evidence, interpret answers and resume selected turns using Skald's prompt, model, tool and compaction primitives. |

The split host calls only `VerificationEngine` to execute work.
`wyrd-server` composes the infrastructure. `wyrd-server-verification` binds
the routes and implements the following Vala contracts. In-memory resources
implement the same contracts. Change both implementations with the owner.

| Vala interface | What the host supplies |
|---|---|
| `ExecutionResources` | Tenant-scoped pins, permission checks, deadline and cancellation, capacity and memory charges, Cards, Files, traces, workspaces, Python pools, governed gateway and tool access, and typed drift reports from `vala-drift`. |
| `VerificationRecording` | Nonblocking direct reservation and transfer, acknowledged queued appends with stable identities, authorized history reads and lifecycle publication. |
| `VerificationQueue` | Batched admission, claim, renewal and release, conditional selection, ownership reconciliation, settlement, pending pages and version-checked clears. |

Construct one process handle. `execute` returns a direct judgment and
`submit` returns committed admission or the existing replay, refusal or
conflict. Server roles start `run_worker` and, after storage activation,
`publish_pending` independently. Each execution has isolated authority,
state and spend. The host cannot supply a precomputed judgment or trusted
decoded state.

Vala chooses executors and logical retries. Existing writers retry identical
transport operations within their limits. Adapters enforce authority and report
typed denial, pressure, permanent failure, lost ownership or uncertain IO.
Never convert these into a judgment. Keep failures local to the execution.
The server manages resource lifetimes and shutdown. It never constructs
an Agent executor. Skald drives model turns, tool invocation and compaction.
Vala binds the declared capabilities, interprets responses and distinguishes
turns from graph attempts. Initialize Agent resources only for Agent work.
A model-only check needs no Python worker. Check required tools before
model spend. At use, check [accepted authority](../../../architecture/wyrd-security-posture.md#L165-L187)
and [current source availability](../../../architecture/wyrd-security-posture.md#L997-L1009).
Audit asynchronously.

Keep one Vala dispatcher for Python, extraction, Agent, Drift and
publication. The host executes authorized operations. Evaluation owns
`ActionExecutor`, `CheckExecutor`, `Checkpoints`, native assertions,
citation validation, trace interpretation, tool accounting and final judgment.
Lifecycle updates checkpoints synchronously in memory for queued work.
The Agent crate owns provider media and verdict conversion. Reuse Skald's
`WyrdGatewayCaller` implemented by the host and `SessionMemory` implemented
by Vala for queued turns. Keep Arrow samples and scoring inside `vala-drift`.

Agent depends on evaluation and Skald. Evaluation and history build
independently of each other and provider runtimes. Keep wire types in `wyrd-spec`. No verification crate
imports a server or persistence implementation. Check normal dependencies
apart from test feature unification.

Use static dispatch, concrete futures and borrowed inputs. Compare optimized
calls with their concrete equivalents. Require zero added allocations,
copies, serialization passes, virtual dispatches, tasks, messages, locks
or waits from the boundary. Check enclosing future size. Reuse shared pools,
schemas and bounded lanes. Never hold a lock across an await. Stop new work
on cancellation and charge outstanding work until it drains.

## One graph, two execution modes

The following flows describe the hosted system after storage activation.
During extraction keep the existing checkpoint protocol. Exercise the new
protocol through the same engine in isolation until the cutover.

**Direct.** Resolve the target from process caches. Share one read-through
on a miss. A warm call evaluates entirely in memory apart from the effects
the plan requires. Request one reservation before effects. The host reserves
the input and result outbox items together without waiting. If the item or
byte allowance is exhausted, return `VerificationStagingFull` immediately
without partial staging. Backlog alone never
blocks execution. Transfer once without a second capacity check or release
the reservation on exit. Stage the input, detail and summary
asynchronously with retries and loss accounting. Return without waiting for
durability or visibility. Each request has a fresh identity. Disconnect
stops new work. No queue, checkpoint or resume path exists for direct calls.
See [direct admission and settlement](../../../architecture/wyrd-design.md#verification-progress-and-settlement).

**Queued admission.** Reserve queue capacity and then recording capacity.
Release both on failure before staging. Hand off one charged input with its
reserved continuation through the existing outbox. Once staged, the handoff
survives listener disconnect. Scribe acknowledges custody of the exact input.
The batched request writer then commits activation with revision zero and the
input digest. Only that commit permits `202`. A lost reply is safe to retry
under the same tenant, subject, actor and key. Matching content returns the
original ID. Changed content returns the existing conflict without disturbing
the original. Advance the expected schedule cursor or consume the selected
group generation atomically with activation. Preserve concurrent activity.
A PR reservation, refusal or pre-activation cancellation can lack input.
Keep its identity and reason. Activation rechecks frozen membership and
serializes with cancellation, supersession and refusal. Late acknowledgements
cannot make a loser runnable.

**Progress.** The claim returns the selected revision and digest, lease
token, admission coordinates and time remaining from PostgreSQL
`created_at` plus the original timeout. Never replenish time on reclaim.
Freeze one batch per execution and coalesce independent new facts in memory.
After Scribe acknowledges every frame, advance one revision in a grouped
update matching tenant, execution, running status, token, unexpired lease at
statement time and the exact previous pair. Submit ready rows without waiting
for a full group. A stale owner cannot block healthy rows. Never hold database
locks across storage IO.

Retry an uncertain append with identical bytes and identity. Reconcile
uncertain commits against ownership and the selected pair before continuing.
The expected successor proves selection. Retry only from the same authorized
predecessor. Stop on divergence or lease loss. External calls made before
selection can repeat and incur spend. Select required facts before retry,
deferral, parking or settlement. Preserve approval wake checks and File
and evidence barriers.

**Settlement.** Release compute at graph exit. Renew the claim through
terminal selection and fenced settlement. Restore a selected terminal choice
before checking expiry or attempt exhaustion. Reconstruct it without
rejudgment or a separate result delivery step. Cancellation or revocation
can commit immediately without Scribe, freeze the pointer and suppress both
a losing success and its Operator dispatch. Preserve missing-SYSTEM errors,
group verdicts, PR extraction and independent dispatch status.

**Publication.** Admission and actual status changes increment the lifecycle
version and set publication pending in the same transaction. Progress and
renewals leave it unchanged. Publish the latest version in bounded background
pages. Intermediate versions can coalesce. Clear only the acknowledged
version. A lost receipt retries publication without rerunning the graph.
A delayed acknowledgement cannot clear newer work.

## Recovery and storage contract

The two [Bifrost tables](../../../architecture/bifrost-design.md#L496-L551)
share the immutable UTC admission day fixed before staging, using reservation
time for no-input cases. Keep ingest and finish times distinct.

- Private `execution_history` contains pinned inputs, incremental facts,
  outcomes and independent GitHub delivery records. Cluster within tenant
  by execution and sequence. Keep approvals, evidence and File bytes with
  their existing owners.
- `executions` contains narrow lifecycle facts clustered within tenant by
  admission and execution. Select by tenant, execution and lifecycle version.
  Carry parent, origin, input identity, correlation and times. Only terminal
  versions can publish a progress pointer. Only the winning result carries
  a verdict, result ID and result timing. Collapse exact duplicates and
  reject conflicting identities. Arrival order never decides a winner.

Use versioned, length-delimited canonical bytes and domain-separated SHA-256.
Give the pinned input its own domain. Bind each candidate to tenant, execution,
revision, predecessor, input root, count and ordered typed contents. Derive
transport identity from the scoped candidate. Verify full digests, frame
ordinals and sequence. Never put lease secrets in history.

**Replay.** Stream backwards from the committed pair. Discard siblings and
duplicate frames. Verify the complete chain through the input before effects,
then fold forward once. A visible prefix through 7 or another revision 8
cannot satisfy a claim for a specific 8. A missing tail or unsupported version
defers under the original deadline without another graph attempt, even on the
last claim. Report `execution_state_unavailable` or
`execution_state_incompatible` respectively. Discard partial reads on resource
pressure. Require successful query completion and clean end of stream.
On a complete grouped read isolate bad chains from healthy peers.
Confirmed corruption blocks dispatch until the original chain is
recovered. Preserve evidence and cancellation in every case.

| Restore from recorded facts | Derive or reuse |
|---|---|
| Immutable plan and authority pins, routing, frozen fanout, speculative disposition, attempt occurrences, releases, spend and settlements | Rebuild readiness and budgets. Enforce the accepted ceiling and live source checks. Never repeat selected work. |
| Waits and clearances, approval and evidence IDs, ordered Agent turns and compaction replacements | Resolve decisions with their owners. Resume the selected continuation. |
| Tool call ID, argument digest, publication order, producer, manifest, exact private File association, lineage and byte charge | Reuse the receipt. Reject changed arguments and same-digest File substitutes. |
| Result identity, times, verdict, ordered settlement references and final-only fields, including skipped items, captured outputs and added citations | Reproduce the original detail, provenance, nulls and omissions without applying current judgment rules. Preserve a sanitized disposition for a terminal outcome without a result. |

## What callers can observe

Preserve the [existing surfaces](../../../architecture/wyrd-design.md#L2470-L2600)
for HTTP, CLI, MCP and the Rust, Python and TypeScript SDKs. Keep compact
results, detail, wait, cancellation, latest binding, approvals, feedback,
reports, Operator status and evidence contracts. No new API or UI redesign.

**Dedicated reads.** Resolve the live pointer, falling back to the published
terminal selection after retirement. Use fixed tenant-scoped SYSTEM reads
only after [current parent and sensitive-content checks](../../../architecture/wyrd-security-posture.md#L317-L341).
A surviving grant on a proven retained parent works after Card deletion.
Hide unprovable parents and other tenants. Keep File associations exact and
cursors bound to tenant, execution, listing and insertion cut.

**Public SQL.** Enforce [independent source grants](../../../architecture/bifrost-design.md#L2660-L2684)
on every tier before expressions, joins, aggregation, filtering or paging.
Expose no candidate records, live queue joins or caller expressions under
SYSTEM. An output grant requires no intermediate grant. Preserve approval
and evidence grants separately.

| Logical projection | Availability |
|---|---|
| `execution_inputs` | Direct input on delivery. Queued input only once published activation identifies the exact root. |
| `execution_events` | Authorized events and delivery records. Queued progress awaits published terminal selection and validated history. |
| `execution_outputs` | Direct detail on delivery even if discovery lags. Queued detail only for the published winner. |
| `results` | Narrow winning summary. A cancelled execution has no verdict. |

**Analytics.** Replace checkpoint JSON selection with the same published
winner across reads, fixtures, documented SQL and query workloads. Verify
search, summary and facets use inputs recorded in `[from, to)`, retaining
unfinished rows and later completions. Home uses finish time in that window,
including earlier admissions. Drift compares the requested execution with
up to 30 strictly preceding executions for that binding across ties.
Inspection preserves repeated and missing group slots.

**Groups and GitHub.** Supplied inputs remain cumulatively eligible even
after refusal. Input and winning summary acknowledgements schedule activity.
Under the scheduling lock use one bounded source read. Select visible facts
by first ingest before the exclusive due-time cutoff, breaking result ties
by ID. Publication lag can move a queued result past the cutoff. Never
backdate it. Preserve pending work and the five-minute refusal rule for
incomplete detail. Keep the existing notification crash window. Record
GitHub delivery independently of graph progress. Distinguish normal delivery
from cancellation at the same pointer, using reservation identity without
input. Recheck access and generation, preserve report references and resume
only missing deliveries.

## Read and wait budgets

One HTTP request per invocation or page. Internal operations add none.
These are ceilings for changed reads. Count existing authority, target,
selector, approval, File, dispatch and later lease operations separately.

| Operation | PostgreSQL statements | Bifrost statements | Sequential waves |
|---|---:|---:|---:|
| Warm direct coordination and recovery | 0 | 0 | 0 |
| First claim including input only, or reclaim including history | 1 | 1 | 2 |
| Discovery page or published terminal detail | 0 | 1 | 1 |
| Live progress, publication or detail | 1 | 1 | 2 |
| Reconcile uncertain selection per group | 1 | 0 | 1 |
| Pending publication page | 1 | 1 | 2 |

With an established session, opening Verify with both default facets uses
three parallel HTTP requests and at most five Bifrost statements. Closed
facets use two requests and at most three statements. Paging, sorting,
regrouping or opening one uncached facet costs one request and one statement.
Closing a facet costs none. Keep label resolution batched and warm catalog
reads at zero. A cold session adds one earlier request.

Use existing `StatementCapture` checks at 1 and 50 items and seeded EXPLAIN
plans for changed reads. Confirm pruning, indexes and selected rows without
per-row lookups, unnecessary sorts or full scans. Account for finish windows
that cross admission buckets. Match every added or moved PostgreSQL, Scribe,
object storage and Vault wait to its owning contract.

## Integration, activation and release

**Integration.** In a separate preparation worktree combine the remediated
`spike/platform-console` revision with the latest committed `wyrd-vortex`.
Record both revisions and the resolved tree. Check the locked dependency
graph, benchmark features and storage registrations on that combination.
Deliver prerequisites through their owners. For `verification-runtime`,
use short-lived PRs from and to the combined `verification-engine` branch.
Confirm each dependency there before relying on it. Keep unrelated UI
work out of verification PRs. Integrate into `main` separately and confirm
the accepted result there before retirement. Later changes follow the
[standard delivery sequence](../../spec-driven-development.md#delivery-sequence).

**Activation.** First use the extracted engine with the existing storage
protocol. Exercise the new history protocol through the same engine with
in-memory resources. Prepare real adapters and consumer queries against
isolated fixtures before enabling the layout. Keep each intermediate
revision usable with one active production path.

The invariant is that every activated execution has exactly one authoritative
continuation and every observer agrees on the winner. The [single forward
migration](../../../architecture/operations/deployment-and-release.md#verification-queue-installation),
queue callers, physical registrations, active writers and dependent readers
must agree at activation. Move reusable behavior ahead of that switch.
Only inseparable wiring belongs in the final cutover PR. No production
toggle, dual writes, compatibility readers, historical import or implicit
reset. Use fresh stores. Keep settled rows until publication and all retry,
dispatch, group, schedule, binding, approval and PR dependencies are safe.

**Queue installation.** The storage spec must explicitly authorize one
`wyrd-sql` migration, `verification_progress`. First rename
`wyrd.verifier_executions` in place to `wyrd.verification_queue`. Add
`accepted_revision` (nonnegative bigint), `accepted_digest` (32 bytes),
immutable `admission_at`, monotonic `lifecycle_version`, `publication_pending`
and tenant-first partial index `verification_queue_publication_pending`.
Require both pointer fields for activated rows and neither without input.
Preserve forced RLS, grants, indexes, the cancellation trigger and
`wyrd.notify_verifier_execution_cancelled`. Update `wyrd.renew_verifier_leases`,
`wyrd.complete_verifier_executions` and callers together. Keep only
coordination metadata in PostgreSQL. Never edit an applied migration.

**Retirement.** In bounded tenant pages verify the matching terminal
publication outside the transaction. Recheck version, pending flag, lease
and dependencies under lock before deletion. Keep the row whenever proof
is missing, including when an identity lookup still relies on it. Preserve indefinite keyed retries and conflict detection,
schedule occurrences, group selection digests and previous verdicts,
PR generations, frozen members, review keys and delivery outcomes. Recheck
latest binding, approvals and dispatch. A fresh unkeyed manual submission gets a new identity.
Keep evidence, receipt and WAL handoff protections at their existing owners.
Show eligible rows drain across successive cohorts. Report remaining pins
by reason and age, unused bytes, receipts and reclaimable WAL.

**Release.** Integrating slices does not authorize deployment. Qualify
one fresh installation through migration rerun with unchanged checksums
and schema, direct execution, queued restart after selection, settlement,
retirement and authorized readback. Reuse merged evidence and require the
measurements below before accepting the rebuild.

## Evidence and cost

Follow the [recovery limits](../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery).
Count root, terminal, encoded headers and framing within 32 MiB and 50,000
logical events per queued execution. Reserve 64 KiB and one event within
those limits for terminal closure. Before each effect charge selected,
frozen and pending facts once, plus its largest possible addition including
final-only data, plus the reserve. Reference large immutable Files. Refuse
an impossible plan before activation. On permanent exhaustion stop effects
and select a bounded failure. Temporary pressure defers work. Charge actual
buffers, decoder and directory to shared memory through drain.

Measure selected bytes at increasing depths with separate and coalesced
flushes. A large early value followed by small updates must grow only by
new facts and framing. Track peak live memory, fixed queue metadata, scan
and sort costs, WAL and unused writes separately. Physical duplicates and
losing writes can exceed the logical cap and persist indefinitely. They
must never change the selected result. No Forge changes, physical cleanup
prerequisite or new coordination table.

Use existing [route](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs),
[runtime](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs)
and [search](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verify_search.rs)
journeys for their real boundaries. Preserve each affected surface's
positive and negative cases. Check pure replay once in Vala. With real
PostgreSQL and Scribe, exercise both takeover orders, stale and valid
claims together, and lost replies at append, selection, settlement and
publication. Compare exact identities, effects, budgets and outputs across
restart. Pause workers independently of publication when checking reads.
Reuse those observations for each affected caller.

## Throughput opportunities

The December 6 `verification-gateway-throughput` plan called the canonical
`direct-verify-c64` case **fanout**. Each verification runs one Assert and
two independent Agents, four governed model exchanges and two `code.run`
operations. Its 16 vCPU / 32 GiB goal was 15,000–25,000 completions/s
with server overhead p99 below 0.5 ms. At r3000 it targeted full server
p99 at most 1 ms, Rust and TypeScript round trips at most 1.5 ms and
Python below 2 ms. These historical goals provide context only.

**Change 5 — `verification-throughput`.** A caller should
complete more direct verifications per second or see lower tail latency
under the same load, with the same judgments, evidence and resource limits.
The rebuild must already meet its own performance requirements. Fix any
regression in the change that caused it. Keep replay cost, write batching
and queue cleanup with their respective changes.

Use the storage change's hosted sweep to identify where time goes after
activation. The new recording path can change both CPU cost and contention.
Starting earlier risks optimizing a path about to be replaced. Retirement
and throughput can proceed independently once the hosted path works.

Select the smallest improvement supported by that evidence. Confirm it
on the workload that exercises it, then use a clean VALID verification
sweep and matching history to check the [per-case limits](#required-benchmarks).
Report completed work, server overhead and client p99 separately. A faster
check that skips a model turn, loses evidence or defers work into a growing
backlog fails. Treat these as candidates, with no assumed speedup.

1. **Remove repeated work first.** [The engine](../../../crates/vala/vala-verify/src/blocks/engine.rs#L876)
   [rebuilds graph dependencies](../../../crates/wyrd-spec/src/card/verifier/validate.rs#L159-L173)
   on every run. Prepare the immutable plan once per pinned Verifier version
   and share it across both modes under existing cache limits and invalidation.
   Keep attempts, readiness and authority per execution. Measure this on a
   graph with dependent steps. Reuse [built-in tool descriptions](../../../crates/wyrd/wyrd-server-verification/src/hosted/tools.rs#L282-L293)
   while keeping the registry, grants and invocation handles scoped.
2. **Avoid unnecessary JSON expansion.** [Hosted citation validation](../../../crates/wyrd/wyrd-server-verification/src/hosted/evidence.rs#L303-L326)
   enumerates locations and formats lines even for a simple JSON pointer.
   Resolve unquoted pointers directly against the authorized, pinned JSON
   where equivalent. Preserve [quote, location and precision checks](../../../architecture/wyrd-design.md#L2208-L2236),
   including null versus missing and rejected citations. Keep the existing
   index for documents.
3. **Measure independent Agent checks.** The [scheduler](../../../crates/vala/vala-verify/src/walk.rs#L138-L161)
   already overlaps waits on one task. Separate tasks can help when CPU work
   delays ready siblings. Require evidence of that delay before introducing
   scheduling overhead. Preserve cancellation, panic handling, trace context,
   bounded concurrency, settlement order and draining of outstanding work.

**Related owners.** A narrow fix outside Vala belongs in this change
when the same direct workload demonstrates the gain and the owner's
contract stays intact. Skald [clones the model request](../../../crates/skald/skald-agent/src/loop_runtime.rs#L488-L523)
for hooks including the [read-only stop check](../../../crates/vala/vala-verify/src/blocks/tools.rs#L648-L658).
The server [encodes the request](../../../crates/wyrd/wyrd-server-verification/src/gateway_caller.rs#L306-L367)
before Gateway [rewrites the model field](../../../crates/wyrd/wyrd-gateway/src/request.rs#L214-L230).
Preserve mutable hook behavior and governed dispatch. Independent SDK
serialization, shared runtime scheduling, Gateway settlement and large
payload capture changes need their own acceptance decisions. Keep those
outside this roadmap unless a specific dependency emerges.

**Excluded worker changes.** The December plan considered inlining
up to 64 KiB of read-only inputs, lazy workspace creation and combining
terminal execution with confirmed worker reset. The [current contract](../../../architecture/wyrd-design.md#L3053-L3073)
requires scratch charging and streaming inputs to disk. Inline custody
needs explicit authority approval and worker protocol support. Preserve
subprocess isolation, multi-turn workspace state and confirmed cleanup.
The [worker freshness scan](../../../crates/wyrd/wyrd-server-verification/src/hosted/sandbox.rs#L867-L886)
is another candidate if admission cost grows with pool size. A periodic
sweep alone cannot enforce the 500 ms stale-worker cutoff at checkout.

## Required benchmarks

Benchmark requirements start when behavior changes. For the
`verification-runtime` extraction, verify caller parity, dependency
isolation and the absence of added waits. Inspect one ordinary Cargo
timing report as a build diagnostic. No benchmark build, harness work,
comparative timing study or sweep is required for this extraction.

Benchmark the changed path in the change that introduces it. For
`verification-replay`, recover incremental history through the standalone
engine. Measure time to the next action, bytes
read and peak retained memory as depth and duplicate volume increase.
The hosted L1 sweep still exercises the original storage at that point.
When `verification-storage` activates the new paths, run the full clean
`mise run benchmark:l1:verification` sweep and require VALID results.
At closeout reuse evidence that still covers the integrated behavior.
Preserve the [routine cases](../../../benchmarks/README.md#l1-cases-and-sweeps)
including canonical fanout. Measure single-check and queued execution
where coverage is missing. Reuse [saved records](../../../benchmarks/README.md#history)
for matching workloads, hosts and settings. No new baseline run, checkout
of the old engine or benchmark preparation change is required.

| Workload | Existing reference | What to measure |
|---|---|---|
| Direct single check | Maintainer recalls approximately 75,000 requests/s. The November 12 `benchmark-records` run at `2ce7caec7` used four equality checks. | Completed requests/s with one deterministic Assert. Record concurrency and fixture. |
| Direct r3000 | The November 23 sweep `20261123t035605936z` at `74034459d` recorded client p99 upper bounds of 2.111 ms Rust, 2.091 ms Python and 2.315 ms TypeScript. | Client round-trip p99 per SDK at 3,000 requests/s each. Keep server overhead separate. |
| Direct fanout (canonical c64) | The same sweep measured 8,253.1 requests/s at 64 clients for [one Assert and two independent Agents](../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/workload.rs#L69-L74). | Report completed verifications/s, server overhead and client p99. A separate `foreach` workload is outside this comparison. |
| Queued single-step and multi-step | No matching settlement record found on `benchmark-records`. | Count unique durable settlements with correct identity, verdict and detail. Measure submission through settlement. Exclude retries, submission acknowledgements and drain-only completions from capacity. |

**Runtime acceptance.** Use the newest valid record for the same experiment,
host, fixture, settings and load in `benchmarks/history/` on `benchmark-records`.
Compare unrounded results per case and per SDK. No decrease in completed
throughput and no increase in p99, server CPU per completion including
background work, peak server RSS, refusal fraction or loss. Require at least
5% more unique durable completions/s independently for each comparable
queued capacity case. Fixed offered load cannot prove capacity. Never
offset a regression with another case or with build savings.

Exclude warmup and drain from capacity. Divide completions in measured
windows by total measured seconds. Reconcile offered, refused, completed
and drained work. Verify exact result identity, verdict and reconstructed
detail after drain. Loss, missing work or a growing backlog invalidates
the run. Repeat inconclusive measurements and retain all results. Where
comparable history is absent, report absolute results and explicitly mark
the relative result unverified. Recalled figures and historical targets
cannot establish a gain or a regression.

For retirement measure the affected cleanup and retained reads. Reuse the
hosted sweep where behavior is unchanged. Throughput acceptance requires
a demonstrated gain on the affected direct workload against comparable
hosted results from storage activation or newer matching history, plus the
full clean VALID sweep. Smoke, dirty or profiled runs cannot establish it.

**Build acceptance at rebuild closeout.** Measure 20 alternating warm edits
per class for graph readiness, history decode, provider verdict conversion
and retry or settlement. Record rebuilt units, samples, median and p95.
Match host, toolchain, profile, features, jobs, cache and focused behavior
with saved timings. Require a 25% reduction in the sum of matched class
medians. No matched class or clean server build may slow by more than 5%.
Exclude unmatched cases from relative claims and report their absolute
cost. Verify a host-only edit leaves Vala fresh. An Agent edit may rebuild
lifecycle while evaluation and history stay fresh. Report that cost.
