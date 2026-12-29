---
id: SPEC-verification-retirement
revision: 2
status: approved
---

# Retire completed verification jobs without losing producer decisions

[Stage 4 design](design/notes.md) · [Initiative](../../initiatives/verification-engine/design.md#integration-activation-and-release) · [Stage 3 storage](../../completed/2026/verification-storage.md)

A scheduler that sees the 09:00 trigger twice must admit one execution,
even if the first job has already disappeared from PostgreSQL. An operator
must still be able to inspect that execution and its delivery status.
Today the [scheduler and binding reader](../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs)
and [delivery worker](../../../crates/wyrd/wyrd-sql/src/queries/operator_dispatches.rs)
depend on completed jobs.

Approval separates those decisions from queue operations and allows
background deletion. Producer-owned coordination state can grow with
distinct group selections and PR reviews. All jobs stay at least five minutes after
settlement. Keyed inputs may join a group later. No new public surface,
broker, plugin system, execution archive, history rewrite or change to
evidence retention. Throughput work, benchmarks, deployment and release
remain separate.

## Submit and execute one kind of job

**REQ-001 — One producer interface.** Manual submission, schedules, groups
and GitHub reviews each decide what to submit and whether it is new. Each
hands the same typed job to the server's batch writer. Carry tenant and
execution ID, exact Verifier and subject, accepted authority and attribution
where applicable, acknowledged input reference or explicit readiness state,
limits and provenance. Preserve the distinction between a reservation, a
refusal without authority and runnable work. Origin identifies the source
for history. It cannot select queue behavior.

Inspect the production path from [submission](../../../crates/wyrd/wyrd-server-verification/src/submissions.rs)
through SQL and completion. The server wires producers to shared job
operations. Remove producer-specific admission variants, repeated input
attachment and completion branches from the queue. Keep Vala's
[VerificationQueue](../../../crates/vala/vala-verify/src/engine.rs#L272)
and [HistoryQueue](../../../crates/vala/vala-verify/src/progress.rs#L119).
A producer using existing input and provenance contracts must need only
its own implementation and server wiring. A required change to the engine,
queue schema, claim, completion or cleanup logic fails acceptance.

**REQ-002 — Atomic handoff and completion.** Preserve [queued acceptance
and recovery](../../../architecture/wyrd-design.md#verification-progress-and-settlement).
Reserve bounded capacity before staging input. Only a committed revision-zero
selection of the exact Scribe-acknowledged input permits a claim. Keep one
admission commit per tenant batch. Commit each producer decision with the
corresponding queue change. A failed transaction leaves neither change.
Return 202 only for a confirmed admission, replay or recorded refusal.

Keep [group commit](../../../crates/wyrd/wyrd-server-verification/src/group_commit.rs)
and the same effects for individual completion. Only a new winner under
the existing lease and selection fences updates producer state and creates
due delivery work in that transaction. Preserve cancellation, revocation,
approval waits, takeover, publication retry and original deadlines. Replay
and stale leases cannot create another effect or prevent unrelated valid
completions. Keep external delivery outside the transaction. Verify mixed
batches, rollback and lost replies at both boundaries against PostgreSQL.

**REQ-003 — Bounded manual retries.** Keep the optional opaque key on
[HTTP enqueue](../../../crates/wyrd/wyrd-server-verification/src/control/routes.rs#L291)
and [MCP](../../../crates/wyrd/wyrd-server-mcp/src/verification.rs#L115).
Within tenant, subject and actor the [manual retry rules](../../../architecture/wyrd-design.md#verifier)
apply while active and until PostgreSQL statement time reaches
`settled_at + 5 minutes`. During protection, matching content returns
the original ID. Every mismatch returns 409
`WYRD_REGISTRY_409_IDEMPOTENCY_CONFLICT` with the original
`details.execution_id`. Leave the original unchanged. Neither case creates
a second execution, schedules activity or extends protection. After expiry
the key admits a new request with a fresh ID even if cleanup is late.
A new unkeyed request always has a fresh identity.

Race matching and conflicting attempts across replicas, restart and
repeat across the boundary with cleanup both delayed and concurrent.
Check the execution count, independent readback of both valid executions
and survival of the replacement mapping. Include an active approval wait
longer than five minutes and isolation across key scopes.

**REQ-004 — Unknown admission outcome.** Preserve bounded writer backoff
after a known rollback or failure before commit. If the commit reply is
lost, handle each submission in the batch using its producer's decision.
Never infer rollback from absence or silently submit again. For an
unconfirmed manual request return `WYRD_SERVER_503_SERVICE_UNAVAILABLE`
when possible, without claiming the write failed. The caller can retry
with the same key within REQ-003. Preserve overload, shutdown and loss
accounting. Lose a real commit reply, allow another worker to finish and
retire the job, then resume the delayed writer. Require one admission and
no new claim. Separately prove a rolled-back batch still succeeds on retry.

## Decisions that outlive the job

**REQ-005 — Bindings and schedules.** The scheduler freezes the exact
observation window and checks the expected due time before admitting it.
When replicas race for the same binding and due time, exactly one new
execution and one cursor advance may commit. Check both counts. Rollback
leaves the occurrence due. Keep the latest admitted execution
by database creation time and execution ID, including the exact subject
needed to authorize `last_execution_id`. A replay cannot replace it.
After a later occurrence and deletion of the first, repeat the first
trigger. Recover its original ID only from the matching live or published
occurrence. A missing or delayed read must leave the cursor and job count
unchanged. Separate bindings on the same schedule remain independent.

**REQ-006 — Group inputs and decisions.** For a keyed submission only,
schedule input activity on Scribe acknowledgement of published acceptance
or explicit refusal. Selection uses Bifrost alone. Require visible proof
identifying that supplied input and count it once at its original first
ingest time. Hold confirmation through a group read, then release it.
Prove no early activity or contribution, one confirmed contribution
including for a genuine refusal, and none from conflicts, duplicate attempts
or abandoned inputs. An inputless refusal supplies nothing. Reusing a key
cannot suppress an earlier confirmed input.

Preserve [group scheduling and cutoff rules](../../../architecture/wyrd-design.md#verifier)
for other inputs and winning summaries, including cumulative selection,
repeated slots, incomplete snapshots and the existing visibility and
notification limits. Consume only the selected pending generation.
Reselecting identical content after deletion returns the original execution
without consuming newer activity. Compare each newly settled verdict with
the preceding one for that binding and group in settlement order. Within
one batch follow the [existing completion order](../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L3353)
for that group, even when timestamps tie. The first establishes the
baseline. Each change creates one dispatch per frozen Operator. Check
the exact triggering execution, previous result and verdict, and unchanged
dispatch IDs on replay. Cover overlapping snapshots settling out of
admission order, unchanged verdicts and restart without serializing evaluation.

**REQ-007 — PR reviews.** Preserve [review membership and delivery](https://github.com/bohmian-ai/wyrd/blob/5430a299bca0e1d8b7469d4f79680934cdcab6c1/changes/active/verification-storage/spec.md#readers-and-downstream-work).
A reservation remains unclaimable until activation. Supersession,
deactivation, refusal or cancellation wins over late input. After cleanup
and restart, a repeated explicit review key returns the original generation
and ordered members even after policy or head changes. Preserve current
generation checks and the [prior extracted source comparison](../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions/pull_requests.rs#L320).
Recheck access. Finish only missing GitHub deliveries from retained facts,
including cancellation before input. Keep normal and cancellation outcomes
distinct. No provider redelivery may restart verification or replace a
recorded outcome.

**REQ-008 — Approvals and Operators.** Preserve open approvals, wakeups and
receipt replay under existing permissions. A replay after deletion must
return the same receipt without recreating work. Operator claim, retry,
exhaustion and reporting use frozen context and current authorization
independently of the job. Preserve [at-least-once delivery](../../../architecture/wyrd-design.md#delivery)
with the same dispatch ID across retries.

The [default delivery deadline](../../../crates/wyrd/wyrd-server-verification/src/runtime.rs#L325)
is five minutes. On isolated stores, hold a real pending dispatch, remove
its completed job as a fixture and restart before that deadline. Verify one
successful send on an uninterrupted attempt and none after revocation.
This proves independence only. Separately hold delivery through actual
cleanup and expiry. Require correct exhaustion and no late send or
deadline extension.

## Persistent changes proposed for approval

**REQ-009 — PostgreSQL ownership.** Use a forward `verification_retirement`
migration after [verification_progress](../../../crates/wyrd/wyrd-sql/migrations/20261220100000_verification_progress.sql).
Leave applied migrations intact. Approval includes the following proposed
schema changes in `wyrd`. The three new relations cover lookups that must
distinguish concurrent attempts or remember multiple selections or review
members. The existing pending group row disappears on consumption and the
latest binding alone cannot identify those earlier decisions. Reuse the
existing bindings, pending groups, dispatches and suitable queue indexes.

| Object | Authorized change and observable constraint |
|---|---|
| New `verification_submission_keys` | Unique subject, actor and key within tenant, with request digest and execution ID. Index by tenant and execution. Only this temporary mapping may cascade from its matching job. Check expiry against the job's settlement time even before deletion. |
| `verification_bindings` | Keep `next_run_at`. Add latest execution ID, admission order time and exact subject identity for REQ-005. No foreign key to the job. |
| New `verification_group_selections` | Unique binding, group ID and selection digest within tenant, mapping to execution ID. Index by tenant and execution. Keep only the current verdict and result ID for the next comparison. Enforce one current baseline per binding and group with a partial unique index. Leave `verification_group_pending` for scheduling. |
| New `verification_pr_members` | Preserve host, repository, PR number, observation and deactivation times, generation, request key, binding, execution ID, frozen review references, admission disposition and extraction marker. Tenant-scoped unique generation membership and execution identity. Index current and explicitly requested generations in member order and prior extracted sources by PR, Verifier and observation order. Keep review content and delivery history in Bifrost. |
| `operator_dispatches` | Remove the execution foreign key to the queue. Retain tenant and execution identity and existing dispatch uniqueness. Carry owner, origin, subject and actor principals and accepted authority needed by claim and exhaustion. No cascade to deliveries. |
| `verification_queue` | Remove manual key and request digest, group selection digest and verdict, PR pins, observation, deactivation and extraction fields with their dependent checks and indexes. Remove schedule occurrence uniqueness and origin-based job rules. Keep necessary provenance, generic input, authority and readiness checks, lifecycle, selection, lease and cancellation fences. Use tenant and execution order for paging. |
| `complete_verifier_executions` | Replace the PR extraction argument, group exclusion and Operator handling with generic fenced completion identifying new winners. Remove the superseded signature. Preserve grants, lease renewal and cancellation notifications. |

Every new table and its access keys lead with `data_tenant_id`. Enforce
tenant references, enabled and forced RLS, tenant isolation and restricted
operator policies and grants under the [SQL rules](../../../crates/wyrd/wyrd-sql/AGENTS.md).
Verify installed columns, constraints, indexes, functions, permissions,
cross-tenant denial and deletion behavior. No payloads, evidence, new
approval table, permanent per-job tombstones or new Bifrost tables.
Keep [execution history and lifecycle](../../../architecture/bifrost-design.md#L496-L557)
authoritative. Count the space retained by each producer separately.

## Retire and read back

**REQ-010 — Safe background deletion.** Follow the [recovery contract](../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery).
Visit quiet tenants and bounded pages in stable order. Skip blocked jobs
without starving later pages and revisit them. Require a terminal job at
least five minutes past settlement by PostgreSQL time, no live lease and
acknowledgement of its current publication. Outside transaction locks,
verify the published tenant, execution, admission, trusted parent, terminal
version, disposition, selected revision and digest, result where present
and required readable history. An allowed inputless terminal outcome
still requires matching parent and disposition. Missing, conflicting or
unavailable proof keeps the job.

Recheck identity, version, publication, terminal state, age and lease in
the deleting tenant transaction. Only delete still-matching jobs. No
producer-specific checks or per-job Bifrost calls. Race stale acknowledgements,
changed versions and repeated deletion after a lost reply. Report retained
counts and oldest age by reason. Cleanup never delays delivery or visibility.

**REQ-011 — Retained access.** Hold publication of the [tally journey](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L3562)
with input `1`. Observe live status and retention. Release publication,
observe the production worker remove that exact job, restart and read the
same ID. Compare result ID, judgments, `{"words": 1}`, evidence and
provenance. Repeat cancellation during and after removal. Return the
settled status of a proven queued execution under audited exact
`verifier:run` authority. Read access alone cannot cancel. Never treat a
direct call as queued or run another step.

Preserve [retained access](../../../architecture/wyrd-security-posture.md#L321-L341)
and the [Stage 3 readers](https://github.com/bohmian-ai/wyrd/blob/5430a299bca0e1d8b7469d4f79680934cdcab6c1/changes/active/verification-storage/spec.md#readers-and-downstream-work)
for status, details, invocation and publication pages, exact File downloads,
feedback, approvals, reports, dispatch status, discovery and managed SQL.
Use the live selection while present and the proven published winner after
removal. Check surviving grants after Card deletion. Deny revoked, foreign,
unprovable and same-digest substitute access. Keep separate SQL grants and
filter before caller expressions. No raw candidates or broader SYSTEM access.

**REQ-012 — Cost and surfaces.** Preserve the [Stage 3 read ceilings](https://github.com/bohmian-ai/wyrd/blob/5430a299bca0e1d8b7469d4f79680934cdcab6c1/changes/active/verification-storage/spec.md#cost-of-changed-reads)
including Verify, Home and Drift. Each client invocation or page costs
one HTTP request, internal operations zero. The following ceilings cover
verification storage per operation. A wave is a sequential round of
independent statements. Count existing permission, selector, approval,
File, provider and later lease operations separately.

| Operation | PostgreSQL statements | Bifrost statements | Waves |
|---|---:|---:|---:|
| Warm direct coordination | 0 | 0 | 0 |
| Published terminal detail, group source selection or discovery page | 0 | 1 | 1 |
| Live detail or pending publication page | 1 | 1 | 2 |
| Binding latest identity, scoped key lookup, group selection lookup or PR membership page, each | 1 | 0 | 1 |
| Prior schedule occurrence lookup including published fallback (per accepted authority scope) | 1 | 1 | 2 |
| Retired cancellation lookup including live miss | 1 | 1 | 2 |
| Retirement tenant discovery page | 1 | 0 | 1 |
| Retirement job page including proof and conditional deletion | 2 | 1 | 3 |

For prior schedule occurrence lookup, the 1-Bifrost-statement bound applies per
accepted authority scope (1 and 50 compatible occurrences for one accountable
subject and delegation chain cost 1 Bifrost statement; distinct accountable
authorities use separate SYSTEM-actor reads serving their own subjects).
For retirement job pages, autonomous tenant maintenance verifies the page in
one narrowly scoped tenant SYSTEM read across owners without fabricating
historical owners as subjects.

Apply the same bounds at 1 and 50 items with `StatementCapture`, known
positive controls and exact returned identities. Check large seeded
EXPLAIN plans, indexed access and pruning without per-row reads, unintended
sorts or full scans. Audit added waits. With recording held, warm direct
verify must return with zero queue operations, SQL statements or Bifrost
queries. Preserve asynchronous recording, overload and nonblocking audit.
Keep existing HTTP, MCP, CLI, Rust, Python, TypeScript and UI coverage where
shipped. Exercise changed journeys through real callers, server, repository
PostgreSQL and Scribe. Update existing contract descriptions and examples
for retry expiry, conflicts and uncertainty. No additional SDK retry policy.

## Integration and acceptance

**REQ-013 — Switch safely and close the rebuild.** Base activation on accepted
Stage 3. Each intermediate merge serves one coherent protocol. Follow the
[agreed proof order](design/notes.md#proof-and-cutover) on isolated stores.
Prove REQ-008 delivery first, then REQ-005 replay. Keep general deletion
disabled until every owner works independently.

Follow the [fresh-install boundary](../../../architecture/operations/deployment-and-release.md#verification-queue-installation).
Stop old writers before switching incompatible schema, writers and consumers
together. No populated pre-release upgrade, implicit reset, dual writes or
restart of old writers against retired data. Rerun migrations unchanged and
verify checksums, schema and RLS before serving. On the new layout, create
outstanding work before cleanup starts. Verify its decisions, active jobs
and pending deliveries survive restart and the first cleanup pass.

On a fresh installation exercise direct execution, queued restart after
selection, settlement, deletion and authorized readback. Drain two cohorts
through real workers. Put eligible jobs beyond a page of blocked jobs.
Hold publication and a [Scribe WAL handoff](../../../architecture/bifrost-design.md#receipt-handoff-and-cleanup)
past ordinary eligibility. Record expected retained IDs and reasons from
the controlled holds independently of cleanup reporting. Check the exact
survivors and removal of eligible jobs beyond the blocked page. Release
both holds, stop arrivals and require every released ID to disappear after
repeated sweeps. Require **zero eligible jobs,
eligible receipts and reclaimable WAL segments**. Account for protected
records and unused history bytes separately. Receipt removal cannot
reactivate work. Reuse unchanged evidence under [TESTING.md](../../../TESTING.md#which-lane-do-i-run)
and run `mise run gate` once at [rebuild closeout](../../initiatives/verification-engine/design.md#integration-activation-and-release).
