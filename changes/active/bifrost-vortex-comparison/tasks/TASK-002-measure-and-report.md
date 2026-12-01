---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-comparison
spec_revision: 4
requirements: [REQ-009, REQ-010]
depends_on: [TASK-001]
---

# Measure current Parquet against equivalent Vortex

## Outcome, inputs and boundary

Give the maintainer measured results and tradeoffs for current Bifrost/Parquet
(A) versus equivalent Bifrost/Vortex (B). Use upgraded Parquet (C) only to
attribute dependency-upgrade effects. The maintainer decides whether to switch;
this task produces no adoption recommendation or automatic adoption verdict.

Consume [TASK-001](TASK-001-implement-vortex-path.md)'s immutable Wyrd/fork
checkpoints, lockfiles/configuration, correctness/resource evidence and existing
harness accounting fixes. Start only after its connected proof passes. A
build, semantics, tenant, resource, lifecycle or format failure is an integration
result to return to TASK-001, not a candidate to time anyway.

The [spec](../spec.md) defines the measurements and validity rules. Follow
[design workloads and interpretation](../design/notes.md#workload-and-measurements)
and the [benchmark contract](../../../../benchmarks/AGENTS.md). Use the
existing capacity category plans, fixtures, recorder and official readers.
There is no implementation feature or new behavioral scenario in this task:
benchmark execution and reporting are verification steps, not user journeys.
Keep execution evidence in the steps below; do not create another obligations
ledger or fabricate tests for already-correct reporting behavior.

## Ordered measurement and evidence record

### 1. Establish comparable snapshots

Maps REQ-009.

Check existing saved records before running. Record the named host, exact
A/C/B Wyrd SHAs, original baseline and any common measurement-only corrections,
lockfiles, fork revisions, owned edition and actual settings. Use separate
clean snapshot worktrees, leaving the dedicated `wyrd-vortex` implementation
worktree and original branches intact. Run serially on the same quiet host;
no concurrent build/test/benchmark or synthetic host load. Each invocation
uses fresh harness-owned Postgres/WAL/object-store lifecycle state and the
same existing pod/resource shape, local backend, fixture values/counts, SQL,
clients and phase/window plan. Do not tune the arms independently.

Confirm the captured selectors with each category's documented `--list-cases`
flag. If TASK-001 renamed format-specific selectors, use its documented common
format-neutral selection identically in all arms, without aliases or workload
changes. The existing `parquet` label is a selector, not physical-format proof.
Actual read setup must prove persisted format and real Iceberg-backed residence
with compaction equivalently excluded. An unconverted Parquet candidate or
hot-only read makes the affected case invalid. TASK-001's measurement-only harness patch
(TASK-001-R1) owns this setup: it sets the existing table property
`wyrd.forge.enable-compaction=false` on the L1 read tables identically in every
arm and proves format and promotion. TASK-002 applies that recorded patch and
only runs the benchmarks; it changes no harness code.
Forge compaction is otherwise on by default with a 1 h interval
(`design/follow-up-vortex-compaction.md`). The existing layout reads before
and after each window show that no file changed.

Evidence: not executed. Record snapshot/configuration identities and any
missing prerequisite here; do not invent passing results.

### 2. Run the selected existing cases

Maps REQ-010; the workloads and accounting are governed by the preceding step.

Persisted-file reads are primary. Run these exact existing category selections
(or the documented common selector rename from TASK-001):

```sh
mise run benchmark:l1:bifrost-reads -- --cases parquet/point-c1,parquet/point-c64,small-aggregate-c1,parquet/full-scan-c1,parquet/span-trace-c64,parquet/span-shredded-c1,parquet/span-long-tail-c1
```

Use the secondary write-cost selection:

```sh
mise run benchmark:l1:bifrost-writes -- --cases native-write-c1,native-write-c64,otlp-spans-c1,otlp-spans-c64,otlp-logs-c1,otlp-logs-c64
```

For each arm occurrence in **A,C,B,B,C,A,C,A,B**, invoke the read selection
then the write selection through their category tasks, each with fresh state.
This gives three complete selected sweeps per category per arm. The commands
are executed individually, not through a new script/loop. Preserve each case's
existing warmup/windows/repetition/sample-floor/phase allowances; add no time
budget, profile, cache-flush regime, memory budget or synthetic workload.
Use clean snapshots without `--allow-dirty` for this comparison.

Retain every saved sweep/case record, exact command, dirty-state evidence,
status and invalid reason. Never interpret invalid timing values or silently
replace invalid runs. An unconfirmed teardown stops further execution and
records subsequent cases as not run. Resource/correctness failures return
through the existing owner; do not revise the dataset, remove a filter or
fall back to Parquet to obtain measurements. If code changes, preserve the
failed evidence and restore coherent checkpoint/comparison identities before
resuming; do not merge different candidate implementations into one set of
three repeats.

Evidence: not executed. Append each invocation's command, arm/SHA, sweep path
and per-case status here as it occurs; reports below refer to these records.

### 3. Report the actual evidence for the maintainer's decision

Use official saved `summary.md` and `capacity report` output under the existing
[reader commands](../../../../benchmarks/README.md). Existing direct readers
are invoked through mise, for example:

```sh
mise exec -- target/profiling/release/capacity report <sweep.json>
mise exec -- target/profiling/release/capacity report <case-record.json>
```

Use the actual paths saved by the category tasks. Paste official reports verbatim; do not parse records with scripts, construct
new tables/percentages, invent significance or introduce an L1 comparison
reader. Report missing readings as unavailable, never zero. Follow the six
benchmark-report sections in order: Question, Run, Report, Comparison, Answer,
Unproven. The formal L1 Comparison says **not available**; evidence-based
interpretation belongs in Answer. Retain per-case evidence rather than hide a
regression in aggregate results.

Lead the interpretation with A versus B, then explain A versus C and C versus
B. Cover reported read latency/throughput/CPU, memory, stored bytes including
all indexes/metadata, and secondary write throughput/durable-ACK latency/CPU
and publication debt. Account for encoding, validation and promotion cost;
faster ACKs with more undrained work do not show faster persistence. Explain
native/residual placement and physical choices from existing diagnostics.

Apply the spec's conservative repeatability rule only to ranges available in
the official reports. Overlap, disagreement or missing resolution is
inconclusive/no measured change, not evidence of a speedup. Report latency
bucket intervals honestly and identify missing evidence. List retained fork
work/maintenance costs and compatibility results from TASK-001. State the
scope limits: this host/local backend/workload path does not qualify excluded
compaction, remote storage, migration or production deployment. Results may
favor either format or remain inconclusive; all are valid findings.

Save the human-readable results alongside this task and link the original
records and official reports, with their actual paths. Selected `--cases`
sweeps stay under `target/benchmarks/` under the current benchmark contract;
do not copy raw records/artifacts into the code branch or publish them as
routine history. Do not commit/push records or code without caller authority.
An additional official-reader change is implementation work returned to
TASK-001 with a concrete missing quantity, not an ad hoc workaround here.

Evidence: not executed. Record the report path and material limitations here.
No application tests or builds are run merely to author this task or produce
a new test outcome; category tasks own their normal execution/setup.
