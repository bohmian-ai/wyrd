# Bifrost search, logs and agent telemetry

[Approved revision 3](../spec.md) defines the contract. Use the
[implementation plan](../plan.md) for current status and next steps.

## Outcome

Find a failure in logs, follow its trace to the relevant model call and
open exactly what the agent saw. A repeated prompt should cost less to
store and index without disappearing from any call. The same engine must
work on an unrelated UTF-8 column. Measure leaderboard performance on
SearchBench and trace efficiency on real GenAI histories separately.

## Delivery order

The [master plan](../plan.md#workstream-register) owns the dependency
order and current status. E1 and A1 can proceed independently. L1 mapping
can start alongside them. A2 consumes both components. G gates integration
and Q records qualification. [REQ-016](../spec.md#req-016--independent-components-and-integration)
defines the boundary between in-memory work and production integration.

Coordinate shared module declarations and Cargo changes through one
integrator. Keep the OLAP worktree and fork pins independent.
If a component needs a gated owner, move that portion behind G.
Carry unfinished caller assertions into integration explicitly. Unit or batch
success cannot close an Oracle, SDK, writer or performance obligation.

### Early ownership and exclusions

| Work | Existing owner to reuse | Stop before |
|---|---|---|
| E1 | One Bifrost `vortex/text` analyzer, exact evaluator and positional reader for every field. The existing Bloom and Variant paths cannot supply positions or term frequencies. | Persisted codec, edition or layout registration, SQL sessions, worker and cache changes |
| A1 | Consume canonical trace batches from [trace projection](../../../../crates/vala/vala-bifrost-redux/src/tables/traces/projection.rs) or bulk input. Keep reversible history encoding beside Variant. | Altering OTLP capture, ingest projection, the Variant writer or production read paths |
| A2 | Apply A1 occurrence metadata and E1 scoring with supplied population statistics. | Assembling distributed statistics, visibility decisions, exchanges and final global limits |
| L1 | Pin the [adapter inputs](workloads.md#searchbench-success-criteria), label answers independently, then check lexical predicates through E1. | Oracle aggregation, joins, timing and leaderboard claims |

## Why this split holds

Oracle sessions, scan execution, resource grants and caching depend on
the integrated OLAP baseline. Keep batch evaluation independent until
[gate G](../plan.md#phase-2--integration-prerequisite-g) clears.

The [log schema](../../../../crates/vala/vala-bifrost-redux/src/tables/logs/records.rs)
already separates string bodies. [Trace projection](../../../../crates/vala/vala-bifrost-redux/src/tables/traces/projection.rs)
already produces typed dimensions and Variant attributes. Both permit real
component inputs without a new ingestion path. The [Variant writer](../../../../crates/vala/vala-bifrost-redux/src/vortex/variant/writer.rs)
and [reader](../../../../crates/vala/vala-bifrost-redux/src/vortex/variant/reader.rs)
own physical conversion. The [client timeline](../../../../crates/shared/wyrd-client/src/bifrost/facade.rs#L997)
already uses one bound query and expands incoming links. Reuse these owners.
Do not add prompt parsing to append acknowledgment, a second timeline API,
a detached search service or a second index publisher.

## Search implementation recommendation

Use the [native engine](engine.md#proposed-architecture-and-end-to-end-flow)
and [analyzer](tokenization.md). E1 accepts field values, query operands,
a bounded work context and explicit statistics. It never discovers a tenant,
opens a file or owns a worker. Oracle supplies eligible rows and statistics
on one authorized cut. The shared writer builds postings after sorting.
Counts read IDs and positions, groups gather selected keys and ranked reads
gather winners. Artifact extraction, passage selection and citations remain
with the Artifact consumer, which can start integration after E4.

**Agent storage.** Choose exact local part interning with ordered prefix
sharing. Preserve original strings, envelopes and all occurrences. Compare
flat references and ordinary Variant compression as controls. The [nine-shard
analysis](../research/agent-trace-content.md#frequency-in-exgentic) measures
parsed repetition. It cannot establish compressed savings. Keep files
self-contained and hourly service/time order unchanged. Defer persistent
cross-file sharing, a resident routing directory and trace-first clustering.
Retain Bloom pruning plus exact fallback for uncovered files. Full histories
remain expensive to return even with perfect deduplication.

**Global content scores.** Use Oracle's existing exchange to partition
distinct decoded parts by field and hash. Verify equality on bytes within
each partition before counting document lengths or term frequencies.
A local file ID or hash alone cannot establish equality across files.
Reuse statistics only under the exact authorized population. Charge the
exchange and comparisons to Oracle admission, propagate cancellation and
fail on exhaustion rather than substituting approximate statistics.
The unranked path skips this exchange.

**Log execution.** Use [workload analysis](workloads.md#how-to-compete-across-the-workload)
and [layout research](../research/native-search-layout.md) to prioritize
selection reuse, dictionary grouping and delayed body reads. Block sizes,
compression cutoffs and pruning thresholds remain measurements. SearchBench
ranking never determines a user's analyzer or index defaults.

## Standards and handoff

Keep the [Bifrost logical representation](../../../../architecture/bifrost-design.md)
and [authorization rules](../../../../architecture/wyrd-security-posture.md).
Before G releases integration, reconcile edition availability, nested field
policy, physical Variant recovery, reader rollout, SQL, discovery, peer
contracts and wait boundaries with their owning authorities. Specify all
three optional layouts before freezing the new edition. Enable only layouts
that every reader understands. A later incompatible addition requires a
new approved edition. No automatic Postgres provisioning, new coordination
table, additional hot-path wait or change to the append fence.

Use the [restart instructions](../plan.md#resume-in-a-new-session) to
select the next eligible work. Independent acceptance review precedes
production edits. Candidate review follows each task. Benchmark execution
requires separate authorization.
