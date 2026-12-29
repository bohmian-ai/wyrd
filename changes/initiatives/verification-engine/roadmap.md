# Verification engine roadmap

Status: finalized

**[Verification storage](../../completed/2026/verification-storage.md) is complete.**
Runtime, replay, and storage have landed on `main`.
[Retirement revision 1](../../active/verification-retirement/spec.md) is approved.
The [retirement tasks](../../active/verification-retirement/tasks/TASK-001-independent-delivery.md#delivery-order-and-shared-evidence)
start with Operator delivery after job removal.

The [design](design.md) records shared decisions and the [diagram](architecture.html)
shows the target. Change 5 awaits selection.

## Delivery order

| Change | Depends on | Acceptance decision |
|---|---|---|
| 1. [`verification-runtime`](../../completed/2026/verification-runtime.md) · complete | — | Direct and queued work share one Vala engine. Hosted checkpoints and caller behavior are preserved. Merged in #308 at `72676a08b0`. |
| 2. [`verification-replay`](../../completed/2026/verification-replay.md) · complete | 1 supplies the engine and restart journey | A fresh engine resumes from a claim and selected incremental history alone. Verified next effects, spend, ordered result, bounded memory and linear growth. Production retains cumulative checkpoints. Merged in #312–#316 at `c45b9f468`. |
| 3. [`verification-storage`](../../completed/2026/verification-storage.md) · complete | 2 supplies validated recovery | On a fresh installation, real workers survive takeover and restart. Admission, selection, settlement, publication, readers, groups and dispatch agree on the winner. Keep settled queue rows. Merged in #320–#333 at `5430a299bc`. |
| 4. [`verification-retirement`](../../active/verification-retirement/design/notes.md) · tasks proposed | 3 supplies published terminal identities | Each producer submits the same kind of job and owns its decisions. Drain every eligible job. Preserve bounded manual retries, authorized reads and delivery. Reconcile retained rows, receipts, WAL and unused history. Close the rebuild. |
| 5. `verification-throughput` | 3 supplies a measured hosted workload | Improve direct completions per second or client p99 at the same load while preserving work, evidence and every per-case limit. Accept independently. |

Changes 4 and 5 can proceed independently after 3 where writes and test
resources allow. Fix regressions in the change that introduces them.
Throughput work requires evidence of a bottleneck.

## Starting a change

Start from current `main` and follow the [shared workflow](../../spec-driven-development.md#change-artifact-lifecycle).
Open only the selected packet. Carry forward the [applicable commitments](design.md#decision-record)
and reuse accepted evidence. Verify the first working consumer before
dependent rollout. Keep the [storage cutover](design.md#integration-activation-and-release)
atomic where a partial switch could expose two continuations.

[Performance objectives](design.md#required-benchmarks) are distinct from
permission to run benchmarks. Rebuild acceptance covers changes 1–4.
Release and deployment require separate decisions.
