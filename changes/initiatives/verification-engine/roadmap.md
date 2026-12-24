# Verification engine roadmap

Status: finalized

**[Verification runtime](../../active/verification-runtime/design/notes.md) has a finalized design.**
[Specification revision 1](../../active/verification-runtime/spec.md) is approved for planning.
The [proposed tasks](../../active/verification-runtime/tasks/README.md) start with direct execution.
The first working path runs a direct Assert
through the production evaluator with in-memory resources. The same check
through the hosted route returns the same ordered judgment. This first
usable path separates execution from infrastructure while keeping storage
stable.

The [initiative design](design.md) and [diagram](architecture.html) describe
the target. Each change has its own packet and acceptance decision.
Changes 2–5 await selection. Implementation requires an approved spec.

## Delivery order

| Order | Change | Outcome that closes the change |
|---|---|---|
| 1 | `verification-runtime` | Direct and queued callers use one four-crate Vala engine with in-memory or server resources. Preserve current production checkpoints, routes and results. Move token estimation to Skald providers. Isolate evaluation and history test builds with Hakari. Confirm caller parity and no extra boundary cost or waits. |
| 2 | `verification-replay` | A fresh instance of that engine resumes from a claim and selected incremental history alone. Prove identical next effects, budgets and ordered outcomes, bounded memory and linear growth. Measure standalone recovery. Production still uses its existing storage. |
| 3 | `verification-storage` | On a fresh installation the server admits, resumes, settles and publishes through the two Bifrost tables. Prove takeover and restart with real storage. All readers, groups and dispatch agree on the winner. Run the hosted benchmarks. Retain settled queue rows. |
| 4 | `verification-retirement` | Bounded sweeps remove eligible queue rows. Keyed retries, dispatch and authorized reads still work. Account for remaining pins, receipts, WAL and unused history. This completes the rebuild. |
| 5 | `verification-throughput` | Use the hosted measurements from 3 to improve direct completions per second or client p99 at the same load. Preserve all work, evidence and per-case limits. |

Land 1, then 2, then 3. **4 and 5 can run in parallel after 3.** The
rebuild closes with 1–4. Throughput has independent acceptance. Resolve
each regression in the change that introduced it. The [optimization
candidates](design.md#throughput-opportunities) are alternatives to
evaluate against the measured bottleneck.

## From design to acceptance

- Prepare and check the [combined source](design.md#integration-activation-and-release)
  separately. For runtime, target `verification-engine` as specified in the
  [task plan](../../active/verification-runtime/tasks/README.md). Integrate into `main` later.
- Open only the selected change. Start its [design, spec and plan](../../spec-driven-development.md#change-artifact-lifecycle)
  from the shared decisions and current owners. Use [coherent PRs](../../spec-driven-development.md#task-contract).
  Name the input, observable checkpoint, failure
  it detects and smallest checks covering the affected behavior. Reuse
  existing proof. Verify the first working slice on the target branch before rollout.
- Prepare the storage adapters and consumers against the same isolated
  records. Land safe prerequisites first. Switch production readers and
  writers together where required to preserve one selected continuation.
- [Benchmarks](design.md#required-benchmarks) begin with changed behavior
  in 2. Run only affected checks during tasks and intermediate reviews.
  At rebuild closeout reuse merged evidence, verify the integrated
  fresh-install journey and build costs, and run `mise run gate` once.
  Keep release authorization separate.
