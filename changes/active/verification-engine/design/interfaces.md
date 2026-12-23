# Verification engine interfaces

[Approved revision 7](../spec.md#approval) · [Finalized architecture](engine.md) · [Storage protocol](notes.md#5-progress-pointer-and-acceptance)

**Approved ownership.** The [three owners](notes.md#ownership) have two
distinct interface boundaries. The server provides infrastructure to Vala.
Vala calls Skald through its Agent adapter. Skald owns the reusable Agent
primitives. [One Agent check](engine.md#one-agent-check) shows how they
work together.

**Approved policy.** Direct execution continues under recording pressure
while the adapter can admit a complete recording. Only exhausted recording
capacity triggers a recording-related refusal. The Rust signatures below
remain proposals.

## Contract

Use three verification-owned infrastructure contracts, static dispatch
through the evaluator, and the cost and correctness tests below. The host
chooses concrete resource implementations at construction. It cannot supply a retry
decision, a precomputed graph result or an unverified recovery state.

For a direct call the engine obtains one recording reservation, runs the graph and transfers
the retained records to the host. For queued work it accepts a selected
pointer from a fenced claim, validates history, runs only unfinished work and
commits new progress through the same host. In both cases the caller uses
the existing Wyrd response. Replacing the host must leave that control flow
intact.

**Zero-cost means no incremental cost for crossing the interface compared
with a direct call to the same concrete implementation.** Require no virtual
dispatch, heap allocation for a future, extra message, payload clone,
serialization, lock or wait introduced by the interface. Keep real storage,
memory charges, existing executor work and scheduling visible in measurements.
Static dispatch alone cannot establish equal throughput.

## Interface ownership

| Contract | Defines | Implements or supplies | Consumes |
|---|---|---|---|
| `ExecutionResources`, `VerificationRecording`, `VerificationQueue` | `vala-verify` | Server adapters and the in-memory host | `VerificationEngine` |
| Scoped Python, workspace, tool, evidence, trace, Card and drift operations | Vala at the consuming crate, exposed through `vala-verify` | Host using authorized infrastructure | Vala executors |
| `ActionExecutor`, `CheckExecutor`, `Checkpoints` | `vala-verify-eval` | Vala dispatcher and queued `RunState` | Evaluator |
| Agent invocation, prompt rendering, tool loop and conversation primitives | Skald | Skald | `vala-verify-agent` |
| `WyrdGatewayCaller` | Skald | Server gateway adapter | Skald through the scoped binding Vala supplies |
| `SessionMemory` | Skald | Vala's queued session bridge | Skald during Agent execution |

Reuse the existing Skald contracts. `vala-verify-agent` exposes the
specific Skald types needed by its parent for the gateway and session
bindings. The server implements the existing gateway interface and
receives verification resource contracts through `vala-verify`. It never
imports the Agent adapter to construct an executor. No extra forwarding
trait or per-call conversion is needed. Keep Verifier types, graph
attempts, queue pointers and settlement out of Skald.

## 1. Composition and public Rust surface

`vala-verify` owns the process handle below. Construct one concrete production
type per binary. Clone the existing shared handle at an ownership boundary,
never once per graph edge. Server roles control which loops run. Direct and
queued work use the same bound executor type. A second composition runs the
same engine with in-memory resources in isolated tests.

```rust
pub struct VerificationEngine<R, W, Q> {
    resources: R,
    recording: W,
    queue: Q,
}
```

Inherent method signatures under `R: ExecutionResources`,
`Q: VerificationQueue` and `W: VerificationRecording<Q::AdmissionSlot>`.
All returned futures are `Send`. Inherent signatures omit bodies. They
introduce no engine trait, public wire operation or new configuration.

```rust
pub fn new(resources: R, recording: W, queue: Q) -> Self;
pub async fn execute(&self, call: Direct<R::Authority>)
    -> Result<VerificationResult, ExecutionError>;
pub async fn submit(&self, call: Submission<R::Authority>)
    -> Result<EnqueueVerificationResponse, AdmissionError>;
pub async fn run_worker(&self, stop: CancellationToken) -> Result<(), WorkerError>;
pub async fn publish_pending(&self, stop: CancellationToken) -> Result<(), WorkerError>;
```

- `Direct<A>` carries verified authority, exact cached plan handle, execution
  identity, owned request, arrival deadline and cancellation. `Submission<A>`
  carries authority, pinned input, original admission time, scoped request
  identity and one trigger (submitted, schedule, group or PR). Keep native
  request and response types from [wyrd-spec](../../../../crates/wyrd-spec/src/verification/execution.rs#L49).
  A trigger carries its own required generation, cursor or reservation.
  Never infer the effective tenant from a payload.
- The server checks route access, resolves the pinned target, audits and
  supplies opaque authority. Only the admitted durable identity enters the
  root. Server credentials, connections and lease secrets cannot be encoded.
  On reclaim the server rebinds and checks current authority using that
  identity. No handler executes a queue mutation directly.
- Keep concrete methods on `HistoryBatch` and `SelectedHistory` in
  `vala-verify-history`. One canonical encoder and fold serve every host.
  There is no history strategy trait. The [fact inventory](reconstruction.md)
  and [byte limits](../spec.md#resource-and-installation-proof) apply unchanged.

In the declarations below `Future` means `std::future::Future`. Rust 2024
captures borrowed arguments in the returned concrete future. A driver that
retains work after the call must take ownership of the minimum charged
payload or command. No borrowed connection, lock or borrowed request escapes
into an independent task.

## 2. ExecutionResources

`vala-verify` owns this contract. Separate the synchronous capacity decision
from operations that can actually perform IO. The authority type belongs to
the host. It never becomes a generic parameter on the history codec.

```rust
pub trait ExecutionResources: Send + Sync {
    type Authority: Send + Sync;
    type Permit: Send;
    type Gateway: WyrdGatewayCaller + 'static;
    type Scope: PythonExecutor + ToolProvider + AgentCardResolver
        + PromptCardResolver + EvidenceReader + TraceSource + DriftSource;

    fn memory(&self) -> &ByteLedger;
    fn gateway<'s>(&self, scope: &'s Self::Scope)
        -> Result<&'s Arc<Self::Gateway>, ResourceError>;
    fn try_acquire(&self, scope: ComputeScope)
        -> Result<Self::Permit, Pressure>;
    fn prepare(&self, request: Prepare<'_, Self::Authority>)
        -> impl Future<Output = Result<PreparedRun<Self::Authority>, PrepareError>> + Send;
    fn scope(&self, run: ScopeRequest<'_, Self::Authority>)
        -> Result<Self::Scope, PrepareError>;
}
```

| Input or result | Required meaning |
|---|---|
| `ComputeScope` | Verified tenant and direct or queued compute class. The returned permit releases on drop. Claim capacity and lease renewal have separate lifetimes. |
| `Prepare::Direct` | Borrowed admitted caller and pinned target, original deadline and cancellation. Check ingress policy under the same deadline. A warm hit uses memory. |
| `Prepare::Queued` | Borrowed trusted claim identity and validated selected input, with the restored wait set when needed. Resolve authority, plan, approvals, evidence and File metadata once under existing budgets. No mutable plan lookup to replay a selected terminal outcome. |
| `PreparedRun` | Pinned plan handle, bound authority, resolved decisions, evidence and shared resources. Keep the host authority opaque as `PreparedRun<A>`. No ready queue, verdict or scheduling instructions. |
| `ScopeRequest` | Verified execution identity, authority, remaining deadline, cancellation, attribution and resolved resources. The host receives neither mutable run state nor a graph dispatcher. |
| `Scope` | Owned handles restricted to this execution. Acquiring the scope never starts Python, opens a workspace, contacts a provider or resolves every possible tool. The Vala dispatcher binds the handles to its evaluator, clock and optional queued state. |

### Scoped capabilities

Reuse existing capabilities before adding traits. Keep resource signatures
accessible through `vala_verify` so the host has no reason to depend on the
Agent package. Use one concrete scope per execution. Each consumer borrows
only the operations it needs. Keep the scope out of the pure history codec.

The scope implements the same operations on every host. Availability
depends on the authorized execution. The host reports unsupported operations
through the existing capability-unavailable path. Check required declarations
when resolving the Agent and opening its tools, before the first model call.
A missing gateway, required Python capability or declared tool fails closed.
Do not start a worker to test availability. A temporarily occupied pool is
different from a missing capability. Apply the existing bounded capacity and
deadline policy when the operation actually runs. A model-only Agent needs
neither a Python worker nor a tool session. This adds no deployment mode or
exception to production startup checks.

```rust
pub trait PythonExecutor: Send + Sync {
    fn run_python(&self, request: PythonExecution<'_>)
        -> impl Future<Output = Result<Retained<PythonOutput>, ResourceError>> + Send;
}

pub trait WorkspaceProvider: Send + Sync {
    type Workspace: Send + Sync;
    fn open_workspace(&self, mounts: WorkspaceRequest<'_>)
        -> impl Future<Output = Result<Self::Workspace, ResourceError>> + Send;
    fn complete_file(&self, workspace: &Self::Workspace, file: FileRequest<'_>)
        -> impl Future<Output = Result<CompletedFile, ResourceError>> + Send;
}

pub trait ToolProvider: WorkspaceProvider {
    type Tools: AsRef<[ToolDefinition]> + Send + Sync;
    fn open_tools(&self, request: ToolRequest<'_>, workspace: Option<&Self::Workspace>)
        -> impl Future<Output = Result<Self::Tools, ResourceError>> + Send;
    fn invoke(&self, tools: &Self::Tools, call: ToolInvocation<'_>)
        -> impl Future<Output = Result<Retained<ToolOutput>, ResourceError>> + Send;
}

pub trait DriftSource: Send + Sync {
    fn score(&self, request: DriftRequest<'_>) -> DriftObservation;
}
```

- **Python.** `PythonExecution` borrows validated source, entrypoint,
  arguments, authorized mounts and deadline. Cancellation comes from the
  scope. Return the charged Python value and measured usage. The same
  sandbox serves code steps, checks and authorized Python tools. Vala
  validates the declared return format and computes source provenance.
  No `Action`, `Check`, `BlockCall` or graph verdict enters the worker API.
- **Workspace.** Open only for declared operations needing files or scratch.
  A handle owns cleanup and charges. Mount only exact resolved inputs and
  selected publications. `CompletedFile` carries the immutable descriptor
  after authorized completion. Vala binds it to the producer and receipt.
  Drop only after outstanding operations release their references.
- **Tools.** Replace the host-facing [AgentToolset::open](../../../../crates/vala/vala-verify/src/blocks/tools.rs#L63)
  return of a ready Skald session with authorized operation handles.
  `ToolRequest` carries declared built-ins and exact MCP selections with
  deadline and attribution. The returned handle exposes a borrowed view of
  the already authorized tool definitions. Retain the backing handle through
  the attempt. `ToolInvocation` carries one bound tool identity,
  stable call ID and arguments. Vala binds the allowed operations
  to the attempt, enforces role and spend, and maps the result. Skald
  drives the tool loop. The host enforces both
  tool permission and underlying data access at invocation. Never fall
  back to an undeclared or unavailable tool. For `code.run` the authorized
  built-in invokes the shared sandbox once. Never call `run_python` again
  for the same tool call. A declared Python step uses `run_python` directly.
- **Gateway.** Reuse [WyrdGatewayCaller](../../../../crates/skald/skald-agent/src/gateway.rs#L60)
  for model calls and compaction. Retrieve its scoped handle independently
  of tool registration. Use the existing Agent and Prompt resolvers
  [over exact Card references](../../../../crates/vala/vala-verify/src/blocks/agent.rs#L74)
  with concrete `Send` futures. Never pass gateway secrets to the graph.
  Keep existing Skald dispatch inside Skald. Its current `async_trait`
  calls have a cost. The zero-added-cost target forbids a second boxed
  bridge around them.
- **Drift.** Use a prepared window and typed scoring parameters. Return
  a report with provenance or an explicit unavailability reason. Do not
  load samples or query a catalog inside this synchronous call.
- **Errors.** `ResourceError` reports denial, cancellation, deadline,
  capacity, invalid data, transient IO or permanent failure with scrubbed
  context. Vala maps the fact to the existing block and execution policy.
  Host code never instructs the graph to retry, park or mark inconclusive.

Use the existing [byte ledger](../../../../crates/shared/wyrd-runtime/src/resources.rs#L132)
and `ByteCharge`. Reserve before allocation or effects. Move the charge with
the retained value, including pending IO. Keep the existing direct admission
order of [authorization, recording admission, policy and compute](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L717-L767).
On queue recovery perform the required authority checks before effects, even
when only settlement remains. Skip compute for an already selected terminal
outcome. Release compute after owned host work drains. Keep renewal active
until the disposition is known. PostgreSQL owns coordination time. Use the
remaining duration from the claim and an in-process monotonic deadline.

## 3. VerificationRecording

The two reservation types are non-cloneable. The production implementation
wraps [existing outbox reservations](../../../../crates/shared/wyrd-runtime/src/outbox.rs#L491).
`S` is the queue's admission slot. Only input admission needs that type.

```rust
pub trait VerificationRecording<S: Send>: Send + Sync {
    type DirectReservation: Send;
    type RootSlot: Send;

    fn try_reserve_direct(&self, key: ExecutionKey)
        -> Result<Self::DirectReservation, RecordingFull>;
    fn stage_direct(&self, reservation: Self::DirectReservation, records: DirectRecords);
    fn try_root(&self, key: ExecutionKey) -> Result<Self::RootSlot, Pressure>;
    fn stage_root(&self, slot: Self::RootSlot, input: RootHandoff<S>);

    fn append(&self, frozen: &FrozenBatch)
        -> impl Future<Output = Result<Receipt, AppendError>> + Send;
    fn read(&self, range: ReadSet<'_>)
        -> impl Future<Output = Result<ChargedFrames, ReadError>> + Send;
    fn publish(&self, fact: &LifecycleFact)
        -> impl Future<Output = Result<Receipt, AppendError>> + Send;
}
```

- **Direct.** One synchronous admission attempt covers the complete
  recording. The engine never supplies an item count, polls occupancy or
  waits for space. A slow consumer alone cannot trigger `RecordingFull`.
  On exhaustion return the existing `VerificationStagingFull` error before
  effects. Drop releases unused capacity on every early exit.
  `DirectRecords` owns declared inputs and the retained outcome with its
  small summary. Derive the compact response before transferring the
  buffers. Staging consumes the reservation once, synchronously, without
  a second capacity check. No receipt or durability wait. A later recording
  failure preserves the verdict and follows existing retry and loss accounting.
- **Root.** Reserve queue capacity first, then one recording slot. Failure
  of either releases all capacity before staging. `RootHandoff<S>` owns the
  charged pinned input, immutable identity and reserved queue continuation.
  It carries only one copy of input values. The sink presents its receipt
  to the Vala handoff after durable ACK. Only a match releases an
  `Activation<S>` containing coordination metadata and the queue slot.
  Preserve the [existing ACK handoff](../../../../crates/wyrd/wyrd-server-outbox/src/records.rs#L173-L200)
  even if the HTTP listener disconnects. No per-request forwarding task.
- **Progress.** One `FrozenBatch` per claim retains immutable encoded bytes,
  charge, identity and predecessor. The writer borrows it until selection.
  Use a shallow shared buffer handle only where an existing asynchronous
  lane must retain bytes after cancellation. Never rebuild bytes on retry.
  `Receipt` identifies the accepted scoped record, including its kind and
  exact content identity. The adapter maps physical frame ACKs to one
  logical receipt only after all required frames have durable custody.
- **Reads.** `ReadSet` borrows a nonempty, bounded same-tenant slice of
  trusted claim anchors or publication anchors. A single claim uses a
  slice of length one. One `read` drives one ordered set query. The host
  feeds borrowed frame fields from each batch into the history crate’s
  [selected-chain reader](notes.md#7-reconstruction). Vala decides what
  to retain and validate. No Arrow dependency in Vala, new trait, channel
  or callback task. `ChargedFrames` contains the retained selection per
  anchor, never the entire physical response. Release skipped buffers
  promptly. Finish only after successful query termination and clean EOF.
  A failed stream invalidates its partial output. Isolate a missing or
  corrupt chain from valid peers on an otherwise complete stream.
- **Publication.** One stable lifecycle identity per tenant, execution and
  version. Publication returns custody, never selection. A failed publication
  keeps the pending bit and never schedules graph work.

### Scribe adapter mapping

Wrap the existing [nonblocking reservation](../../../../crates/shared/wyrd-runtime/src/outbox.rs#L491)
directly, with no new allocation, channel or occupancy probe. Today the
adapter calls `reserve(2)` once because [staging](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L1130)
enqueues an input item and a result item. The adapter translates refusal
to `RecordingFull` when the reservable item allowance cannot fit both or
reserved bytes have reached their admission threshold. This is the
reservable share, even if other outbox capacity remains. The byte check
does not preallocate an unknown result size. Charge actual buffers under
the existing memory limits. Neither a particular item count nor a delivery
guarantee crosses the interface.

## 4. VerificationQueue

The engine submits one logical command per ready execution. A command is
an enqueue into an existing bounded writer where batching applies. Its
future resolves to that item's committed result. The host groups ready
items by tenant and operation with stable lock order. Never open one SQL
transaction per invocation, step or item in a page. Never wait to fill a
group. Keep capacity for renewal, closure and direct recording independent.

```rust
pub trait VerificationQueue: Send + Sync {
    type AdmissionSlot: Send;
    type Reply: Future<Output = Result<Admission, AdmissionError>> + Send;
    type Lease: Send + Sync;

    fn try_admission(&self, key: ExecutionKey)
        -> Result<(Self::AdmissionSlot, Self::Reply), Pressure>;
    fn activate(&self, accepted: Activation<Self::AdmissionSlot>);

    fn claim(&self, budget: ClaimBudget)
        -> impl Future<Output = Result<Vec<Claim<Self::Lease>>, QueueError>> + Send;
    fn select(&self, lease: &Self::Lease, change: &Selection)
        -> impl Future<Output = Result<Pointer, WriteError>> + Send;
    fn reconcile(&self, lease: &Self::Lease, key: ExecutionKey)
        -> impl Future<Output = Result<Ownership, QueueError>> + Send;
    fn finish(&self, lease: &Self::Lease, change: &Disposition)
        -> impl Future<Output = Result<Committed, WriteError>> + Send;

    fn pending(&self, page: PendingPage)
        -> impl Future<Output = Result<Vec<Pending>, QueueError>> + Send;
    fn clear(&self, delivered: &Published)
        -> impl Future<Output = Result<Clear, WriteError>> + Send;
}
```

| Operation | Contract |
|---|---|
| `try_admission → activate → Reply` | Hold capacity and the existing reply channel. The ACK driver transfers the consumed activation synchronously into the reserved queue lane. The reply resolves after the SQL transaction to a newly admitted or existing execution ID, conflict or refusal. Reconcile uncertainty by the original scoped identity before returning success. No cancellation by dropped receiver. |
| `claim` | The engine supplies a nonzero bounded allowance backed by free worker slots and the shutdown signal. Reuse the host's fair tenant poll, claim transaction and wakeup. Return only committed, activated work with original bucket, selected pointer, remaining deadline, non-cloneable lease guard and loss signal. Transfer the existing bounded vector. If shutdown races a committed claim, refund and release it without running. |
| Lease lifetime | The host registers the guard with [batched renewal](../../../../crates/wyrd/wyrd-server-verification/src/leases.rs#L135) before delivery. Loss or cancellation signals stop dispatch and wake blocked work. Drop unregisters renewal. It never commits a release. No per-claim renewal task or per-step lease call. |
| `select` | Require a matching tenant, execution, unexpired running token, prior revision and digest, next revision exactly one higher and matched custody. PostgreSQL checks statement time. Accept only the requested new pair. No lifecycle version increment. |
| `reconcile` | One grouped read obtains ownership, pair and committed disposition together. Continue on the requested pair only while still authorized. Retry only from the unchanged owned predecessor. Stop on divergence, expiry or loss. A committed terminal result ends settlement retries. |
| `finish` | Release, retry, defer, park, settle a selected decision or close without a judgment. Enforce the selected anchor, lease, wake recheck, dispatch and group invariants atomically. Increment lifecycle version and mark pending on actual status change. Return committed status and version, including an approval wake that prevented parking. |
| `pending → clear` | Read a bounded tenant page in stable index order. Fetch selected details in one set when needed. Clear only a matching acknowledged version. Superseded is a successful no-op. On uncertainty reread pending work. |

Reuse existing submission and completion lanes. Batch new progress and
publication commands at the SQL owner under the same bounded writer policy.
Per-item answers are correlated to scoped command identities, never the
position of a filtered SQL result. A stale row cannot fail eligible peers.
A transaction-wide ambiguous failure marks all affected inputs uncertain.
Preserve the same tenant transaction boundaries and privileged cross-tenant
claim path. Never retain a connection across a Bifrost wait.

Cancellation, principal revocation, inputless reservations and pre-activation
refusals stay with their transactional owners. They can terminate work
without a claim, pointer or fake input. Their winning lifecycle state
enters the same pending sweep. External GitHub delivery and group scheduling
keep their [independent rules](handoff.md#admission-and-delivery-exceptions).

## 5. Proof of progress and ownership

Keep these constructors private to `vala-verify`. Give adapters read-only
access to the fields needed for IO and checked constructors for returned
facts. Use existing tenant and execution newtypes. A digest is the full
32 bytes. Encode only in the history owner.

```rust
pub struct ExecutionKey {
    tenant: DataTenantId,
    execution: ExecutionId,
}

pub struct Pointer {
    revision: i64,
    digest: [u8; 32],
}

pub struct Selection {
    key: ExecutionKey,
    previous: Pointer,
    next: Pointer,
}

pub enum Ownership {
    Held(Pointer),
    Committed(Committed),
    Lost,
}

pub enum Clear {
    Cleared,
    Superseded,
}
```

Proofs carry scoped metadata, with the reserved continuation on activation. Only the charged
root, batch or publication owner holds the corresponding payload. The
following inherent signatures consume the receipt. A mismatch returns an
integrity error and cannot create a command.

```rust
impl<S> RootHandoff<S> {
    pub fn acknowledge(self, receipt: Receipt) -> Result<Activation<S>, IntegrityError>;
}
impl FrozenBatch {
    fn acknowledge(&self, receipt: Receipt) -> Result<Selection, IntegrityError>;
}
impl LifecycleFact {
    fn acknowledge(&self, receipt: Receipt) -> Result<Published, IntegrityError>;
}
```

The host must be able to implement these contracts without access to
private state. It receives read-only views of keys, anchors, deadlines
and command-specific metadata. It builds `Claim<L>` from the committed
claim row, opaque guard and cancellation signal. It constructs a scoped
`Receipt` only after the existing sink confirms custody. In the admission
lane the sink calls `acknowledge` and immediately passes the resulting
value to `queue.activate`. Both are synchronous local operations. The
adapter moves the slot and metadata into the reserved writer. It never
forwards root bytes into PostgreSQL.

A checked pointer rejects negative revisions. Only root activation produces
revision zero. The non-cloneable writer owns the guard and advances its local
pointer only on confirmed selection. One outstanding operation per claim
prevents a second writer while independent graph work accumulates. Bind
every proof to the execution key, record kind and expected identity.
Require a matching receipt and check ordinal coverage before crossing a
durability barrier. A database guard remains necessary even with type checks.

| Engine operation | Only valid construction |
|---|---|
| `RootHandoff<S>::acknowledge(self, receipt)` | Validate the accepted root, then move the reserved continuation into `Activation<S>`. Mismatch aborts without activation. |
| `FrozenBatch::acknowledge(&self, receipt)` | Issue a `Selection` for the frozen predecessor and digest only. Payload stays with the writer. |
| `Disposition` | Release or defer unstarted work from a trusted claim. For running work require selection through the last required mutation. Result-bearing settlement needs a validated selected terminal recipe. Non-judgment failures retain the sanitized cause. |
| `LifecycleFact::acknowledge(&self, receipt)` | Issue a `Published` containing only the exact execution key, lifecycle version and accepted identity. |

Never expose a public unchecked constructor for `Selection`, `Activation`,
result-bearing `Disposition` or `Published`. An adapter supplies facts about
IO. A fabricated receipt from a compromised host is outside this Rust type
guarantee. No lease token goes into a durable history record or log.

## 6. Evaluator boundary

`ActionExecutor`, `CheckExecutor` and `Checkpoints` are internal
cross-crate Vala contracts. Never require them on a server type. The
concrete Vala dispatcher implements the first two and owns lazy executor
construction. `RunState` implements the third. `EvidenceReader` and
`TraceSource` are scoped infrastructure operations consumed directly
through the same execution context.

The [current graph walker](../../../../crates/vala/vala-verify/src/blocks/engine.rs#L268)
stores multiple trait objects. The [existing executor and checkpoint methods](../../../../crates/vala/vala-verify/src/blocks.rs#L408)
use `async_trait`. Move to a concrete bound executor type and a concrete
checkpoint type in `vala-verify-eval`. Do not put a trait object or boxed
future behind the new signature. Keep the graph algorithm independent of
the recording and queue types. Use the same evaluator instantiation for
both modes, with an absent checkpoint handle for direct execution.

```rust
pub trait ActionExecutor: Send + Sync {
    fn execute(&self, call: BlockCall<'_, Action>)
        -> impl Future<Output = Result<ActionOutput, BlockError>> + Send;
}

pub trait CheckExecutor: Send + Sync {
    fn execute(&self, call: BlockCall<'_, Check>)
        -> impl Future<Output = Result<CheckOutput, BlockError>> + Send;
    fn drift(&self, id: &TaskId, check: &DriftCheck) -> DriftObservation;
}

pub trait TraceSource: Send + Sync {
    fn fetch(&self, trace: TraceId, deadline: Duration)
        -> impl Future<Output = Result<Arc<Vec<SpanRecord>>, TraceUnavailable>> + Send;
}

pub trait EvidenceReader: Send + Sync {
    fn read(&self, source: EvidenceSource<'_>)
        -> impl Future<Output = Result<Retained<EvidenceBytes>, ResourceError>> + Send;
    fn extract(&self, source: ExtractionSource<'_>)
        -> impl Future<Output = Result<Retained<ExtractedData>, ResourceError>> + Send;
    fn admit(&self, slots: &BTreeMap<SlotName, InputSlot>,
             evidence: &Arc<BTreeMap<SlotName, InputDeclaration>>)
        -> impl Future<Output = Result<(), EngineError>> + Send;
    fn select(&self, card: &CardRef, path: Option<&str>)
        -> impl Future<Output = Result<Vec<String>, BlockError>> + Send;
    fn validate(&self, citations: &[&Citation])
        -> impl Future<Output = Result<Vec<Option<String>>, BlockError>> + Send;
    fn consumed(&self) -> BTreeMap<SlotName, InputDeclaration>;
}
```

Dispatch the two `execute` methods by their owning trait inside Vala.
The dispatcher matches the declared block and calls the appropriate
concrete Agent, code or extraction implementation. Give the Agent adapter
typed Agent entry points instead of requiring a dummy drift implementation.
The dispatcher converts a drift check to a scoring request and passes
the observation to evaluation. No host function selects a check kind.

`EvidenceSource` identifies an exact authorized Artifact or pinned File.
`ExtractionSource` selects authorized media or the pinned PR input. Keep
[blocking extraction](../../../../crates/wyrd/wyrd-server-verification/src/hosted/evidence.rs#L1290)
on the existing blocking pool with its byte charge. Vala chooses the
operation, shapes the result and validates citations. Existing result
collections move. Keep provider media conversion in the Agent adapter.
Use one evidence backing. No new per-block handle or executor registry.

```rust
pub trait Checkpoints: Send + Sync {
    fn begin(&self, producer: &Producer) -> Result<(), CheckpointError>;
    fn forget(&self, producer: &Producer, spent: u32) -> Result<(), CheckpointError>;
    fn spent(&self, producer: &Producer, count: u32);
    fn settle(&self, producer: &Producer, value: Retained<InvocationSettlement>)
        -> Result<(), CheckpointError>;
    fn control(&self, decision: &ControlRecord) -> Result<(), CheckpointError>;
    fn reached(&self, approval: &ApprovalOccurrence) -> Result<(), CheckpointError>;
    fn waits(&self, waits: &[InputWait]) -> Result<(), CheckpointError>;
}
```

All checkpoint calls are synchronous local transitions. Preserve the
[current short critical section](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L969-L990)
for concurrent fanout. Record the mutation and charge atomically or leave
both unchanged. Never clone the cumulative state. A repeated unchanged wait
or approval adds no fact. Keep the existing infallible tool-spend hook.
Reserve its bounded update before dispatch and latch any terminal writer
failure so the next dispatch or barrier fails closed. Do not block the
callback. The background writer alone performs IO. Only lifecycle barriers
wait for selected progress.

## 7. Failure and retry contract

These are internal classifications. Preserve the existing public Wyrd
error catalog, sanitized causes and [response mapping](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L828-L871).
The host reports observed facts. The engine owns logical retry and budget
policy. Existing writers own bounded transport retries of identical work.
Do not nest independent retry loops for the same outstanding operation.

| Boundary | Required outcomes and action |
|---|---|
| `Pressure`, `PrepareError` | Distinguish temporary capacity, permanent limit, denied or revoked, invalid input, evidence unavailable, missing SYSTEM and expired deadline. Preserve the original direct error. Queued temporary pressure defers without another effect. Permanent exhaustion uses reserved terminal capacity. |
| `CheckpointError` | Lost authority, failed writer, limit or invalid transition stops new work. A selection failure cannot be interpreted as an inconclusive judgment. |
| `AppendError` | Distinguish definitely refused, temporary pressure and unknown custody. Retry only unchanged identity and bytes while eligible. Never select on uncertainty. |
| `ReadError` | Distinguish transient unavailability, query resource exhaustion and denied access. The codec distinguishes hidden tail, unsupported version and corruption. Never run from a shorter prefix. |
| `QueueError`, `WriteError` | Separate definite no-write, lost claim, rejection and unknown commit. For unknown selection or settlement reconcile before further dispatch. For an unknown clear rely on the versioned sweep. Never blindly repeat a new claim after an uncertain transaction. Keep any orphan bounded by its original lease. |
| `ExecutionError`, `AdmissionError`, `WorkerError` | Preserve typed caller refusal, conflict, overload, timeout and unavailable outcomes. A lost admission reply does not prove rollback. Per-claim faults stay local. Worker errors are supervisor-level failures only. |

## 8. Integration agreement

The verification workstream owns these definitions, domain types, the
in-memory backend and contract scenarios. The host workstream owns the
concrete adapter implementations, supervisor, routes and production test
bindings. Adapter types stay outside the Vala manifests. Make the
declarations, checked constructors and executable in-memory examples the
first step of engine extraction. Both adapters use the same definitions. No permanent second implementation of the engine,
temporary interface copies or coupling to a planned server package.

A change to an interface goes through its Vala owner and updates both
implementations in the same change. Changes inside an existing adapter
require no Vala edit when the contract is preserved.

## 9. Approval tests

Run one behavioral contract suite with in-memory resources and the real
adapters. Share generic assertion functions through the existing test
infrastructure. Keep the standalone engine suite independent of server
fixtures. The production suite must use real storage and the actual worker
trigger. Fail explicitly when a prerequisite is absent.

| Proof | Regression that fails it |
|---|---|
| Run a graph without Agent blocks | Agent initialization, a model call or Agent session allocation occurs. |
| Execute an Agent turn, one tool and a follow-up turn | A turn creates a second graph attempt, repeats an accepted tool action or bypasses the scoped gateway. |
| Construct the engine with an infrastructure-only host | The host must match an action or check, import an Agent executor, construct a tool session or hold graph state. |
| Bind an Agent that declares Python on a host lacking that operation | The first model request runs, an undeclared substitute runs or the same host refuses a model-only Agent. |
| Run an Agent with no tools, then a Python tool | The first reserves a worker or workspace, the second bypasses the pool, or either leaks permits. |
| Revoke access between model and tool, then reclaim under a new lease | A disallowed invocation runs, the approval context crosses tenants, or a stale completion changes selected history. |
| Resume after compaction and a File publication | Wrong next prompt, a second accepted publication, changed arguments accepted under the same call ID, or a substituted File. |
| Direct with a stalled writer and available capacity | Failure to return a verdict before unblocking the writer, any queue call, extra warm coordination statement or more than one logical reservation. |
| Exhaust recording capacity, then release it | Waiting for a drain, any model or tool call on refusal, partial staging, leaked capacity on cancellation or failure to admit the next eligible call after drain. |
| Fail delivery after a direct verdict | A changed response, missing loss accounting after retries exhaust or a charge left after drain. |
| Drop the submit receiver after staging, interrupt before and after ACK, replay the key | Activation without custody, early 202, a second identity, reset progress, duplicate cursor advancement or lost committed work. |
| Race selection, expiry and reclaim with a stale peer and a lost reply | A loser advances, another valid row fails, wrong digest accepted, unconfirmed work dispatched or a lock held across IO. |
| Recreate the engine using only durable bytes and the claim | A hidden tail triggers work, the selected model answer runs twice, a wait disappears, or terminal replay changes the result. |
| Cancel while publishing, then deliver an earlier ACK | A losing judgment appears, dispatch repeats or a newer pending version clears. |
| Saturate the writer and cancel during held host work | Compute starvation of renewal, escaped memory charge, unbounded pending bytes or double release. |

At the Scribe adapter only, independently exhaust the item allowance and
the byte threshold. With space for just one of the two current items,
assert neither is staged. With room for both, check both records and
recovery of capacity after drain. Engine tests use only admitted or full.

For the interface cost comparison use the same concrete adapter, same
inputs, same compiler settings and same allocator in both call paths.
Compare a direct concrete call with the generic call after optimization.
Inspect the instantiated call sites for indirect calls, allocator calls
and future size, including the enclosing task. Count allocations, copied
payload bytes, new tasks, channel sends, lock acquisitions and waits at
equal work. Require **zero added by the boundary**. An inlined call can
still enlarge a task enough to allocate. Check the actual hosted path,
including existing [boxed scheduler work](../../../../crates/vala/vala-verify/src/blocks/engine.rs#L1188).
Report those existing costs separately. No blanket promise of zero
allocations for a graph.

Verify [statement and wait budgets](handoff.md#statement-and-wait-budgets)
at 1 and 50 items with positive controls. Preserve the [build acceptance
criteria](engine.md#evidence-of-success). Keep heavy folding, encoding and
classification in concrete methods so host generics do not replicate
those algorithms. Compare focused build timings and binary size. Runtime
throughput remains unverified until measured under the [existing performance
agreement](handoff.md#l1-verification-benchmark).
