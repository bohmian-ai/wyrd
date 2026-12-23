# Verification engine ownership and refactor

[Design](notes.md) · [Storage and recovery](notes.md#2-physical-layout) · [Integration handoff](handoff.md)

## The boundary a host implements

The [ownership agreement](notes.md#ownership) applies to direct calls,
queued workers and recovery. The server constructs infrastructure once.
Vala composes the verification engine. Skald executes an Agent only when
Vala selects an Agent block.

A caller submits one exact Verifier and its inputs. The server resolves the
authenticated tenant, checks permission, pins the target and supplies
execution resources. For a direct call the engine returns the evaluated
result. For queued work it returns an accepted identity only after durable
admission. A worker can die and another instance can finish the same work.
Neither the route nor the worker host interprets an invocation record to
choose what to execute.

For example, a queued graph asks a model for an answer and checks it against
evidence. The answer is selected at revision 8. The worker dies before the
check. A new worker reads a claim naming 8 and history through 7. The engine
defers without spending a graph attempt. Once 8 is visible, it restores the
answer and executes the check. If 8 already contained the terminal choice,
it settles that choice without invoking either block. A different candidate
at 8 cannot win by arriving later. The same example must run with in-memory
resources and the production engine, then through the server with real
Scribe and PostgreSQL.

## Crates and dependency direction

Each arrow is a normal Cargo dependency. The host constructs infrastructure. Vala composes executors.
The four packages live in `crates/vala/`. Keep the existing package name
`vala-verify` for the entry point. Add three packages. All four use the
existing wire types from `wyrd-spec`.

```text
wyrd-server ──► wyrd-server-verification
                   ├──► vala-verify ──┬──► vala-verify-history
                   │                  ├──► vala-verify-eval
                   │                  └──► vala-verify-agent ──┬──► vala-verify-eval
                   │                                           └──► Skald
                   └──► vala-drift ──► Arrow   (prepared scoring resources)
```

| Package and types | Owns | Why a separate build |
|---|---|---|
| `vala-verify` · `VerificationEngine`, per-claim `RunState` | Executor construction and dispatch, admission order, execution mode, resource reservations, claim processing, coalescing, recovery, retry, settlement and publication protocol. Implements the evaluator's checkpoint interface. | A lifecycle edit can reuse the evaluator, encoder and all provider implementations. This is the only engine entry point. |
| `vala-verify-eval` · `Evaluator` | Existing graph walk, scopes, readiness, block attempts, budgets, decisions, checks, trace interpretation, assertion operators, citation rules and ordered outcomes. Owns executor contracts and private restored indexes. | A focused graph test needs neither persistence nor a provider runtime. Rename the current per-run graph walker to `Evaluator`. Do not leave a second `VerificationEngine`. |
| `vala-verify-history` · `HistoryBatch`, `SelectedHistory` | Canonical fact encoding, framing, bounds, digest and predecessor validation, deterministic fold, typed projections and terminal reconstruction. Uses data types and synchronous codecs only. | Recovery and authorized inspection share one decoder. Testing the codec never compiles the evaluator. |
| `vala-verify-agent` · `AgentExecutor` | Maps pinned verification inputs, declared tools, evidence and output constraints into a Skald invocation. Converts responses into block outputs and provenance. Skald owns the Agent loop. | A provider edit can rebuild lifecycle. Independent graph and history builds exclude provider runtime code. |

The three lower packages never import `vala-verify`. Evaluation and history
never import one another. The lifecycle package depends directly on all three. A
consumer needing only the codec depends on history directly. Server components that only invoke the engine use its
public input, output and capability types. Expose exact types needed by
those signatures. Update existing callers atomically and remove displaced
paths. Expose infrastructure contracts through `vala-verify` so the server never imports
`vala-verify-agent` or its executor. No compatibility exports, feature
switches, new SDK surface or shared catch-all contracts crate.

No verification package imports server, SQL, Bifrost implementations,
Axum, application state or a runtime constructor. The engine depends on
Skald through its Agent adapter. Keep Skald runtime, provider clients,
Arrow and DataFusion outside normal evaluation and history builds.
[wyrd-spec uses skald-spec](../../../../crates/wyrd-spec/Cargo.toml#L29)
for shared schemas. Keep that data dependency. No duplicate schema types.

Check normal and test graphs separately. The [workspace test policy](../../../../.config/hakari.toml)
requires [workspace-hack](../../../../crates/shared/workspace-hack/Cargo.toml)
which brings Arrow and DataFusion into test builds. Retain that dev
dependency and regenerate with the repository tooling. Count its actual
cost in focused timings. A cold test build can still compile those libraries.
Isolated engine tests must never import `wyrd-testing` or a server fixture.

### Cut the existing dependency edges

- Move [the graph walker and its indexes](../../../../crates/vala/vala-verify/src/blocks/engine.rs#L325)
  with `scope`, `walk`, assertions, JSON path, operators, trace projection
  and graph errors. Move [block call contracts](../../../../crates/vala/vala-verify/src/blocks.rs#L230)
  and `Checkpoints` with them. Checkpoints are in-memory transitions.
  Direct runs install none. Keep `ToolCallsOwner`, call accounting and
  [outstanding host work](../../../../crates/vala/vala-verify/src/blocks/tools.rs#L135)
  here so cancellation, orphan draining and resumed spend work without Skald.
- Split [EvidenceReader](../../../../crates/vala/vala-verify/src/blocks/agent.rs#L100)
  at provider media conversion. Keep validation, pinned selection, admission,
  extra sources and the shared `citation_reasons` logic in evaluation.
  Move `media` and its byte guard to the Agent side. Bind both views to
  one execution-scoped evidence store. Move `verdict_from` and its
  `PreparedSchemas` dependency with [transformation](../../../../crates/vala/vala-verify/src/blocks/transform.rs).
  Agent imports operator semantics from evaluation. No provider type
  crosses back into an evaluator signature.
- Remove the evaluator's [concrete DriftChecks field](../../../../crates/vala/vala-verify/src/blocks/engine.rs#L276).
  Move fitted baselines, sample batches and report selection from the
  [drift adapter](../../../../crates/vala/vala-verify/src/blocks/drift.rs)
  into existing `vala-drift`. Vala's internal executor maps the declared
  check to a scoring request over a host-prepared window. The server
  supplies a scoped scoring handle backed by `vala-drift`. Return a typed report with provenance
  or a reason for missing data. Evaluation maps this to the identical
  verdict and detail. Keep pre-scored precedence, Custom null behavior,
  unready baselines and unscored results. No Arrow buffers, extra fetch,
  blocking IO or per-check provider initialization in graph evaluation.
- Keep existing public execution data in `wyrd-spec`. Put private history
  frames and their version dispatch in history. Pass decoded state to
  evaluation using existing execution types. The evaluator derives indexes,
  never decodes storage. Remove the snapshot reader when its last caller moves.

## Executor construction and authority

### Where decisions belong

| Boundary | Verification decision | Execution or enforcement |
|---|---|---|
| Prompt and model | Vala binds declared inputs, evidence, route and invocation budget. | Skald renders the Prompt and drives model turns. The server gateway enforces the route, caller authority and capacity. |
| Tools | Vala limits tools to those declared for the block and accounts for spend and publication receipts. | Skald drives tool calls and returns outputs to the model. The host authorizes each operation and supplies the underlying resource. |
| Conversation | Vala associates continuation changes with a queued execution and block, selects recoverable history and restores it. | Skald manages turns and compaction using its session interface. The host stores the records through the ordinary recording path. |
| Retry and termination | Vala owns graph attempts, step budgets, deadlines and terminal choices. | Skald manages turns within one invocation. Adapters enforce cancellation and report failures. No inner retry may restart a graph step or reset its budget. |

The Agent adapter contains the verification mapping only. Keep the model
loop, prompt renderer, tool loop and compaction algorithm in Skald. Keep
all non-Agent checks on their Vala execution paths. No Skald invocation is
required for a graph containing only assertions, code or drift checks.

### Dispatch by block

Remove the [server block router](../../../../crates/wyrd/wyrd-server-verification/src/hosted/blocks.rs#L537-L597).
Keep one dispatch table in `vala-verify` for the actions and checks that
the evaluator delegates. The evaluator retains graph semantics, native
assertions, trace interpretation, approval waits and final judgment.
The host never matches on a Verifier action or check to choose an executor.

| Operation | Vala decision | Host responsibility |
|---|---|---|
| Python step or check | Resolve declared source and entrypoint, bind arguments, charge invocation budget, classify output as data or a typed verdict and retain provenance. | Fetch authorized Artifact bytes, enforce execution ceilings and run source in the shared Python pool. Return charged output or execution failure. |
| Extract | Choose extractor and declared source, validate input and shape the output. | Supply authorized evidence, Artifact contents or a pinned PR extraction. Validate File identity and permissions. |
| Agent | Create the Agent executor on first use, select declared tools and route, validate output and citations, record continuation and spend. | Supply scoped Card resolution, governed gateway, tool access and workspace operations. Enforce each permission independently. |
| Drift | Select requirement, map the typed observation to judgment, detail and provenance. | Prepare authorized samples or aggregates and expose scoring through the existing drift owner. |
| Publication | Check producer, name, call identity, arguments, budget and prior receipt. Record an accepted fact once. | Perform authorized File IO, return exact immutable descriptors and maintain physical resource charges. |

### One Agent check

1. The engine admits recording and compute for a direct run, or validates
   selected history for a claimed run. The evaluator identifies a ready
   Agent check. The internal dispatcher creates its lazy Agent binding.
2. `vala-verify-agent` resolves the exact Agent and Prompt through scoped
   resolvers, binds inputs and media, and computes the declared tool set.
   Check required operations while binding tools. Reject a missing
   capability before sending a model request. Defer actual worker
   acquisition until use. Temporary saturation is handled at invocation.
   Keep a single prepared schema cache across executions. Never share
   prompts containing caller data or mutable tool state across attempts.
3. Skald drives the [Agent loop](../../../../crates/vala/vala-verify/src/blocks/agent.rs#L566-L611).
   Model calls go through the admitted gateway. The server enforces current
   authority, attribution, limits and cancellation on each call. No local
   provider fallback can bypass those controls. Vala applies run and step
   limits within the deployment ceiling. Neither layer can raise the other.
4. A tool invocation requires both declaration and current access. Bind a
   workspace only for operations needing one. Open an isolated tool session
   per attempt. Acquire Python capacity only when executing Python, including
   `code.run`. A model-only check uses no Python worker or workspace. Release
   the model permit when its call ends, before waiting on a tool. A scoped
   session may retain its workspace until outstanding host work drains.
5. Skald returns the response. The Agent adapter applies declared verdict
   conversion. Evaluation validates citations and settles the requirement.
   Direct runs stage and return. Queued runs record only new facts and
   cross the existing selection barriers. The server never interprets the
   response to choose the next graph node.

### Recovery and cleanup

Move the [session bridge](../../../../crates/wyrd/wyrd-server-verification/src/hosted/session.rs#L21-L54)
into `vala-verify`. Skald owns the
session interface and decides when to compact. The implementation in
`vala-verify` binds the execution and block to the selected turns and
compaction state. The Agent adapter passes the binding to Skald. This
direction avoids a dependency from Agent back to lifecycle. Keep the
existing direct session behavior. Never persist a worker, workspace path,
caller handle or credential. Rebind fresh authorized handles on recovery.

Split [publication processing](../../../../crates/wyrd/wyrd-server-verification/src/hosted/publications.rs#L251-L307)
at File IO. Vala checks stable call identity and argument digest before
writing, reuses a matching selected receipt, and rejects changed arguments.
Reserve logical capacity before an effect. The server checks permission
even on replay. For a new File, accept the receipt only after completion
and current ownership checks. Deduplicate concurrent requests by the
existing invocation identity. Late completion cannot change a lost claim.
Reconstruct the exact File association and charged logical budget. A
completed external effect without selected progress can still repeat.

On cancellation prevent new calls, propagate the original deadline and
signal to active operations, and drain outstanding work before recycling
the relevant worker or workspace. Release each charge exactly once. The
host owns prewarming, replacement and shutdown of [shared pools](../../../../crates/wyrd/wyrd-server-verification/src/hosted/blocks.rs#L124-L160).
Do not create a pool per tenant, execution or attempt.

## Entry points and lifetimes

`VerificationEngine` is a shared process handle constructed once from the
existing limits, process resources and injected capabilities. Each server
role starts only its assigned work on the host runtime. Each call gets an
isolated authorized context. The host binds authorized resources after
pinning. Vala constructs one execution-local dispatcher from those handles. Share pools, prepared schemas,
caches, permits and outboxes across calls. Do not build a new runtime,
client or pool per invocation.

| Operation | Input and observable completion |
|---|---|
| `execute` | Authorized pinned direct input and cancellation. Return the existing outcome or classified refusal/error after transferring recording ownership. |
| `submit` | Authorized queued input, scoped admission identity and trigger context. Return the committed execution identity, existing replay, conflict or refusal. |
| `run_worker` | Drive bounded claims until the host stop signal. The engine loads, validates, resumes, retries and settles each claim. The host provides scheduling resources and wakeups. |
| `publish_pending` | Drive bounded pages of pending lifecycle versions under the host stop signal. Publishing survives restart independently of graph execution. |

These are Rust operations, never new routes. Direct and queued inputs are
distinct types. A direct call cannot acquire a lease. For queued work
distinguish an inputless reservation from an activated execution with
a nonempty root. A claim holds the original admission coordinates, pointer,
remaining time and an opaque lease guard. A guard cannot be cloned into
a second writer. A frozen batch retains its predecessor and immutable
charged bytes across retries. Only the receipt for that batch can create a
selection request. Only a validated selected terminal record can request
result-bearing settlement. Cancellation and refusal are separate dispositions.
Keep constructors for these transitions private to their owners. Verify
tenant, execution, version, identity and authorization again at IO boundaries.
Rust types cannot prove current remote ownership.

## Infrastructure contracts

The engine calls typed operations on injected resources. Use existing
executor traits and process resource handles. Introduce only the queue,
recording and execution resource boundaries described here, each with a
production adapter and an independent in-memory implementation for tests.
Use shared handles and borrowed inputs for synchronous calls. Transfer
owned charged buffers across asynchronous handoffs. No generic event bus,
string commands, per-step host callback for scheduling, or parallel worker
implementation.

| Capability supplied by the host | Request and result | Authority and failure |
|---|---|---|
| Execution resources | Supply scoped Python, workspace, model, tool, Card, evidence, trace and drift access, cancellation, memory and compute permits, clock and deadline. Vala selects the operation. | Server resolves caches, policy, credentials, File and Artifact metadata, approvals and external IO. Reject revoked or missing authority before effects. An adapter returns data or a classified failure. Only the engine spends retry budget. |
| Recording | Try to reserve recording capacity for one direct execution, stage the charged input and outcome with summary, append queued root or frozen batch, read a bounded range by trusted anchor, and publish a versioned lifecycle fact. | Admission is immediate and all-or-nothing. Direct transfer is local. Queued append returns custody, uncertainty or refusal. Reads distinguish incomplete visibility, resource pressure and incompatible data. The adapter never picks a winning branch. |
| Queue | Activate an acknowledged root, claim a bounded set, hold and renew leases, select acknowledged progress, reconcile uncertain writes, release, park, reschedule or settle, page pending versions and clear acknowledged versions. | Return committed identity and pointer, conflict, lost authority, retryable pressure or unknown commit per item. SQL verifies expiry using statement time and enforces all predicates. No secret in history or diagnostics. Return the winning disposition on reconciliation. |

The server translates infrastructure errors to these typed results and
maps engine outcomes to the existing stable Wyrd errors and HTTP/MCP
responses. Keep SQL driver, storage and route errors outside Vala.
The engine never accepts a tenant selected by request data. Bind every
operation to the admitted identity. Enforce current parent and field
permissions before exposing an inspection projection. Audit each permission
decision at its existing boundary through the process outbox. A failed
audit delivery cannot affect the decision.

### What the adapters may decide

A host can refuse an operation or report what committed. It cannot send a
"next step" or a precomputed verdict to the engine. Acknowledge each
write using its scoped identity, with these distinct results.

| Operation | Result the engine accepts | Engine response to an ambiguous result |
|---|---|---|
| Append | Custody of the exact immutable root, batch or publication | Retry identical bytes and identity within the owning lane. Never advance on submission alone. |
| Activate | Committed execution identity or scoped idempotent replay | Reconcile the same admission key. Preserve any later selected pair. |
| Select | Applied next pair under the live claim | Read ownership and pointer together. Continue only on a matching new pair and live lease. Retry only from the unchanged authorized predecessor. Stop on divergence or loss. |
| Settle | Committed disposition with lifecycle version | Resolve the winner. A cancellation suppresses result delivery. A committed success requires no new evaluation. |
| Clear publication | Matching version cleared or superseded | Reread pending work through the bounded sweep. Never clear a newer version. |

Keep lease maintenance independent of the engine's computation permits.
The production adapter batches ready operations across claims under the
existing tenant rules. The engine submits each operation once per attempt
and consumes its own reply. Never wait to fill a batch. Retry uncertainty
in one claim cannot freeze unrelated claims.

### Where the protocol runs

1. **Direct.** Resolve and authorize as today. Request one opaque
   [recording reservation](interfaces.md#3-verificationrecording). Proceed
   under backlog while capacity remains. On exhaustion refuse immediately.
   Apply policy and acquire compute before effects. Run the evaluator without
   recovery state. Consume the reservation to stage input and outcome, retaining
   the current framing and summary order. Return without a durable wait.
   A failed reservation performs zero effects. On error or drop, release
   every unused guard. The outbox owns transferred charges, retries and
   loss accounting exactly once.
2. **Admission.** The engine builds the pinned root. The engine drives admission on
   the existing background submission lane. It requests activation only
   with custody of that exact root. Preserve
   batching across executions. Activation atomically enforces request
   identity, cancellation, group generation and schedule cursor. The
   handler awaits the committed response, never runs SQL. Retry an uncertain
   admission by the same scoped key. An orphan append cannot produce 202.
3. **Claim and prepare.** Claim only within reserved capacity. The adapter
   supplies renewal and a lease-loss signal. [Stream one ordered set](notes.md#7-reconstruction) and
   validate the entire selected chain before effects. The engine owns
   [the recovery inventory](reconstruction.md), original deadline,
   attempts, releases, tool spend, waits and terminal precedence. Pass
   restored state into the evaluator only when work remains. Missing data
   defers. Proven corruption blocks dispatch and preserves evidence.
4. **Compute and save.** Per claim, one live state receives typed mutations
   and records only new facts. Checkpoint callbacks update memory under
   a short lock. Reserve worst-case bytes and events before dispatch.
   Give one frozen batch to the background writer and continue independent
   work within budget. The writer awaits custody then requests fenced
   selection. Keep the [two ordered commits](notes.md#5-progress-pointer-and-acceptance).
   Never hold a lock or database connection across a storage wait. Never
   serialize all prior facts at a graph edge.
5. **Suspend or finish.** Flush through the required fact before retry,
   defer, park or terminal settlement. Preserve the atomic approval wake
   check. Release compute after outstanding host work drains and keep claim
   capacity and renewal through settlement. A replacement uses the selected
   terminal recipe without evaluating again. A settlement with an uncertain
   reply reconciles the disposition and ownership before retry. The same
   transaction determines dispatch eligibility and records publication due.
6. **Publish.** The engine constructs the winning summary from the selected
   history and committed disposition. The adapter publishes by stable
   lifecycle identity and clears only the acknowledged version. A delayed
   ACK cannot erase a later version. A delivery failure retries publication
   alone. Independent GitHub delivery facts never advance execution progress.

A shutdown stops admission to that worker, cancels new dispatch, and drains
owned work within the existing shutdown deadline. Lease loss stops dispatch
immediately. Drop untransferred reservations, cancel blocked waits and
retain charges until outstanding IO or host work releases them. A submitted
write may still land. Only a current owner can advance the pointer. Never
release a claim past an unselected required fact. If safe release fails,
allow expiry and reclaim. Cancellation and principal revocation can win
inside the existing server transaction without waiting on the engine.
A selected but unsettled judgment cannot override that winner.

Use [the existing read and wait budgets](handoff.md#statement-and-wait-budgets)
and [limits](../spec.md#resource-and-installation-proof). Count selected,
frozen, pending, next worst-case and terminal reserve exactly once.
No per-step durability wait. No new hot-path database, object, Scribe or
Vault wait. Queue confirmation, reconciliation and publication run in
bounded background groups. Preserve the existing File, evidence and
approval barriers. A process restart can repeat an unselected external
effect. Preserve stable operation identities and downstream deduplication.

## Refactor by responsibility

Use the current sources as a removal map. Follow the responsibility if a
file moves. Nothing below requires a particular server crate extraction.

| Current source under `wyrd-server/src` | Transfer to Vala | Retain in the host |
|---|---|---|
| [Direct service](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L620) and [hosted construction](../../../../crates/wyrd/wyrd-server-verification/src/hosted/blocks.rs#L229) | Direct resource order, dispatcher, lazy Agent construction, evaluator creation, finalization and recording decisions | Route validation, permission and audit, exact target resolution, scoped capabilities, process startup and response mapping |
| [Code executor](../../../../crates/wyrd/wyrd-server-verification/src/hosted/sandbox.rs#L1285), evidence extraction and built-in tools | Interpret declared blocks, build Python arguments, select tools, interpret responses and validate verdicts. | Pool, sandbox, File access, workspace operations, authorized tool implementations and resource isolation. |
| [Runner](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L514) and [outcome mapping](../../../../crates/wyrd/wyrd-server-verification/src/engines.rs) | Prepare, restore, execute, classify, retry, park, choose terminal outcome and request settlement | SQL claim batching, wake sources, cancellation notification, lease renewal IO, transactional dispatch and supervisor |
| [State](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L1038), [inputs](../../../../crates/wyrd/wyrd-server-verification/src/inputs.rs#L292) and [results](../../../../crates/wyrd/wyrd-server-verification/src/results.rs) | Lifecycle crate owns live mutation and barriers. History owns canonical encoding, fold and projection. | Authorized range reads, row and frame transport, outbox staging, physical byte charges and ACK delivery |
| [Submissions](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs), [leases](../../../../crates/wyrd/wyrd-server-verification/src/leases.rs) and [completions](../../../../crates/wyrd/wyrd-server-verification/src/completions.rs) | Required order of operations, admission response, uncertain-outcome decisions, pending replay | Existing bounded lanes, durable constraints, database clock, group locks, atomic writes and per-row results |
| Schedules, groups, Operators, GitHub and inspection | Consume pinned trigger inputs and produce selected facts, outcomes and projection data | Select due work, resolve external identity and policy, authorize inspection, deliver external actions and reconcile independent delivery receipts |

The host can batch commands from many executions but cannot infer an
execution transition from a driver error. Keep group eligibility and PR
generation checks with their existing owners. Feed server-initiated
cancellation back as a committed disposition. Do not add a cross-service
round trip or make an external integration a dependency of the evaluator.

The split host assembles the engine at `wyrd-server/src/boot/mod.rs`.
`wyrd-server-verification` owns routes, scoped execution resources and
queue adapters. Keep physical recording and ACK handoff in
`wyrd-server-outbox`. It cannot depend back on verification. Use
`wyrd-server-auth` for SYSTEM authority and `wyrd-server-bifrost` for
authorized query execution. Keep the existing GitHub callbacks at the
composition root. None of these packages belongs in Vala’s dependency graph.

### Order of work

1. Freeze caller behavior and establish the build baseline on the same
   source revision used for the split. Capture direct/queued parity, the
   crash matrix and real authority checks. Preserve the existing benchmark
   agreement separately as described in the [handoff](handoff.md#l1-verification-benchmark).
2. Establish the resource signatures and in-memory implementations first.
   Replace server dispatch with the Vala dispatcher. Separate evaluation
   and Agent code along the edges above. Move focused
   graph tests with the evaluator and provider tests with the Agent
   adapter. Move the process-independent lifecycle to `vala-verify` with
   the current storage behavior first. Bind production resources and
   remove the server's duplicate decision sites in the same consumer
   change. Compare builds here to isolate the cost of moving code.
3. Introduce history with golden vectors and reconstruction proofs.
   Drive the new progress protocol in the engine using only injected test
   resources. Prove a fresh process can recover from bytes and a
   claim alone. Never run two production authorities or add a switch.
4. Bind the storage and queue operations in the [delivery sequence](handoff.md#delivery-order-and-evidence).
   Switch authorized reads and all runtime callers. Exercise the identical
   engine with actual ACKs, lease races and database transactions. Remove
   the cumulative writer, latest-readable fallback and separate queued
   result retry. Exercise a fresh installation using the final queue
   constraints and one writer generation.

A new engine change can now start in Vala and run to completion with
in-memory resources. A change to the durable protocol still requires a
compatible adapter and migration. An independent build cannot make a new
storage contract appear on a running server.

## Evidence of success

**Standalone execution.** In the lifecycle package, keep an in-memory
implementation of the resource contracts under test configuration. Store
canonical bytes, the committed pointer and disposition separately. Control
visibility, expiry and ACK delivery. Never store a live `RunState` in the
test backend, return a fabricated graph outcome or drive the next step
from the fixture. Use the real evaluator and a deterministic counted action.
Drop all engine state between workers. Fail if the selected call runs twice,
the next call runs before visibility, a released attempt spends a retry,
the result differs in order, detail or ID, or a stale worker publishes.
Run direct against a queue that fails on any call and a blocked durability
sink. Require prompt completion, correct reservation accounting and
equivalent judgments. Exercise both sides of every [crash boundary](notes.md#6-crash-and-takeover-behavior).

### Executor isolation proof

Run a model-only Agent under exhausted Python
capacity. Assert zero Python acquisitions and workspace opens. Then run a
declared Python tool and observe the actual pool, limits and cleanup.
Swap the Python adapter without editing Vala. Run two tenants concurrently
against distinct inputs, authorities and tool grants. Revoke one between
model and tool calls. Require a denial and audit without data leakage or
effects. Restore a compacted Agent session and publication, compare the
next prompt and exact receipt, then change arguments under the same call
ID and expect a conflict. Confirm a check using only existing capabilities
can be implemented and tested without a server dispatch change.

**Owner independence.** Use the same graph with the in-memory host and
production adapters. Compare the ordered decisions, retry budget and
restored outcomes. Include a graph with no Agent and a probe that fails on
any Agent initialization. Exercise the real Skald loop with a controlled
model response and one authorized tool. Count model turns, tool calls and
graph attempts separately. A second model turn must not consume a new
graph attempt. Check the dependency graph for any Skald import of Vala
or verification-specific dependency on the server.

**Real infrastructure.** Retain the real server, SDK, PostgreSQL and Scribe
journeys. Reproduce the same takeover with a genuinely hidden tail, a
sibling at the same revision and a lost commit reply. Verify stored facts,
selected digest, absence of duplicate dispatch, denied cross-tenant access,
and zero leaked guards after cancellation and drain. Compare one and 50
executions with a positive control on the statement probe. The isolated
suite establishes engine ownership. It cannot prove durability or grants.

**Build acceptance.** Use the repository's existing focused build and
test lanes. Record Cargo metadata, actual units rebuilt and timings for
the same private edits before extraction, after extraction and after
integration. Keep host, toolchain, profile, jobs, features, cache state
and behavioral assertions matched. Use 20 alternating warm edits per
class and report every sample, median and p95. Compare a clean server
build separately under identical conditions. Do not override the target
directory. VE-30 sets these acceptance criteria. Gains remain unmeasured.

| Private change | Focused proof | Must stay fresh during the focused run |
|---|---|---|
| Graph readiness | Run a real branch or fanout assertion | History, Agent, lifecycle and server |
| History decode | Reject a broken predecessor and restore the selected sibling | Evaluator, Agent, lifecycle and server |
| Provider verdict conversion | Check a malformed and a valid provider answer | Evaluator, history, lifecycle and server |
| Retry or settlement | Resume after interruption through the engine | Evaluator, history, Agent and server |

For a new history operation compare the equivalent state recovery test in
the original server. If the scenarios differ, report that row separately
and exclude it from speedup claims. Require the aggregate median time
(sum of matched class medians) to improve by at least 25%, with no matched
class or clean server build slower by more than 5%. Report cold costs and downstream recompilation honestly. An
evaluator API edit can still rebuild its dependents. Also rebuild the
normal engine after a private Agent edit and after a server adapter edit.
An Agent edit may now invalidate lifecycle. Report that cost separately.
A server-only edit cannot invalidate any Vala crate. The focused Agent test
above builds only the Agent package and its dependencies. A failed isolation or timing target
blocks implementation acceptance. Do not count a missing test, an altered
feature set or a skipped rebuild as a speedup.

## Rationale

[Durable Task's dispatcher](https://github.com/Azure/durabletask/blob/main/src/DurableTask.Core/TaskOrchestrationDispatcher.cs)
and [backend operations](https://github.com/Azure/durabletask/blob/main/src/DurableTask.Core/IOrchestrationService.cs)
illustrate a library that drives execution while a host enforces work
ownership. The [earlier research](research.md) explains replay and batched
writes. Wyrd retains its own admission, selection and audit boundaries.

Moving the server runner intact would leave recovery coupled to application
state. Merely adding modules would keep provider runtimes and Arrow in the
normal graph build. A crate per block would expand the public Rust surface and separate
the scheduler from its private indexes. The four owners isolate independent
edits and keep one graph implementation. The costs are wider internal Rust
interfaces, extra package builds and adapter conformance tests.
