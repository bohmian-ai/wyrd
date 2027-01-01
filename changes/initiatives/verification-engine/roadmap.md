# Verification engine roadmap

Status: finalized

**[Verification and Gateway benchmarks](../../completed/2027/verification-benchmarks.md)
are complete** at `main` `e98174461` (PRs #355, #378, #380–#384). Both L1
suites, live L2 retirement and the four-gateway leaderboard (with passing
macOS `--smoke`) are landed; official Linux sweeps and the Linux leaderboard
pilot remain separately authorized.

[Closeout passed](../../completed/2026/verification-engine-closeout.md#acceptance-evidence)
on `main` at `3ae3a8f55`. Durable completion credit, hosted reconciliation
and surviving L1/historical readers are verified in the
[completed benchmark record](../../completed/2027/verification-benchmarks.md#acceptance-evidence).

The [initiative design](design.md) records shared decisions and the
[diagram](architecture.html) shows the architecture. A measured
Verification baseline precedes change 5.

## Delivery order

| Change | Depends on | Acceptance decision |
|---|---|---|
| 1. [`verification-runtime`](../../completed/2026/verification-runtime.md) · complete | — | Direct and queued work share one Vala engine. Hosted checkpoints and caller behavior are preserved. Merged in #308 at `72676a08b0`. |
| 2. [`verification-replay`](../../completed/2026/verification-replay.md) · complete | 1 supplies the engine and restart journey | A fresh engine resumes from a claim and selected incremental history alone. Verified next effects, spend, ordered result, bounded memory and linear growth. Hosted checkpoints stayed in place until change 3. Merged in #312–#316 at `c45b9f468`. |
| 3. [`verification-storage`](../../completed/2026/verification-storage.md) · complete | 2 supplies validated recovery | On a fresh installation, real workers survive takeover and restart. Admission, selection, settlement, publication, readers, groups and dispatch agree on the winner. Settled rows stayed until change 4. Merged in #320–#333 at `5430a299bc`. |
| 4. [`verification-retirement`](../../completed/2026/verification-retirement.md) · complete | 3 supplies published terminal identities | Each producer submits the same kind of job and owns its decisions. Eligible jobs drain once proven published; bounded manual retries, authorized reads, approvals, and delivery survive removal. Merged in #340 and #342–#350 at `6708327d1`. |
| [Verification closeout](../../completed/2026/verification-engine-closeout.md) · complete | 1–4 | Python status, admission guidance, stalled settlement, live ownership and retained SQL access verified. 731/731 integrated checks passed across #352 and #353. Record landed in #354. |
| [Verification and Gateway benchmarks](../../completed/2027/verification-benchmarks.md) · complete | Rebuilt engine | Seven-case Verification L1, five-case Gateway L1, repository-wide live L2 retirement, preserved historical readers and four-gateway leaderboard (`--smoke` verified on macOS). Merged in #355, #378, #380–#384 at `e98174461`. |
| [Gateway leaderboard pilot](../../completed/2027/verification-benchmarks.md#deferred-linux-follow-ups) · unmeasured | Working comparison harness and prepared Linux hosts | When authorized, validate equal work, logging and `/proc/<pid>/smaps_rollup` PSS at 200 req/s before freezing v1. Publish only qualified results with separate approval. |
| Official performance baseline · unmeasured | Accepted harness on the designated Linux benchmark host | When authorized, confirm the solo queue reference, establish the highest shared SDK rate and retain qualifying Full evidence per [benchmarks/README.md](../../../benchmarks/README.md). |
| 5. `verification-throughput` | A measured bottleneck | Improve direct completions/s or client p99 at matched load while preserving work, evidence and every [performance objective](design.md#required-benchmarks). |

## Verification L1

- **Engine c1 and c64** run an empty Verifier in memory with one or 64
  Rust tasks on 16 worker threads. Report executions/s separately from
  hosted requests/s.
- **Direct Rust, Python and TypeScript** each run a single Assert on 2 KiB
  of JSON at 3,000 requests/s total, with up to 64 calls in flight per
  independent SDK run. Require client p99 below 2 ms and server p99 below
  500 µs. Search for the highest common passing rate separately.
- **Queued Rust** keeps 64 jobs outstanding and counts unique durable
  completions. **Mixed Rust** repeats direct Rust alongside a queue paced
  at half the baseline solo rate, with up to 64 outstanding on each path.
  Both latency limits must hold without backlog growth or lost evidence.

The first mixed result uses half the solo queue rate from the same sweep
and stays provisional. Confirm the rate independently on the unchanged
build, then hold the mixed load fixed across builds. Mac results stay local.
Only complete, clean, unprofiled VALID Full sweeps with a confirmed
reference on the designated Linux host qualify for history.

Fast uses 10 s warmup and three 10 s windows per case. Full uses 30 s
warmup and three 30 s windows and retains Agent workloads. Preserve CPU,
heap, allocation and phase diagnostics on both clocks. The official Linux
run can follow acceptance of the harness on macOS.

## Gateway in the same packet

- [Gateway L1](../../../benchmarks/README.md)
  covers five routine cases and three targeted controls. Compare the
  64 KiB metadata and payload cases, then verify both clocks, pacing,
  capture integrity and diagnostics.
- [The public leaderboard](../../../benchmarks/README.md)
  compares Wyrd, LiteLLM Proxy, Maxim Bifrost and Kong AI Gateway against
  a provider-only control. The macOS smoke (`--smoke`)
  runs one stack at a time in buffered and streaming modes. At 5 requests/s,
  2 s warmup and 5 s measurement per run give 70 s of scheduled traffic.
  Keep the results local and unranked. The Linux pilot starts at 200
  requests/s with 6 min 40 s of scheduled traffic. Both budgets exclude
  setup, drain, log checks, cleanup and reporting. Neither mode runs
  during an L1 sweep.

## Starting a change

Start from current `main` and follow the [shared workflow](../../spec-driven-development.md#change-artifact-lifecycle).
Open only the selected packet. Carry forward the [applicable commitments](design.md#decision-record)
and reuse accepted evidence. Verify the first working consumer before
dependent rollout. Keep the [storage cutover](design.md#integration-activation-and-release)
atomic where a partial switch could expose two continuations.

[Performance objectives](design.md#required-benchmarks) are distinct from
permission to run benchmarks. Rebuild acceptance covers changes 1–4.
Release and deployment require separate decisions.
