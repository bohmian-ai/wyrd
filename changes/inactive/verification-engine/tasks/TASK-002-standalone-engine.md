---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-verification-engine
spec_revision: 7
requirements: [VE-01, VE-25, VE-27, VE-28, VE-29, VE-30]
depends_on: [TASK-001]
---

# Run one verification engine with either host

[Run only affected checks](../acceptance.md#task-verification-scope) for moved Vala owners, changed host adapters and their callers, dependency edges and build probes.

Use 001’s pinned inputs, authority cases, fault controls and build samples.
Today replacing the database still leaves executor routing and recovery in
the server. Move those decisions into Vala while keeping the current
snapshot and delivery behavior for this extraction. Measure that change
before introducing incremental storage. Follow [the removal map](../design/engine.md#refactor-by-responsibility)
and [interfaces](../design/interfaces.md). Their Rust spellings are guidance.

## 1. Compose the engine without server code · VE-27, 28, 29

Start with one direct Assert using the real evaluator and in-memory
resources. Make a queue call fail the check. Move each lower owner with
its callers and focused tests, then move lifecycle and wire both hosts.
Keep the current storage behavior until 003.
Update workspace and package manifests, lockfile, Hakari and all callers
together. Moving the server runner intact would import the application
state. Keeping all modules in one package would retain provider and Arrow
builds in focused graph tests.

| Owner in `crates/vala/` | Responsibility and source |
|---|---|
| `vala-verify` | One process `VerificationEngine` with direct execution, submission and worker operations. Move decisions from `runtime/control/service.rs`’s `run_direct`, `runtime/{runner,engines,state}.rs` and `hosted/blocks.rs`. Construct one execution-local dispatcher and queued `RunState`. Introduce the pending publisher with 005. |
| `vala-verify-eval` | Move `vala-verify/src/blocks/engine.rs` to `Evaluator` with scope, walk, indexes, assertions, operators, JSON path, trace, checks, citation rules, errors, tool accounting and outstanding host work. Own `ActionExecutor`, `CheckExecutor` and `Checkpoints` from `blocks.rs`. Derive readiness from typed state. |
| `vala-verify-history` | Extract current synchronous decoding and reconstruction from `runtime/{state,inputs,results}.rs`. Reuse `wyrd-spec/src/verification/{state,execution}.rs` data. Keep physical Arrow transport in adapters. Supply real codec and recovery tests now, with the incremental format following in 003. |
| `vala-verify-agent` | Move `blocks/{agent,transform}.rs` Agent binding, provider media conversion and guard, prepared schema use and verdict conversion. Depend on evaluation contracts and Skald. Keep evidence admission, selection and citation semantics in evaluation over the same scoped store. |

The entry crate consumes all three lower packages. No reverse edges or
evaluation ↔ history dependency. The server imports the entry contracts,
never Agent executors. Keep Skald’s existing `WyrdGatewayCaller` and
`SessionMemory`, model and tool loop, Prompt rendering and compaction.
Move the queued session bridge from `runtime/hosted/session.rs` to lifecycle.
Do not encode caller handles, workspace paths or credentials.

### Bind the production host

Compose production resources once in `server/boot/mod.rs` with the split
`runtime/runtime.rs` owners `Verification` and `VerificationRuntimeBuilder`.
Keep role assignment, `VerificationState`, GitHub callback binding and
shutdown with the host.
Use concrete dispatch and `Send` futures with borrowed inputs, transferring
charged ownership only for retained work. Keep heavy algorithms concrete.

- `ExecutionResources` supplies verified authority, preparation, shared
  memory and compute, deadlines, cancellation and lazy scoped operations.
  Routes pin and authorize, audit each decision and map errors. A scope
  neither starts a worker nor resolves every tool.
- `VerificationRecording` reserves and stages direct records, stages
  charged roots with their queue slot and supplies append, read and receipt
  facts. `VerificationQueue` owns bounded admission, claim, renewal,
  release and completion IO through `runtime/{submissions,claims,leases,completions}.rs`.
  Vala chooses which operation to request. Extend both hosts together
  for selection and pending publication in 003–005. No placeholder
  successful methods or parallel orchestration.
- Preserve `outbox/scribe_outbox.rs` and existing grouped lanes. Keep the
  charged record and ACK types in `outbox/records.rs` below the verification
  adapter. Never import the host adapter into the outbox. Keep
  authority, storage, SQL and route errors outside the engine. Distinguish
  denial, missing SYSTEM, invalid input, temporary pressure, deadline,
  cancellation, permanent failure, lost ownership and uncertain IO per
  [failure rules](../design/interfaces.md#7-failure-and-retry-contract).
  Only Vala spends retries. Isolate per-claim failure from supervisor failure.

### Resume the same graph on each host

Move existing tests with their owners. Reuse 001’s graph and expected
outcome on both hosts. Run direct with the queue forbidden. For queued
work discard live state after a recorded answer, then resume from the
claim and durable bytes alone. Match the next effect, budget, ordered
detail and identity without repeating the answer. The standalone host
controls IO, never the verdict or next step. It imports no server fixture.
Use the corresponding S1 and S3 paths for real IO. Leave incremental
history and its failure cases to 003–005.

## 2. Exercise scoped executors · VE-01, 25, 28, 29

Replace the server’s block match. Vala interprets source, arguments,
entrypoints, provenance, extraction, verdict and publication rules.
`runtime/hosted/{sandbox,evidence,tools,workspace,publications}.rs` retain
authorized IO, existing blocking extraction and shared pool operations.
Move fitted baselines and Arrow scoring from `blocks/drift.rs` to
`vala-drift`. Return a typed report or absence reason from a prepared
window without per-check IO. Retain pre-scored precedence, Custom null,
unready and unscored behavior.

Use the [executor isolation cases](../design/engine.md#executor-isolation-proof)
in the shared graph above. Keep the tested behavior at its owner.

- **Resources.** A non-Agent plan initializes no Agent. A model-only
  Agent runs with Python exhausted and no workspace. Missing declared
  capabilities refuse before model spend. Substitute the Python adapter
  without changing the graph.
- **Skald.** Count two turns around one authorized `code.run` as one
  graph attempt and one tool call. Verify model capacity is free during
  the tool. Use the production loop with a controlled model.
- **Host.** In the existing hosted publication and compaction journeys
  (`integration/pg_durable_verifier_work.rs`, `pg_hosted_compaction.rs`)
  interleave tenants and revoke one grant before a tool. Require denial
  and audit without leakage or effects. Check replay against the original
  File receipt, call ID and argument digest. Reject changed arguments,
  recheck authority and never repeat accepted work. Cancel with work
  outstanding and verify permits and workspace release only after drain.

Use the same compacted prompt and receipt in 003–004. Keep existing
Drift scoring checks in `vala-drift`. The Bifrost journey covers only
the prepared window and returned report where that binding changes.

## 3. Check the cost of extraction · VE-27, 29, 30

Trace the root dependency and the foundation metrics and GitHub
extraction imports of `vala-verify`. Remove unused edges and route
narrow consumers of the graph metric or `BlockError` to their owner
without pulling the lifecycle or provider runtime through shared hosts.
Inspect resolved normal and test graphs separately. No verification package
imports server or persistence implementations. Keep provider runtime,
Arrow and DataFusion out of normal evaluation and history builds. Preserve
schema-only Skald dependencies and account for dev `workspace-hack`.
Regenerate with the repository Hakari tools and check the dependency gates.
Repeat 001’s build protocol and apply [build acceptance](../design/engine.md#evidence-of-success)
at extraction, recording binary size, rebuilt units and unmatched rows.

### Isolate the cost of each interface

Reuse the [optimized comparison](../design/interfaces.md#9-approval-tests).
Pair a concrete call and its generic equivalent on the same adapter and
inputs under the same release settings and allocator. Use resource access,
record staging and queue handoff from the two journeys above. First match
outputs and completed work. Inspect the optimized call sites for indirect
calls and compare future and enclosing task sizes. Count allocations,
payload bytes copied, serialization passes, spawns, sends, locks and waits
over the same operations. Keep existing scheduler and Skald boxing in both
paths. Record both values and the delta per boundary. Any added operation
fails. Trace size growth through the enclosing allocation. Source signatures
or total process throughput alone cannot establish the delta.

Pass both adapters and this comparison to 003. Repeat only where a
later task changes a measured path. In 008 reuse matching results and
measure the remaining hosted calls.

[Spec](../spec.md) · [Control commands and evidence conventions](../acceptance.md)
