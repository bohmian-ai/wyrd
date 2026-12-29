# Reliability and Recovery

This document defines how Wyrd sets service objectives, manages capacity,
recovers durable state, and handles production incidents.

## Objective ownership

Every deployment defines an approved objective record before readiness. It
contains:

| Field | Required decision |
|---|---|
| Service owner | Team accountable for the user-visible objective and error budget |
| Scope | Deployment, tenant class, region, surface, and workload class |
| SLI | Exact event population, success condition, exclusions, measurement point, and aggregation |
| SLO | Target and rolling window |
| Error-budget policy | Alert thresholds, release restrictions, and escalation owner |
| RPO | Maximum acceptable loss for each durable data class |
| RTO | Maximum restoration time for each supported failure class |
| Evidence | Dashboard, alert, recovery test, and review cadence |

Wyrd does not supply a universal numeric SLO, RPO, or RTO. A deployment that
has not made and qualified these decisions is not production-ready. Local
defaults may aid development but never become an implicit production promise.

## Required service indicators

At minimum, deployments measure:

- HTTP/gRPC/MCP availability and latency by bounded route family and outcome;
- authentication, permission, and policy availability, and Scribe outbox
  health for audit, gateway capture, and Verifier result writes:
  `outbox_pending`, `outbox_write_failures_total`,
  `outbox_items_written_total`, `outbox_bytes_written_total`, and
  `outbox_events_lost_total`, each labelled `outbox="scribe"`, the last also
  by `reason` (`shed` at the staging limits, `rejected`, `unreachable`, or
  `shutdown`);
- Scribe admission latency, queue age, fairness, WAL fsync latency, staged-run
  age, persistence lag, object publication, replay, and rejection;
- Oracle interactive and analytical queue age, execution latency, result
  outcome, cancellation, terminal peer failure, memory, exchange, spill, and
  partial-result prevention;
- Forge demand age, claim age, lease expiry, plan-estimate accuracy, local FIFO
  age, running estimated memory and parallelism, worker loss, attempt outcome,
  rewrite debt, commit conflict, uncertain publication, reconciliation,
  snapshot expiry, and orphan cleanup;
- Postgres saturation, replication health, migration state, transaction
  failures, and RLS/role verification;
- object-store latency, throttling, integrity failure, and capacity; and
- backup age, backup verification, restore duration, and recovery-point age;
  and
- operator trace export: `wyrd_trace_export_failed_batches_total` and the
  OpenTelemetry SDK's `BatchSpanProcessor.SpanDroppingStarted` warning.

Tenant, table, query, object path, task, attempt, and principal identities do
not become metric labels. They belong in redacted structured logs, traces, or
audited diagnostic records.

## Operator tracing

