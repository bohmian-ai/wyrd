# Run the verification engine with or without a server

Status: finalized

A developer can run a pinned Verifier directly, submit it to a queue and
resume from a checkpoint in a fresh engine using in-memory resources. A hosted
caller uses the same engine through today's routes. The caller sees the
same judgment, ordered detail, evidence, errors and execution identity
rules. Changing a graph rule or testing a retry no longer needs a server.

This is [change 1](../../../initiatives/verification-engine/roadmap.md).
The [shared design](../../../initiatives/verification-engine/design.md#who-makes-each-decision)
sets the four crate boundaries. This change moves the decisions behind
those boundaries while preserving the production checkpoint protocol.
The [architecture](../../../../architecture/wyrd-design.md#L2620-L2641)
defines ownership. Its selected-history protocol takes effect in
`verification-storage`. The current recovery and delivery rules below
describe the transition only.

## First working path

Run the existing `answer-is-one` Assert with inputs 1 and 2 through
`VerificationEngine::execute` using in-memory resources. The real graph
returns passed and failed respectively. Route the hosted Assert through
the same code. The [existing HTTP journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L1890)
checks the requirement, subject and Verifier identities, audit, absence
of queue work and zero warm SQL. Use the general direct path for both
inputs. The host supplies no verdict. Acceptance also requires queued and
delegated work below.

## Move decisions to their owners

Today [the graph](../../../../crates/vala/vala-verify/src/blocks/engine.rs#L268)
is named `VerificationEngine`, but the [service](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L708)
and [runner](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L514)
control its lifecycle. The [host](../../../../crates/wyrd/wyrd-server-verification/src/hosted/blocks.rs#L557)
chooses block executors. The [current crate](../../../../crates/vala/vala-verify/Cargo.toml)
builds graph tests alongside Arrow, Drift, Skald and providers. Split by
what must change and compile together.

| Owner | Responsibility in this change |
|---|---|
| `vala-verify` | Own the one process handle `VerificationEngine`, direct and queued lifecycle, per-execution dispatcher, claim-local `RunState`, budgets, retry decisions, checkpoint flushing and terminal delivery decisions. Compose the three crates below. |
| `vala-verify-eval` | Move the existing graph walk, scope, readiness, attempts, fanout, approval waits, assertions, operators, trace and citation checks, tool accounting and ordered judgment here. Own `ActionExecutor`, `CheckExecutor` and synchronous in-memory `Checkpoints`. |
| `vala-verify-history` | Own conversion between the current checkpoint value and restore state for both execution and inspection. Reuse [ExecutionState](../../../../crates/wyrd-spec/src/verification/state.rs), its existing format checks and stable revision identities. Keep physical rows and storage readers in the adapter. No dependency on evaluation or Agent. |
| `vala-verify-agent` | Depend on evaluation and Skald. Bind declared capabilities, convert provider media, prompts and answers, and adapt session turns. Keep one implementation of schema-based verdict conversion shared by code and Agent checks. Skald renders prompts and drives model, tool and compaction turns. |

Keep public wire types in `wyrd-spec`. Migrate Rust consumers in place,
including [foundation metrics](../../../../crates/wyrd/wyrd-server-foundation/src/metrics.rs#L90),
[GitHub extraction](../../../../crates/wyrd/wyrd-server-github/src/extraction.rs#L21)
and test fixtures. Let consumers needing only a metric or block error
depend on its lightweight owner. Remove superseded entry points and
duplicated routing as each caller moves. No compatibility aliases.

## Host contract

Construct one engine per process from the three Vala-owned contracts.
Implement them with the split host and with in-memory resources. Use one
production engine in both settings. The in-memory host stores actual
checkpoint values and receipts so a fresh engine cannot reuse live state.

| Contract | Vala decides | Host performs |
|---|---|---|
| `ExecutionResources` | Select declared actions and checks, bind inputs and tools, apply deadlines and interpret typed results. | Resolve authorized pins, check permissions, supply cancellation, capacity, Files, traces, workspace, Python, gateway and tools. Supply authorized Drift windows scored by `vala-drift`. |
| `VerificationRecording` | Choose what must be recorded, when to flush, and whether a reply permits progress or redelivery. | Reserve and transfer direct records, stage queued inputs, read checkpoint values, encode physical rows and acknowledge actual Scribe writes. |
| `VerificationQueue` | Decide claim processing, retry, defer, park, release and terminal transition. | Reserve admission, perform the batched handoff, claim and renew under PostgreSQL time, enforce lease tokens, commit and report actual outcomes. |

The host calls `execute`, `submit` and `run_worker` on the engine.
Keep [supervision](../../../../crates/wyrd/wyrd-server-verification/src/runtime.rs),
[the claim loop shared with Operators](../../../../crates/wyrd/wyrd-server-verification/src/claims.rs)
and [lease renewal](../../../../crates/wyrd/wyrd-server-verification/src/leases.rs)
in the server. The queue adapter drives the existing loop with the engine's
per-claim operation. Preserve tenant fairness, bounded claim permits,
batched settlement and wakeups. Keep schedule, group and PR selection,
Operator delivery, baseline fitting and GitHub delivery with their owners.
They supply triggers or consume committed outcomes. Never pass SQL rows,
server state or concrete outboxes into Vala.

### Execution boundaries

- Keep one dispatcher for code, extraction, Agent, Drift and publications.
  Move [Arrow sample handling and scoring](../../../../crates/vala/vala-verify/src/blocks/drift.rs#L76-L110)
  to `vala-drift`. Return the existing [wire report](../../../../crates/wyrd-spec/src/verification.rs#L330-L350)
  with provenance or the missing-data reason. Evaluation maps those values
  to the judgment. Preserve pre-scored precedence, Custom nulls, unavailable
  baselines and unscored results without another fetch or serialization pass.
- Construct an Agent executor only on first use. A model-only check requires
  no Python worker. Check required tools before model spend. Reuse Skald's
  `WyrdGatewayCaller` from the server. Implement `SessionMemory` against
  queued state in Vala, preserving the [compaction restore rule](../../../../crates/wyrd/wyrd-server-verification/src/hosted/session.rs#L45).
  A model turn never resets a graph attempt or its tool budget.
- Preserve the [accepted authority](../../../../architecture/wyrd-security-posture.md#L165-L187)
  and attribution across retries. Enforce every protected action, including
  Python tool calls, within that ceiling. Preserve independent principal
  cancellation and [current source revocation](../../../../architecture/wyrd-security-posture.md#L997-L1009).
  SYSTEM grants no extra permission. Stage audits asynchronously. Keep
  resource handles, evidence, call receipts and workspace state isolated
  per execution. A reused call ID cannot substitute different arguments
  or a same-digest File.

The [general execution description](../../../../architecture/wyrd-design.md#L2812-L2820)
mentions current grants. For this extraction follow the narrower security
contract above. Grant edits apply to the next accepted run. Principal
cancellation and live source checks remain independent. This distinction
prevents a new grant lookup on every tool call.

## Behavior through the extraction

**Direct.** Measure the deadline from request arrival. Preserve target
resolution, exact authorization, refusal ordering and ingress checks. The host
checks direct eligibility on the existing cached path. A warm call issues
zero PostgreSQL statements and no recovery read. A cold target lookup
uses the existing shared read-through. Tighten the deadline only by the
Verifier's limit. No queue or checkpoint state is constructed.

Before effects, make one nonblocking recording reservation. The adapter
reserves input and result together. Exhaustion returns the existing staging
error. Backlog alone never blocks execution. Split declared evidence from
engine-added evidence, stage the original input and detailed result with
its summary, and return the compact response without a durability wait.
Transfer the reservation once or release it on exit. Preserve retry and
loss accounting. Disconnect stops new work.

**Admission.** Preserve keyed request identity and the existing
[acknowledged handoff](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs#L73)
for manual, scheduled, group and PR inputs. Reserve queue capacity before
staging one owned input. Only its Scribe acknowledgement releases the
reserved continuation to the batched writer. Once staged it survives
disconnect. Only committed admission returns `202`. Same-key retries of
the same request return the original ID. Changed content conflicts.
Preserve trigger-specific atomicity, refusals and unclaimable reservations.

**Claim and recovery.** Resolve the target in the existing claim
transaction. Keep missing SYSTEM and refused targets distinct. Use the
remaining time and age returned by the claim, including target loading
and handoff time. A first claim starts fresh. Reclaim and inspection keep
the [current newest-readable checkpoint semantics](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L615).
No readable revision means fresh state today. A failed read or incompatible
format follows its existing error path. Restore recorded decisions before
testing exhaustion. Do not claim protection against a hidden newer revision
until the later storage switch.

**Progress and settlement.** Graph transitions mutate memory synchronously.
Coalesce changes behind one outstanding cumulative snapshot per claim.
Keep encoding on the existing bounded CPU lane. No lock crosses an await.
Preserve approval wake rechecks, deferred evidence, tool spend, exact File
receipts and frozen choices. Flush required state before retry, defer,
park or settlement. Temporary capacity pressure defers without spending a
retry. Retained work keeps its spend. Preserve current attempt limits.

Release compute after started work drains. Hold the claim and renew through
[checkpoint and result acknowledgement](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1740)
and fenced settlement. Redeliver a recovered selected result with the same
ID, times and detail. Never rerun a recorded terminal decision. Lease loss
stops new effects and stale settlement. On shutdown stop claiming, drain
within the existing grace and release abandoned work. Preserve pending
delivery, terminal failure, cancellation and timeout semantics. Keep
phase metrics, trace attribution and downstream dispatch tied to the
same outcomes.

## Compilation and cost

Keep generic code at the points that call the host. Pass concrete domain
values or borrows into non-generic methods for envelope validation, graph
transitions, citation checks, checkpoint conversion and prompt or verdict
mapping. Keep orchestration policy that needs no host type non-generic too.
Avoid propagating resource type parameters across the graph or one large
generic async state machine. Use concrete futures for new calls. Preserve
existing Skald boundaries. Require the [interface cost limits](../../../initiatives/verification-engine/design.md#who-makes-each-decision)
without new tasks, type erasure, locks or copies to bridge crates.

**Shared memory.** Retain the [existing byte charge](../../../../crates/shared/wyrd-runtime/src/resources.rs#L201)
with each owned buffer. The [process manager](../../../../architecture/wyrd-design.md#L3035-L3048)
and resource policy stay in the host. Evaluation can transfer or merge
the charge and release it on drop, including when cancelled work drains.
Keep direct `wyrd-runtime` use limited to that accounting. Do not pass a
workload manager into graph code, wrap the charge in a new trait or create
another ledger. Reuse the [fanout accounting test](../../../../crates/vala/vala-verify/src/blocks/engine/tests.rs#L5872).
A shared runtime edit can still invalidate consumers.

**Compile boundary.** For each of the four packages inspect
`mise exec -- cargo tree --locked --edges normal -p <package>`
separately from dev features. Reject direct or transitive `wyrd-sql`,
`wyrd-server`, `wyrd-server-*` and persistence implementation dependencies.

Evaluation and history must each build without the other, lifecycle,
Agent, `vala-drift`, Arrow or any Skald execution, prompt rendering, tool,
cache or provider runtime crate. Only the Agent adapter needs direct
Skald dependencies. Keep provider media, tool bindings and schema adapters
there. The evaluator owns provider-independent citation and spend rules.
Agent has no edge back to lifecycle or history.

The only Skald package permitted in the normal evaluation and history
graphs is `wyrd-skald-spec` through [`wyrd-spec`](../../../../crates/wyrd-spec/Cargo.toml#L29).
Neither crate declares it directly. [Verifier definitions](../../../../crates/wyrd-spec/src/card/verifier/mod.rs#L726-L742)
and [execution inputs](../../../../crates/wyrd-spec/src/verification/execution.rs#L88-L99)
already use its response and media formats. [Checkpoint state](../../../../crates/wyrd-spec/src/verification/state.rs#L19-L29)
retains these execution contracts. Keep one representation. Do not add
provider request or response types to evaluator or history interfaces.

**Contract ownership.** Keep the four verification crates and the existing
`wyrd-spec` → `wyrd-skald-spec` dependency. Keep one definition of each
wire type and its validation. A Verifier can embed an [Agent](../../../../crates/wyrd-spec/src/card/verifier/mod.rs#L609-L613)
with a [compiled Prompt](../../../../crates/wyrd-spec/src/card/agent.rs#L615-L630).
A split of media and response formats alone leaves that path intact.
`wyrd-runtime` also [depends on the same contracts](../../../../crates/shared/wyrd-runtime/Cargo.toml#L19).
A separate verification type hierarchy would require moving or translating
the graph, execution state, identities and shared error contracts. Avoid
duplicate representations, feature switches and a fifth verification crate.
Changes to shared [provider wire types and conversions](../../../../crates/skald/skald-spec/src/lib.rs#L5-L34)
can still invalidate evaluation and history.

**Skald accounting.** Move the [model-specific input
token estimator](../../../../crates/skald/skald-spec/src/context.rs#L191-L210)
and its model tables to `wyrd-skald-providers`, where [provider counting](../../../../crates/skald/skald-providers/src/trait_.rs#L43-L62)
already lives. Keep usage values, request fields and reserved-output access
in the contract crate. Keep compaction policy in Skald Agent. Use the same
estimator from provider defaults, [runtime](../../../../crates/skald/skald-runtime/src/provider.rs#L51-L66)
and mocks. Preserve exact counts, unsupported-input errors and provider
overrides. Move existing accounting tests with the logic. Relocate the
[public input-count and context-usage calculations](../../../../crates/skald/skald-spec/src/request.rs#L270-L303)
and update their Rust callers together. Keep `reserved_output_tokens`
on the request. Preserve serialized data and keep providers out of the
contract crate's dependencies.

At `b7d5b33d7`, `cargo tree --workspace --locked --edges normal --invert`
shows 61 other workspace packages reaching `wyrd-skald-spec`, 57 reaching
`wyrd-spec` and 20 reaching `wyrd-skald-providers`. Commit `76348562a`
changed just the estimator. Use that edit as the review example. An
estimator-only change should leave both contract crates, evaluation and
history fresh. These counts describe dependencies, not recompilation
times. [Cargo's timing guidance](https://doc.rust-lang.org/cargo/reference/timings.html)
explains how to identify blocked builds. [Arrow's crate layout](https://docs.rs/arrow/latest/arrow/#crate-topology)
illustrates separating reusable data definitions from implementation crates.

**Focused test isolation.** As each package joins the workspace, add it
to [Hakari configuration](../../../../.config/hakari.toml). Change 1 adds
exactly these two exclusions.

```toml
[final-excludes]
workspace-members = ["vala-verify-eval", "vala-verify-history"]
```

Preserve the existing traversal exclusions and all other members' settings.
[Hakari](https://docs.rs/cargo-hakari/latest/cargo_hakari/config/index.html#final-excludes)
still considers their dependencies when computing the workspace feature
union. They omit the generated `workspace-hack` dev dependency, which
otherwise brings Arrow, DataFusion and Parquet into their own unit tests.
[Cargo](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#development-dependencies)
does not propagate dev dependencies of dependencies. No exemption is
needed for `wyrd-spec` or `wyrd-runtime` to isolate these two test builds.

Use Hakari to manage the manifests and regenerate its output. Run
`mise run check:workspace-hack`. Inspect each package separately with
`mise exec -- cargo tree --locked -p <package> -e normal,build,dev`
and run its affected unit tests. Require no path to `workspace-hack`,
Arrow, DataFusion, Parquet, the server or Agent execution. Keep hosted fixtures with the host.
Combined test runs can still build those dependencies for other packages.
The tradeoff is that a focused test can compile a different set of shared
dependency features. Report any extra rebuilt units with the build evidence.

**One build diagnostic.** Inspect one `cargo build --timings` report from
the ordinary [server build](../../../../mise.toml#L1366-L1380) with the same
packages, features and environment when it compiles the affected crates.
Record which units rebuilt, which work serialized behind
`wyrd-server-verification` and where the long units live. A cached unit
supplies no timing evidence. Investigate a long host unit against the
generic call sites. Move leaked verification logic to its owner. A single
report cannot isolate monomorphization cost or establish a speedup.
The host appearing on the critical path alone does not fail acceptance.
[Matched build targets](../../../initiatives/verification-engine/design.md#required-benchmarks)
remain at rebuild closeout.

**Execution cost.** Inspect the optimized call path and enclosing future for added
allocation, copying, serialization, scheduling or dispatch. Account for
every moved PostgreSQL, Scribe, object storage or Vault wait. Add none.

## Acceptance and rollout

Move each caller with its implementation. At each integration point one
owner executes the graph and one writer records each outcome. No shadow
execution or storage cutover. Use the [agreed delivery model](../../../initiatives/verification-engine/design.md#integration-activation-and-release).
Keep `main` usable throughout. Release remains separate.

Reuse existing proof wherever it already exercises the boundary. The
following observations define acceptance across the change. Run only
the checks affected by each slice.

| Observation | Smallest useful proof |
|---|---|
| Evaluation and history build independently | Check the [normal and test dependency graphs](#compilation-and-cost) for each crate and verify Hakari configuration. A provider-only estimator edit leaves both crates and the shared contracts fresh. |
| The engine works without a server | Run the direct Assert and a queued execution through in-memory resources. Drop the engine after an acknowledged checkpoint. Resume with only stored values and a fresh claim. Verify the same next action, remaining spend and ordered outcome, with no duplicate completed action. |
| Hosting preserves caller behavior | Reuse the [route journeys](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs) for cold and warm calls, held recording, refusals, keyed replay and conflict. Keep existing SDK, CLI and MCP contracts. |
| Ownership survives real failure | Reuse [runtime journeys](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs) for admission, fencing, lost result acknowledgement and shutdown. Check identical selected result and disposition, including the final attempt. |
| Delegated work stays scoped | Move the relevant owner tests. Reuse [durable work](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work.rs) and [hosted compaction](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_hosted_compaction.rs) for actual tool and session recovery. Preserve authority denial before external effects. |

No new HTTP request, read query, wire shape, migration, storage format,
publisher, retention policy or feature switch. Incremental replay, the
two-table switch, retirement and throughput work belong to later changes.
No verification benchmark, new baseline or full-repository gate here.
