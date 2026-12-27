# Verification engine roadmap

Status: finalized

**[Verification storage revision 1](../../active/verification-storage/spec.md) is approved.**
[Proposed tasks](../../active/verification-storage/tasks/TASK-001-hosted-restart.md#delivery-order-and-shared-evidence) start with a hosted restart on isolated stores. Runtime and replay are complete.

The [design](design.md) records shared decisions and the [diagram](architecture.html)
shows the target. Changes 4 and 5 await selection.

## Delivery order

| Change | Depends on | Acceptance decision |
|---|---|---|
| 1. [`verification-runtime`](../../completed/2026/verification-runtime.md) · complete | — | Direct and queued work share one Vala engine. Hosted checkpoints and caller behavior are preserved. Merged in #308 at `72676a08b0`. |
| 2. [`verification-replay`](../../completed/2026/verification-replay.md) · complete | 1 supplies the engine and restart journey | A fresh engine resumes from a claim and selected incremental history alone. Verified next effects, spend, ordered result, bounded memory and linear growth. Production retains cumulative checkpoints. Merged in #312–#316 at `c45b9f468`. |
| 3. [`verification-storage`](../../active/verification-storage/design/notes.md) · tasks proposed | 2 supplies validated recovery | On a fresh installation, real workers survive takeover and restart. Admission, selection, settlement, publication, readers, groups and dispatch agree on the winner. Keep settled queue rows. |
| 4. `verification-retirement` | 3 supplies published terminal identities | Eligible rows drain safely. Keyed retries, authorized reads and delivery survive deletion. Account for pins, receipts, WAL and unused history. Close the rebuild. |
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