Normal operation exports 1% of traces to `WYRD_OTLP_ENDPOINT` at
`WYRD_TRACE_FILTER=info`, with logs at `WYRD_LOG=info`. The trace contract
is [Trace context](../wyrd-design.md#trace-context--w3c-traceparent-and-tracestate).
Tenant timelines do not depend on any of these settings, and no setting lets
a client raise operator sampling.

Alert on the first `BatchSpanProcessor.SpanDroppingStarted` warning from
`opentelemetry_sdk`: the export queue is full and spans are being dropped
until shutdown, when the SDK logs the lifetime `dropped_span_count`. The log
filter must keep `opentelemetry_sdk` warnings, and an abrupt termination
logs no total. Alert separately on a rising
`wyrd_trace_export_failed_batches_total`: the backend is refusing or timing
out export calls. It counts failed calls, not permanently lost spans.

To investigate one request path in detail, restart one selected server
instance with `WYRD_OTLP_SAMPLE_RATIO=1` and, for function-level spans,
`WYRD_TRACE_FILTER=info,<crate>=debug`. Its CPU and export volume rise, so
measurements taken there are diagnostic, not baselines. Restore the normal
settings and restart the instance afterwards. Logs, traces, and diagnostic
artifacts carry scrubbed fields only; never add secrets or payloads to them.

## Platform performance

Platform admin's Performance page reads fleet history from a
Prometheus-compatible backend the operator already runs and server traces the
servers collect themselves; it adds no metrics store and no host sampler.

- Set `[platform_metrics] url` or `WYRD_PLATFORM_METRICS_URL` to the backend's
  HTTP API base (`http` or `https`, no credentials, query or fragment). A
  backend that needs a bearer token reads it from
  `WYRD_PLATFORM_METRICS_BEARER_TOKEN_FILE` or
  `WYRD_PLATFORM_METRICS_BEARER_TOKEN`, never TOML. Unset, the metric panels
  report the source unconfigured and the trace panels still work.
- Scrape every server's `/metrics` every 15 seconds and attach a `replica`
  target label naming the instance and a `role` label naming its
  `WYRD_TARGET`. Panels group only by those labels and the panel's declared
  dimensions; a sample older than 60 seconds in a recent window is stale.
- Process RSS and CPU come from the deployment, as
  `process_resident_memory_bytes` and `process_cpu_seconds_total` carrying the
  same `replica` label (for example from a process exporter or the container
  runtime). Without them those panels say the series are missing; managed
  memory and capacity come from Bifrost's own series.
- `WYRD_SELF_COLLECT_SERVER_TRACES=true` makes each server write the safe
  projection of its operator-sampled request spans to the system owner's
  `bifrost.traces.spans`, independent of `WYRD_OTLP_ENDPOINT`. It reuses
  `WYRD_OTLP_SAMPLE_RATIO` and `WYRD_TRACE_FILTER`. Diagnostics are visible for
  seven days. A full or failing diagnostic sink drops and counts records
  (`GET /platform/telemetry/status` reports this process's staged and dropped
  counts, which reset at restart); it never delays a request.

Each server answers at most four concurrent metric backend calls, with a
five-second deadline and a ten-second cache, and two concurrent trace reads;
more is a retryable `WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE`.

## Capacity and overload

Capacity planning accounts for steady traffic, rollout surge, dependency
failover, replay, compaction debt, and one declared fault domain unavailable.
The operator records the assumptions and validates them with representative
load evidence.

Overload is bounded and explicit:

- Scribe applies global, tenant, table, shard, memory, disk, backlog, staging,
  merge, and upload admission before accepting work. It seals and drains before
  returning a retryable busy response where the architecture permits.
- Oracle preserves a non-borrowable interactive floor, separates interactive
  and analytical queues, and admits every query against query-owned memory,
  exchange, scratch, deadline, and cancellation resources.
- Forge uses durable demand, per-tenant fairness, fenced leases, and one
  strict FIFO per worker bounded by pending/running parallelism and running
  estimated memory. Compaction debt cannot consume Scribe or Oracle's
  protected resource floor.
- Postgres and external dependencies use bounded pools, timeouts, and
  backpressure. An exhausted dependency does not trigger unbounded retries or
  queue growth. The Scribe outbox admits a finite capacity covering queued,
  waiting, retrying, and in-flight writes and resubmits a retryable failure as
  the identical admitted slice. Past capacity, verification submissions are
  refused with a retryable error before anything is staged, while audit, span,
  and capture writes are counted lost and logged without blocking or failing
  their operation.

When a protected floor, durable volume, or safety invariant is
exhausted, the responsible surface rejects new work. It does not borrow across
tenant or role boundaries, disable an audit, drop accepted data, or return a
partial success.

## Backup contract

Backups cover all authoritative and recovery-critical state:

- Postgres base backup plus continuous WAL sufficient for the deployment RPO;
- object-store versioned data, Iceberg metadata, manifests, data files, and
  configured retention protection;
- encrypted signing, peer, Source, and storage key backups under separate
  access control;
- the stored-secret wrapping keys every backed-up envelope references: `file`
  key files, or continued access to the remote KMS or Transit key and its
  retained versions, plus the matching `[kms]` active and retained
  references. Database backups alone cannot recover stored credentials, and a
  wrapping key is retired only after no live, cached, or backed-up envelope
  depends on it;
- deployment and redacted configuration fingerprints; and
- node-to-volume identity needed to recover Scribe WAL and staged runs.

Oracle spill is not a backup source. Forge has no local scratch state. Scribe
staged runs and WAL remain required until their authoritative replacement and
retirement fence are proven.

Backups are encrypted, immutable for their retention interval, integrity-
checked, access-audited, and stored outside the primary failure domain. A
successful backup job is not evidence of recoverability; scheduled restore
qualification must recreate an isolated deployment and validate protocol,
tenant, audit, catalog, and query invariants.

## Workspace recovery and erasure

On confirmed renewal failure notify admins immediately and on days 7 and 13.
Allow normal service for 14 days from the original due time. Then stop
renewals and new ingestion, uploads, execution starts and Gateway calls.
Preserve reads, export, cleanup and recovery. Day 30 closes the subscription
and restricts access to admin recovery, export, cleanup and payment. Re-entry
requires a new subscription. Day 90 requires operator review. Never erase a
workspace solely because of nonpayment or provider unavailability.

An administrator's deletion request starts an independent 30-day recovery
window. Stop activity and future renewals, preserve accrued charges and keep
normal expiration running. Recovery neither resets usage nor resumes billing.
Recheck cancellation, payment and holds before irreversible removal. Revoke
access, fence writes, verify removal from Bifrost, object storage, identity and
metadata and track protected copies through backup expiry. Restores must
respect those removals and preserve confirmed billing and metering identities.

## Restore ordering

Restore proceeds under write isolation:

1. Select one mutually consistent recovery point and preserve incident
   evidence before mutation.
2. Restore keys and trust configuration required to verify, but not yet serve,
   the recovered state, including the stored-secret wrapping keys the
   recovered envelopes reference. A missing wrapping key is a recovery
   failure, never permission to generate a replacement.
3. Restore Postgres and verify migrations, roles, RLS, sentinels,
   task/lease state, and catalog pointers.
4. Restore or select the object-store version set and verify every referenced
   Iceberg metadata, manifest, and data object.
5. Attach each Scribe volume to its stable node identity; replay WAL and staged
   runs without accepting traffic.
6. Reconcile Scribe publications, Forge attempts and uncertain commits,
   snapshot cleanup cursors, and orphan protection sets.
7. Rebuild disposable indexes and caches from authoritative state.
8. Run tenant-isolation, append/replay, pinned-query, audit, and SDK journeys.
9. Admit traffic by role only after the restored state satisfies the approved
   recovery point and time objectives.

If Postgres and object storage cannot be reconciled to one safe cut, recovery
fails closed. Operators do not advance catalog pointers, delete objects, or
fabricate task completion to make health checks pass.

## Scribe failure boundaries

- Acknowledgement requires WAL append/fsync and the durable batch fence.
- A volume WAL segment retires only after the minimum unflushed key position
  passes it and replacement custody is durable: staged runs and directories
  synced together, or committed/reconciled publication for direct claims.
- Staged runs are authoritative live-tail inputs until publication and pinned-
  reader release make deletion safe.
- Restart maps recorded shard identities onto the running count, replays the
  shared volume WAL, and reconstructs accepted keys, footer runs and claim
  records before admission. Unclaimed runs are Ready; uncommitted claims resume
  under their original identities.
- Object PUT followed by uncertain SQL settlement is reconciled from
  deterministic claim identity and object evidence. It is not blindly retried
  under a new identity.
- A corrupt WAL frame, missing staged member, incompatible schema/layout,
  tenant mismatch, exhausted durable capacity, or unreconciled claim prevents
  the affected role from becoming ready.
- Shutdown stops admission, drains accepted batches through a safe durable
  boundary, settles or records every claim, and releases the dedicated runtime
  only after supervised work has joined.

## Oracle failure boundaries

- Query admission stages its read decision on the process Scribe outbox and
  never waits for, or is refused by, that decision's write.
- Interactive and analytical execution share one immutable deadline and a
  query-owned cancellation tree. Cancellation joins every descendant and
  releases memory, exchange, spill, peer, and admission resources.
- Every distributed stage is bound to tenant, snapshot digest, fragment digest,
  attempt identity, deadline, destination, and fence before plan decode or IO.
- Analytical selection binds one logical query to one execution attempt. Peer
  or transport loss after selection fails the logical query terminally; the
  server constructs no successor attempt and performs no interactive rerun. A
  caller may submit a new logical query.
- A failed stage, tenant tripwire, exhausted unspillable memory, spill
  exhaustion, protocol mismatch, deadline, or cancellation terminates the
  complete result. Terminal framing prevents a partial stream from being
  interpreted as success.
- Physical planning failure is terminal; Oracle does not build or run a second
  interactive plan. Planning and path selection cannot bypass admission,
  audit, tenant binding, deadline, or payload policy. After Analytical
  selection there is no interactive rerun.
- Cleanup timeout or failure is never reported as a successful release. The
  remaining graph stays observable to the owning supervisor, the node does not
  claim a clean terminal state, and readiness or shutdown evidence surfaces the
  failure.

## Audit history failure boundaries

Retained audit history is the tenant-qualified Bifrost `bifrost.system.audit_log`
table. Audit decisions, gateway captures, and Verifier results are held only in
memory on the process Scribe outbox until Scribe acknowledges them, so there is
no audit staging state to restore or reconcile. A retryable failure resubmits
the identical slice, which Scribe's durable batch-id fence absorbs; a terminal
rejection is logged, counted in
`outbox_events_lost_total{outbox="scribe",reason="rejected"}`, and consumed.
Writes past the outbox's write or byte limit are shed with `reason="shed"`.
Writes Scribe has not acknowledged are lost on abrupt process death
or an expired shutdown deadline. Loss never changes the originating permission
decision, gateway call, run settlement, or realtime verdict. A legacy
direct-Iceberg relay is not a recovery mechanism.

## Forge failure boundaries

- Durable demand, task, lease generation, plan identity, attempt identity,
  output identity, and fence identify every maintenance transition.
- Only the live lease and fence may create effects or acknowledge demand.
  Stale workers cannot publish, settle, or delete.
- The managed compaction core produces bounded outputs and never commits the
  Iceberg catalog. Forge validates each exact handoff; every admitted plan owns
  one fenced `commit_once` operation, and sibling plans may publish
  concurrently under the task attempt's lease and fence.
- A definite non-commit leaves that plan's work as replannable debt. The task
  returns to durable failure scheduling only when no sibling published; any
  known committed or recovered sibling settles the task successfully. An
  ambiguous operation with no known success retains the Running attempt for
  exact reconciliation. When a sibling already succeeded, the task settles and
  the still-Prepared operation remains for table-wide reconciliation.
- Promotion, rewrite, snapshot expiration, expired-object deletion, and
  never-published orphan deletion are separate durable operations with
  independent protection sets and cursors.
- Cancellation after output creation preserves enough durable identity to
  reconcile or safely collect the outputs. Normal completion or cancellation
  releases the plan's local estimated-memory and parallelism reservation.
- Process loss drops the local queue and running reservations. Lease expiry
  returns unfinished durable work to scheduling, fences stale completion,
  resumes cursors, and preserves one authoritative terminal outcome per
  attempt.

## Verification execution state and recovery

Direct and queued verification share one evaluator. For a direct call the
server adapter fulfills one engine reservation by reserving both outbox
items atomically. It stages input, detail and summary asynchronously.
Direct calls never checkpoint or resume. Only queued work has live recovery state.
Ordinary graph transitions use memory. One writer coalesces changes and
freezes one candidate at a time. Keep the original source, window, input,
authority and execution identity. The acknowledged input becomes revision
zero only at queue activation.

Follow [progress selection](../wyrd-design.md#verification-progress-and-settlement).
A crash before selection can repeat later effects and spend. On reclaim
validate every selected digest and frame before effects. Restore spent
attempts and budgets, releases, fanout, waits, Agent continuation, exact
File and tool publication references, routing and final-only evidence.
An unreadable selected record defers preparation without consuming another
graph attempt, even after deadline or final attempt exhaustion. Reuse the
selected terminal outcome before evaluating those limits. Defer unavailable
or unsupported state as `execution_state_unavailable` or
`execution_state_incompatible`. On corruption stop dispatch, retain evidence
and require the verified original chain. Never fall back to older state.

PostgreSQL computes the original deadline at claim from queue `created_at`
plus the runtime execution timeout. The history bucket uses `admission_at`.
Neither reclaim nor lease renewal extends the deadline.
Cancellation reaches a running claim through the lease-renewal `LISTEN` on
`wyrd_verification_cancelled` and renewal ticks, which set its local token.

Release computation permits before terminal persistence waits. Retain
claim capacity and lease renewal through selection and settlement. Lease
loss or cancellation stops new work and releases waits. Already submitted
IO can land but cannot advance a replaced pointer. Reserve capacity for
direct recording and closure under pressure. Retry pending publication by
lifecycle version after restart without rerunning the graph. Acknowledging
a stale version cannot clear a newer publication. No new payload queue,
replication protocol or Iceberg wait.
The WAL guarantee requires retained Scribe storage; permanent loss of unpublished
WAL remains outside automatic recovery. Recovery may wait for its owner/volume.

Pull-request activation answers GitHub's webhook only after the generation's
executions are committed due, or after obsolete or refusal settlement commits.
A crash after reservation, an ambiguous Scribe ACK or a failed queue commit
leaves the reserved rows not yet due and the delivery unanswered or non-2xx.
GitHub never redelivers on its own, so every replica scans the App delivery
log each minute and requests a redelivery for each delivery without a 2xx
attempt until three redeliveries are logged; replicas scanning at once may
each ask. While the source is unchanged and not deactivated, the redelivery
re-stages the reserved rows with their stored pins and identical Scribe batch
identity and makes them due without resampling policy, so no binding runs
twice. A newer source is admitted under the selected policy instead, and a
closed or draft pull request admits nothing. After the
bound is exhausted, an operator redelivers from the App's delivery log, or the
next pull-request event admits the current source. Disconnect, uninstall,
suspension and repository removal cancel the affected unfinished executions with
`repository_access_lost` in the access change's own transaction; a delivery
whose GitHub read was outstanding meanwhile commits nothing and is answered
non-2xx. A pull request read GitHub refuses or rate-limits is answered non-2xx
as well, so recovery redelivers it. Shutdown abandons a delivery-log scan
still waiting on GitHub rather than spending the shared drain budget; the log
still shows what was not redelivered.

Existing File completion, session recovery, integrity, inventory acknowledgement
and evidence retention retain their owners. Accepted descriptors stay with run
state from acceptance onward. Preserve replay, cursor and cancellation behavior,
group comparisons/dedup, binding summaries and independent registry, repository,
library and Operator/provider delivery lifetimes when obsolete payload paths are
removed. Old-format custody must not be erased or relabelled as fresh state;
rollout drains or safely preserves existing work and refuses unsafe interpretation.

Cap each queued recovery chain at 32 MiB and 50,000 logical events,
including root and terminal. Reserve 64 KiB and one event within those
limits for closure. Count encoded framing, frozen and pending changes and
the next bounded outcome once before effects. Reference large immutable
Files. Refuse impossible work before activation. On permanent exhaustion
stop effects and use reserved space for a bounded failure. Charge decoder,
directory, live and duplicate buffers to the shared memory governor.
Temporary pressure defers work. These limits do not expire retained evidence.

Recover from the committed revision and digest. Read the selected history
backwards, retaining one copy of each selected frame. Discard other
branches from working memory. Charge actual buffers while held. Verify
the complete chain through the original input before resuming. A partial
or resource-limited read defers recovery under the original deadline.
Keep cancellation available. Never skip a selected fact to make a read fit.

Recovery requires no storage rewrite. Duplicate and abandoned records
may remain indefinitely. [Bifrost retention](../bifrost-design.md#durability-and-visibility)
still protects evidence, receipts and WAL handoff.

Each producer submits the same typed job. Commit the producer's decisions
with the corresponding queue change. Bindings and schedules, group selections
and previous verdicts, PR reviews, approvals and pending deliveries must
remain usable after deletion. Preserve confirmed supplied inputs for groups,
including explicit refusals. The [manual retry window](../wyrd-design.md#verifier)
expires independently of physical cleanup.

Sweep settled jobs in bounded tenant pages. Require five minutes since
settlement, no live lease and acknowledgement of the current terminal
publication. Verify the matching published execution and required history
in Bifrost outside database locks. Missing or inconsistent proof keeps the
job. In one tenant transaction recheck identity, version, terminal state,
age, lease and publication before deletion. Cleanup has no producer-specific
checks. Report retained counts and oldest age by reason.

For executions created under the [current layout](deployment-and-release.md#verification-queue-installation),
verify recovery from the selected chain after a process restart. Exercise
both takeover orders, stale writes alongside healthy work and lost replies
at append, selection, settlement and publication. Recover the same selected
result and delivery identities without repeating selected effects.

## Dependency and regional failure

- Postgres unavailability stops mutations, policy decisions that require
  durable state, and Forge transitions. Requests fail with stable retry
  semantics. Audit decisions stay queued in memory on the process Scribe outbox,
  which resubmits retryable failures; they never fail a request.
- Object-store unavailability stops publication and queries requiring missing
  objects. Scribe retains accepted data within governed local durability;
  resource exhaustion then stops admission.
- Secret, KMS, JWKS, or policy-provider uncertainty denies the affected
  operation. Cached trust never exceeds the bounds in the security posture.
- Clock health is required for token, lease, deadline, snapshot, and retention
  semantics. Excess skew removes readiness.
- A deployment spanning failure domains declares quorum, routing, data
  placement, failover, and split-brain fencing explicitly. DNS or load-balancer
  failover alone is not a consistency design.

## Incident response

Every deployment assigns an incident commander, operations owner, security
owner, communications owner, and evidence custodian. The response sequence is:

1. Detect and classify the affected tenants, surfaces, data classes, and
   durable transitions.
2. Contain without destroying evidence: remove readiness, stop targeted
   admission, fence workers, revoke credentials, or isolate egress as needed.
3. Preserve logs, traces, audit history, database WAL, object versions, Scribe
   volumes, task/lease state, and deployment
   fingerprints under controlled access.
4. Determine the last verified safe cut and whether confidentiality,
   integrity, availability, or tenant isolation was affected.
5. Recover through the owning state machine or restore procedure. Do not patch
   durable state outside its authoritative owner.
6. Verify tenant isolation, audit continuity, credential state, replay safety,
   catalog/object consistency, and user journeys before restoring traffic.
7. Record the timeline, decisions, evidence, affected objectives, notification
   obligations, root cause, and corrective controls.

Security incidents additionally rotate affected signing, peer, Source, and
storage credentials; revoke affected credentials and suspend affected
principals so no new token issues; and verify that no retired material remains
accepted once issued tenant tokens reach their five-minute expiry.

The executable provider-neutral procedures are in
[`runbooks.md`](runbooks.md). A deployment maps each procedure's named evidence
and mutation capability to its infrastructure without changing the stop/go
criteria.

## Recovery qualification

The production qualification suite exercises, with real dependencies:

- Postgres point-in-time restore and migration compatibility;
- object-store version recovery and missing/corrupt-object detection;
- Scribe crash at each durability boundary, replay, duplicate suppression,
  staged-run recovery, and uncertain publication;
- Oracle leader and peer loss, cancellation, timeout, spill exhaustion,
  terminal post-selection failure with joined cleanup, and terminal-safe
  streaming;
- Forge lease loss, stale completion, commit conflict, ambiguous publication,
  cleanup cursor takeover, and orphan protection;
- credential/JWKS/peer-key rotation and emergency revocation;
- policy and dependency outage fail-closed behavior; and
- Rust, Python, TypeScript, HTTP, gRPC, and MCP journeys for enabled public
  surfaces.

Qualification fails when assertions are skipped, an expected failure is
converted to success, a gate is weakened, or evidence cannot be tied to the
tested artifact and configuration.
