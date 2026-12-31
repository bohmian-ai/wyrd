# Verification and Gateway benchmark delivery

[Approved revision 2](../spec.md) · [Finalized design](../design/notes.md#integrated-acceptance)

| Task | Needs | Result a developer can use |
|---|---|---|
| [001 · Direct and queued](TASK-001-direct-and-queued.md) | — | Select single-Assert workloads in all three SDKs and measure durable queue completions. |
| [002 · Gateway L1](TASK-002-gateway-l1.md) | — | Run Gateway on Fast and Full with trusted capture checks, shared L1 comparison and working diagnostics. |
| [003 · Seven-case Verification sweep](TASK-003-seven-case-sweep.md) | 001 and 002 | Run the new default using 001's hosted cases and 002's proven clocks and readers. |
| [004 · Retire L2](TASK-004-retire-l2.md) | 002 and 003 | Remove all live L2 execution after both L1 suites pass. Preserve historical readers and surviving consumers. |
| [005 · Gateway leaderboard](TASK-005-gateway-leaderboard.md) | — | Run the four real products and provider control in both modes and regenerate the two unranked tables. |

001 proves the difference between acceptance and durable completion before
Mixed relies on it. Gateway already has its five cases, so 002 can exercise
the shared clocks and readers without waiting for new Verification workloads.
Keep destructive removal separate until both proofs exist. The leaderboard
uses a different workload and needs neither L1 cutover nor L2 retirement.

## Shared boundaries

- Reconcile the [Bifrost handoff](../design/notes.md#one-registry-two-clocks)
  with the delivery base. Reuse landed work or fill only the gaps in the
  existing registry, launcher, driver and readers. The other checkout is
  unnecessary. Preserve ClickBench, operational behavior, public APIs and
  prior record meanings between merges. Switch behavior, help, guidance
  and checks together for each category.
- 001 owns the Verification workload and its explicit case rows. 002 owns
  the shared selection and record behavior, and Gateway L1. Coordinate edits
  to `cases.tsv`, `experiment.rs`, CLI dispatch, `mise.toml` and benchmark
  guidance. Recheck the combined selection and reader paths in 003.
  005 may share Gateway fixtures, timing helpers, command registration or
  build inputs. Coordinate with 002 as it moves the paced scheduler out
  of L2. Reuse compatible scheduling behavior without inheriting L1's
  client limits. Keep the leaderboard independent of live L2 code and
  out of routine builds.
- Use [the benchmark workflow](../../../../benchmarks/AGENTS.md) with
  explicit authorization on a quiet macOS arm64 host. Run one benchmark
  at a time. Serialize Cargo work sharing a checkout or target directory.
  These resource constraints do not create task dependencies.

## Evidence shared by the tasks

Follow [focused verification](../../../../TESTING.md#which-lane-do-i-run).
Add the [execution record](../../../implementation-execution.md#execution-record)
to each numbered entry. Record the revision, command, observation, assertion
or artifact and limits once. Link equivalent evidence. At handoff inspect
affected assertions and apply relevant format, lint and boundary checks.
Credit [selected CI](../../../../TESTING.md#what-ci-selects) only for checks
that actually ran with matching inputs, setup and features.

Use [confirmed test names](../../../../TESTING.md#named-tests). For the
capacity binary use `mise exec -- cargo nextest run --locked -p wyrd-capacity --bin capacity --no-tests=fail -E '<exact filter>'`.
For default library tests use `mise run dev:test -- <package> '<exact filter>'`.
Use the owning setup for PostgreSQL, bench features and SDK runtimes.
[`test:bench:journeys`](../../../../mise.toml#L951-L963) runs weekly or
manually. [`test:benchmark:l1`](../../../../mise.toml#L965-L969) exercises
one case per category outside CI. Use it for a shared supervisor change
whose cleanup or record handling could break another category. Neither
lane establishes the required Mac benchmark results.

## Integrated acceptance

On integrated main check that both L1 commands and the separate leaderboard
remain selectable after removal, legacy records still render and no live
L2 path remains. Link 002's two Gateway sweeps, 003's seven-case run,
004's surviving consumers and 005's complete smoke. Reuse equivalent results,
repeating only checks invalidated by later edits. Missing proof leaves the
packet open. Linux pilot, official rate discovery, qualification,
publication and optimization require separate decisions.
