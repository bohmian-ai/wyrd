---
id: TASK-008
kind: implementation
status: proposed
spec: SPEC-verification-engine
spec_revision: 7
requirements: [VE-01, VE-02, VE-03, VE-04, VE-05, VE-06, VE-07, VE-08, VE-09, VE-10, VE-11, VE-12, VE-13, VE-14, VE-15, VE-16, VE-17, VE-18, VE-19, VE-20, VE-21, VE-22, VE-23, VE-24, VE-25, VE-26, VE-27, VE-28, VE-29, VE-30]
depends_on: [TASK-007]
---

# Qualify the integrated engine

[Run only affected checks](../acceptance.md#task-verification-scope) for the integrated restart, outstanding cross-task checks and approved performance comparisons.

Use 001’s clean harness and pre-extraction measurements, the behavioral
checks from 002–006 and 007’s queue retirement evidence. This is an
isolated qualification. It authorizes no deployment or publication.

## 1. Start on a fresh installation · VE-11, 13, 17, 24

Use the [installation contract](../../../../architecture/operations/deployment-and-release.md#verification-queue-installation).
Build the integrated server through `mise run build:server`. Run the
actual `wyrd-server migrate` entry point in `server/main.rs` on an empty
isolated database and warehouse, then repeat against that installation.
Verify the normal leased Wyrd and Vala migration sequence, one ledger
entry for `verification_progress`, stable checksums and the final schema
from 004. Start the server against the same installation. Confirm
the two core destinations plus approvals and evidence and independent
access to summary, input, progress and output. Reuse 004’s schema assertions and 006’s inventory checks.

## 2. Verify the combined flow · VE-01–25, 27–29

Use one integrated journey for [VE-24](../spec.md#resource-and-installation-proof).
Reuse the real binary and isolated home setup from `LocalDev` in
`wyrd-cli/tests/pg_tests.rs`. Run direct and enqueue **unkeyed** so 007
can retire the row. Hold the counted provider response while installing
S4’s test-only settlement rollback for that lease on the isolated queue
(`stage_unsettled_result` in `integration/pg_verification_runtime.rs`).
Reuse the fault only. Let the real evaluator finish and select its decision.

From another connection read the execution ID, revision and digest and
verify the row remains unsettled. Decode that selected terminal decision
with 003’s reader to capture the original result ID before restart.
Stop the built server process before settlement can commit. Confirm it
exited and the same row is still unsettled. A worker restart or lease
expiry inside the same process cannot prove recovery.

Remove the fault. Restart the binary on the same database, warehouse,
WAL, node identity and keys. Reauthenticate. Require the same selected
pair and original result ID to settle and publish without repeating the
counted effect. Retire the row through 007. Read the selected evidence
under the independent grants. No reseeding or replacement submission.

### Check the integrated boundaries

Use 002–007’s proof for individual failure modes, clients and grants.
Run a focused case again only when integration changes its inputs or
leaves a required observation missing. Inspect the final graph and
registrations for one evaluator, two core destinations, no additional
coordination table and no server dispatch or snapshot fallback. Finish
002’s optimized comparison on the actual hosted paths. Full journeys
and the repository aggregate run only at [closeout](../acceptance.md#closeout).

## 3. Compare development costs · VE-30

Repeat [the matched build protocol](../design/engine.md#evidence-of-success)
from 001 and 002 on the integrated candidate. Pin the same inputs,
assertions, compiler, features, jobs, profile, host and cache state.
Report every sample from 20 alternating warm edits per class, median,
p95, actual rebuilt units, binary size and separate clean server time
at all three points. Reuse 001 and 002 readings. Account for all four
classes. Exclude only genuinely different semantics, with the reason.
Missing measurements for comparable work make the result inconclusive.
Require at least 25% reduction in the sum of matched class medians and
no matched class or clean server build slower by more than 5%.

Check focused graph, history, Agent and lifecycle runs leave unrelated
units fresh per the build table. Rebuild the normal engine after private
Agent and host adapter edits. Report lifecycle invalidation from Agent
separately. No evaluator or history rebuild for that edit and no Vala
rebuild for the host edit. Missing work or weaker assertions cannot
establish a gain.

## 4. Compare runtime on both clean commits · VE-26

Only at the end, before acceptance, run `mise run benchmark:l1:verification`
first on 001’s clean test-only commit and then on the clean integrated
commit. Verify identical harness, fixtures, observer, effective resources,
load, windows and configuration on the same quiet host. No profiling or
overrides. Follow [benchmark rules](../../../../benchmarks/AGENTS.md).
Retain both VALID sweep and case records, verbatim summaries, host and
commit identities and all repetitions. Keep each standard report’s
Comparison section “not available”. Record the separate VE-26 decision
here from the official readings. Record the newest comparable VALID
verification sweep for the same host and experiment under
`benchmarks/history/` and compare its matching cases separately when
available. If none exists, say so. Keep the required paired baseline
even when history exists.

Use 001’s [post-drain reconciliation](TASK-001-baseline-harness.md#2-count-committed-outcomes--ve-26)
on both runs. Count only correct, unique in-window completions over total
measured time. Require matching SDK contents and summary, output and
applicable queue IDs for every credited execution. Separate drain and
warmup. Record unrounded differences, percentages for nonzero baselines
and opening RSS as context.

Apply [VE-26](../spec.md#proving-improvement) per case. Require at least
105% of baseline settled capacity for **each** queued case and at least
100% of direct throughput. No regression in p99, CPU per completion
including background work, peak RSS, refusals or loss. Compare pooled
latency bounds after rounding outward. The candidate upper bound must
not exceed the baseline lower bound. Repeat uncertain comparisons and
retain all results. Any loss, growing backlog, failed integrity check,
missing data or inconclusive comparison blocks acceptance.

[Spec](../spec.md) · [Control commands and evidence conventions](../acceptance.md)
