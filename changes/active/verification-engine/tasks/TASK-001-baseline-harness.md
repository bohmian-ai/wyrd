---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-verification-engine
spec_revision: 7
requirements: [VE-01, VE-07, VE-20, VE-25, VE-26, VE-28, VE-30]
depends_on: []
---

# Establish the runtime and build baselines

[Run only affected checks](../acceptance.md#task-verification-scope) for the capacity harness, measured pre-extraction behavior and matched build probes.

## Starting source

Start from the [reviewed combined source](../acceptance.md#before-task-001).
If either upstream revision, the resolved graph or a working benchmark
binary is missing, finish source preparation before changing the harness.

Keep two baselines distinct. Extend only the test harness on
`d7d81b501930508cdf38680e3ef962417d508d2a` for the final L1 comparison.
Characterize the actual source entering extraction for behavioral and
build comparisons. Follow [the comparison agreement](../design/handoff.md#l1-verification-benchmark)
and [build acceptance](../design/engine.md#evidence-of-success).
No runtime change or performance sweep belongs here.

## 1. Select and drive matched work · VE-26

Start with [C1](../acceptance.md#c1) and [C2](../acceptance.md#c2).
In `crates/wyrd/wyrd-capacity/src/bin/capacity/` trace `cases.tsv`,
`cases.rs` routine selection through `Case::units`, `plan_arguments`,
`main.rs` and `verification/mod.rs::declare`. Keep every routine and
targeted case. Match the Rust closed-loop `direct-verify-c64` with
direct single-step and queued single-step and canonical cases at the
same concurrency, windows and resources. Verify actual narrowed steps,
graph, operation, language and absence of pacing. A listed-only case fails.

### Drive one real request per arrival

In `verification/{workload,run}.rs` separate graph from operation across
provisioning, `Op::arrival`, `Bench::closed`, `drive`, `call` and outcome
accounting. Use the canonical context and alternating `d` and sequence.
Single runs just its deterministic Assert with zero provider exchanges.
Canonical retains both Agent checks, Assert, four exchanges and two tool
calls. Correct C2 against the actual `wyrd_tool` envelope and nested
`code.run` while preserving source and conversation checks. Keep L2’s
four-check fixture and submission accounting separate.

Extend C1 for case selection and C2 for the actual workload. Use the
closed SDK client at a recording HTTP endpoint to distinguish direct
verify from queued submit. For queued work hold settlement after the
response. The ID stays outstanding without credit or another arrival.
Retry keeps its key, the next arrival gets a new one. The case list
alone cannot show this. Keep the shared selector in `scripts/benchmarks/l1.sh`,
`mise.toml` and [benchmark documentation](../../../../benchmarks/README.md) aligned.

## 2. Count committed outcomes · VE-26

Use the existing harness, distributions, sweep and `summary.rs` readers.
Extend `Measured` beyond its diagnostic sample. Retain every expected ID,
phase, sequence, start and judgment for both modes. In the benchmark
observer only, resolve the installed old or renamed relation once. Reuse
the isolated database. On both trees move the existing workspace `sqlx`
entry with its `postgres` feature from dev-dependencies to dependencies
in `wyrd-capacity/Cargo.toml` so the observer builds in the actual binary.
Batch read-only tenant-scoped observations of outstanding
IDs, status, result ID and settlement time. No server alias or hot-path
instrumentation. Check the non-test capacity binary also builds.

Take database visibility snapshots at window edges. Reconcile racing
replies to the client ledger after drain. Classify by newly committed
visibility, excluding warmup and deduplicating across windows. Preserve
keyed rows through drain. Bound submission-to-settlement latency using
submission or the last negative poll start and the first positive poll end.
Pool both endpoints over the same credited population before the p99 floor,
round outward for histogram error and keep direct request-to-result
latency separate.

### Reconcile the counted population

After drain verify **every** credited execution, including direct calls
outside the diagnostic sample and calls from Python and TypeScript drivers.
Check SDK execution identity, ordered checks, Agent output and citations
against the fixture and reconcile the counted provider sequence. Neither
the compact response nor SDK detail exposes `result_id`. Using the
authorized Bifrost client, page the exact credited execution IDs in
bounded sets through `bifrost.verification.results` and
`bifrost.verification.execution_outputs` separately. Require one distinct
non-null `result_id` per execution in each source, identical across both
and equal to the committed queue winner for queued calls. Reconcile
against the ledger so a missing row cannot disappear in a join. Keep
these reads outside all measured windows on both trees.

In the existing `tests/pg_tests.rs` setup with the isolated Postgres
wrapper and `db:migrate:all:inner`, let A write first but commit after
close. B commits before close with late notification. Only B earns
credit. This catches counting acknowledgements or timestamps as commits.

In `verification/run.rs` extend the existing tally check with unequal
windows, repeated IDs and drain-only work. Check unique completions over
summed time and pooled p99 bounds from poll visibility, not ACK latency.
Use a mismatched winner with otherwise correct counts to show the ledger
rejects false credit. Reuse existing histogram, refusal and resource
checks. Missing required measurements or evidence invalidate the case.

Follow [benchmark rules](../../../../benchmarks/AGENTS.md) for readings
and reports. Record the authorized clean test-only commit with its base
SHA and keep the same verification harness on the integrated tree. Record
any difference in unrelated bootstrap code and ensure identical effective
configuration, including benchmark snapshot collection. Keep all other
characterization edits out of that commit.

## 3. Characterize the engine entering extraction · VE-01, 07, 20, 25, 28, 30

On the combined source reuse W1 coalescing, S1 direct and S3 recovery
with pinned single and multi-step inputs. Save only comparisons needed
after extraction. Capture ordered judgments and evidence, counted effects,
denials, resource release and observed reads. Note [recovery differences](../design/notes.md#6-crash-and-takeover-behavior)
without backporting new failure cases to the old engine. Record encoded
bytes for 1, 16, 64 and 256 facts with a large early value under forced
and coalesced flushes. Give these schedules to 003 and 007.

### Freeze the build comparison

Use focused nextest selections in today’s `vala-verify/src/blocks/`
and `runtime/{state,runner}.rs` or server integration tests. Pin four
reversible private edit classes and their real assertions per
[the build table](../design/engine.md#evidence-of-success). Measure
readiness, decoding, provider verdict conversion and retry or settlement.
Save Cargo metadata and actual rebuilt units, commands, host, toolchain,
profile, features, jobs, cache state, all 20 alternating warm samples per
class, medians, p95 and a separate clean `mise run build:server` timing.
Pass the four edits, focused commands and readings to 002 and 008.
Identify any genuinely unmatched behavior separately. Missing samples,
skipped rebuilds or weakened assertions cannot remove a slow class.
Keep this baseline separate from the original engine plus harness.

[Spec](../spec.md) · [Control commands and evidence conventions](../acceptance.md)
