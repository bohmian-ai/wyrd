---
id: SPEC-verification-runtime
revision: 1
status: approved
---

# Run verification independently of the server

Today the server chooses executors and drives retries. A developer needs
the host to exercise those decisions. After this change the same Vala
engine runs direct and queued work with either in-memory resources or
the production host. A developer can resume an execution in a fresh
engine. Hosted callers keep their results, evidence and failure behavior.

This is [change 1](../../initiatives/verification-engine/roadmap.md) of the
rebuild. The [finalized design](design/notes.md) covers the engine split,
the Skald Rust API move and focused test isolation. Approval covers all
three. No material design decision remains open.

## Execution and ownership

### REQ-001 — One engine and four owners

The host constructs one `vala-verify::VerificationEngine` per process.
It calls `execute`, `submit` and `run_worker` through the same production
implementation used outside the server. Inspect the [execution boundary](../../../architecture/wyrd-design.md#L2620-L2641)
at the actual route, worker and inspection callers.

| Crate | Required owner |
|---|---|
| `vala-verify` | Compose the other three crates. Own admission order, execution-local dispatch, claim-local state, budgets, retries, flushing and settlement decisions. |
| `vala-verify-eval` | Own the graph walk, readiness, fanout, attempts, approval waits, native checks, trace and citation rules, tool spend and ordered judgment. Own `ActionExecutor`, `CheckExecutor` and synchronous `Checkpoints`. |
| `vala-verify-history` | Convert cumulative checkpoint values to and from the existing [execution state](../../../crates/wyrd-spec/src/verification/state.rs). Use one decoder for recovery and inspection. |
| `vala-verify-agent` | Depend on evaluation and Skald. Bind declared capabilities, adapt media, answers and sessions, and keep one schema-based verdict conversion for Agent and code checks. |

Both hosts implement Vala's [three contracts](design/notes.md#host-contract).
`ExecutionResources` supplies authorized operations and capacity.
`VerificationRecording` provides reservations, physical reads and writes
and their receipts. `VerificationQueue` performs admission, claims, renewal
and fenced commits. The server retains routes, authority, infrastructure,
supervision and the [claim loop shared with Operators](../../../crates/wyrd/wyrd-server-verification/src/claims.rs).
It supplies no graph verdict, executor choice or retry policy. No SQL row,
server state or concrete outbox enters Vala. Scheduling, group and PR
selection, Operator delivery, baseline fitting and GitHub delivery keep
their existing owners.

### REQ-002 — Direct caller parity

The first usable path runs the same pinned `answer-is-one` Assert through
the in-memory engine and [hosted route](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L1890).
Inputs 1 and 2 must respectively pass and fail with the same requirement,
Verifier and subject identities, ordered detail and fresh execution IDs.
Use the general evaluator. Preserve eligibility, authorization, ingress
and refusal ordering. The arrival deadline includes target loading and
can only tighten under the Verifier limit. Disconnect stops new work.

Before effects, [reserve input and result together](../../../architecture/wyrd-design.md#verification-progress-and-settlement)
in one nonblocking operation. Exhausted item or byte capacity returns
`VerificationStagingFull` immediately with no effects or partial staging.
Release or transfer once on every exit. With capacity available and
[delivery held](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L1988),
return the compact judgment without waiting for durability or visibility.
Stage the original input, detail with engine-added evidence and summary
asynchronously. Preserve retries and loss accounting. No queue or recovery
state may be created.

### REQ-003 — Recoverable admission

For manual, scheduled, group and PR work reserve queue capacity before
staging one owned input. Only [its Scribe acknowledgement](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L3753)
releases the continuation to the batched writer. Disconnect after staging
cannot discard that handoff. Only a committed admission returns HTTP 202.
[Retrying the same scoped key and content](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L492)
returns the same ID. Changed content conflicts and preserves the original.
Preserve schedule cursor and group generation atomicity, PR reservations
and refusals. A late acknowledgement cannot activate cancelled or refused
work. Observe committed identity and runnable state independently of the reply.

### REQ-004 — Resume from today's checkpoints

Resolve the target inside the claim transaction. A refused target retains
its error. Missing SYSTEM ends errored without writing state under another
identity. Charge loading and handoff against the original remaining time.
First claims start fresh. Reclaim and inspection use the [newest readable
revision](../../../crates/wyrd/wyrd-server-verification/src/state.rs#L615).
An empty successful read means fresh state. An unavailable read or
incompatible format defers. A rejected state change follows the existing
[retry rules](../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1950).

Graph transitions update memory immediately. Coalesce changes behind at
most one outstanding cumulative snapshot per claim. Encode on the existing
bounded CPU lane. Flush required state before retry, deferral, parking or
settlement. Preserve approval wake rechecks, deferred evidence, frozen
choices, attempts and retained spend. Capacity deferral consumes no retry.

Submit queued work through the in-memory engine, discard it after an
acknowledged checkpoint and resume with a fresh claim and stored values
alone. Compare the next action, remaining budget and ordered outcome with
uninterrupted execution. Count actual invocations to detect repeated
recorded work. A hidden newer revision remains a limitation of this protocol.

### REQ-005 — Terminal delivery and ownership loss

Restore recorded terminal decisions before checking exhaustion or expiry.
Drain started work before releasing compute. Keep the claim permit and
renewal through checkpoint acknowledgement, [durable result delivery](../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1740)
for a selected result and token-fenced settlement. Verify with real
PostgreSQL and Scribe that lost acknowledgement or restart redelivers the
same result ID, times and detail without another judgment, including on
the final attempt. A recorded failure stays terminal.

Lease loss stops new effects and stale settlement. Cancellation and
timeout produce no invented verdict. Shutdown stops claims, drains within
the existing grace and releases abandoned work. Preserve tenant fairness,
bounded claims, batched commits, wakeups, phase metrics, attribution and
downstream dispatch. Retain the [runtime journeys](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs)
that distinguish a committed outcome from an attempted write.

### REQ-006 — Scoped execution

Use one Vala dispatcher for code, extraction, Agent, Drift and publications.
Keep Arrow samples and scoring in `vala-drift`. Evaluation maps the
[typed report](../../../crates/wyrd-spec/src/verification.rs#L330-L350)
or missing-data reason to the existing verdict, detail and provenance.
Preserve pre-scored precedence, Custom nulls and unavailable baselines
without another fetch or serialization pass.

Construct Agent execution only on demand. A model-only check requires no
Python worker. Refuse missing required tools before model spend. Skald
owns prompting, model and tool turns and compaction. The host supplies
`WyrdGatewayCaller`. Vala restores queued turns through `SessionMemory`.
[Recovery after compaction](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_hosted_compaction.rs#L931)
must preserve the accepted continuation, attempt and tool budget.

Enforce [accepted authority](../../../architecture/wyrd-security-posture.md#L165-L187)
on every protected action, including Python tool calls. Grant changes apply
to subsequent admissions. Preserve principal cancellation and [live source
checks](../../../architecture/wyrd-security-posture.md#L997-L1009).
Denial sends no upstream request. Audit asynchronously. SYSTEM adds no
permission. Keep tenant, evidence and workspace isolation across retries.
[Publication replay](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work.rs#L2524)
must reuse the exact File receipt and reject changed arguments or a
same-digest substitute.

## Cost and build boundaries

### REQ-007 — No added hot-path cost

Per invocation or page, add zero HTTP requests, PostgreSQL or Bifrost
statements and sequential read waves. Warm direct execution has zero SQL
statements and zero recovery reads. A cold target miss shares one lookup
across concurrent callers. Use the route's cold statement capture as a
positive control for the warm observation. Match every moved PostgreSQL,
Scribe, object storage or Vault wait to its owner. Add no waits.

Keep generic code at host calls. Use static dispatch, concrete futures
and borrowed values. Keep heavy validation, graph transitions, citations
and conversions non-generic. Compare optimized calls to direct calls to the same
concrete implementation. The boundary adds zero allocations, payload
copies, serialization passes, virtual dispatches, tasks, messages, locks
or waits. Report enclosing future sizes in bytes to diagnose retained
state. Size alone has no pass threshold. No lock spans an await.
Reuse pools, prepared schemas and bounded lanes. Limit direct
`wyrd-runtime` use to shared accounting. Transfer [byte charges](../../../crates/shared/wyrd-runtime/src/resources.rs#L201)
with retained buffers exactly once through fanout, cancellation and drain.

### REQ-008 — Provider accounting

Move model-specific input counting, model tables and the public
[input-count and context-usage calculations](../../../crates/skald/skald-spec/src/request.rs#L270-L303)
to `wyrd-skald-providers`. Move the accounting tests with the logic.
Update the Rust callers in place so [provider defaults](../../../crates/skald/skald-providers/src/trait_.rs#L43-L62),
runtime and mocks use one estimator.
Keep usage values, request fields and `reserved_output_tokens` in the
contract crate and compaction policy in Skald Agent. Preserve serialized
data, exact counts, unsupported-input errors and provider overrides.
For an estimator-only edit, inspect the rebuilt units. The provider
crate must rebuild while `wyrd-skald-spec`, `wyrd-spec`, evaluation and
history stay fresh under the same build settings.

### REQ-009 — Independent builds

Inspect each locked [normal dependency tree](design/notes.md#compilation-and-cost).
None of the four crates may reach server, `wyrd-sql` or persistence
implementations. Only the Agent adapter directly imports Skald. It cannot
depend on lifecycle or history. Evaluation and history each build without
the other, lifecycle, Agent, Arrow, Drift or Skald runtimes. Their sole
Skald dependency is the transitive `wyrd-skald-spec` through `wyrd-spec`.
Changes to shared contracts can still rebuild both.

Add only `vala-verify-eval` and `vala-verify-history` to Hakari's
`[final-excludes]` workspace members. Preserve other settings. Regenerate
with Hakari and require `mise run check:workspace-hack` to pass. Each
package's isolated normal, build and dev graph and focused tests must
exclude `workspace-hack`, Arrow, DataFusion, Parquet, server and Agent
execution. Combined builds can still include them for other consumers.

Inspect one [ordinary server build](../../../mise.toml#L1366-L1380) with
Cargo timings covering the changed units. Report rebuilt units, extra
feature variants and work waiting on the host. Investigate long host
compilation for misplaced generic logic. A cached unit supplies no timing
evidence. Critical-path position alone does not determine acceptance.

## Integration and limits

### REQ-010 — Safe integration

Each merge keeps `main` usable with one graph path and one recording
owner per outcome. Move callers with their implementation, including
inspection, metrics, GitHub extraction and fixtures. Remove replaced
routing and entry points without aliases or shadow execution. Preserve
HTTP, CLI, MCP and Rust, Python and TypeScript SDK behavior, error codes
and affected journeys. Reuse existing proof at its owner.

There is no separate activation or deployment in this change. No new
query, wire shape, schema migration, storage format, publisher, retention
rule or feature switch. [Later changes](../../initiatives/verification-engine/roadmap.md#delivery-order)
own incremental replay, the two-table switch, retirement and throughput.
Keep checks scoped to affected behavior. No new baseline, verification
benchmark or repository-wide gate here. Comparative build targets remain
at [rebuild closeout](../../initiatives/verification-engine/design.md#required-benchmarks).
