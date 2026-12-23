# Gate and CI timing evidence

## What was scanned

Working files over `02760d6e41a1cd9081dc8d788f5603287e3b69bd`, including untracked split crates and moved tests. The [inventory](inventory.csv) uses existing files from Git's tracked and nonignored untracked lists, excluding change packets. It includes shell scripts named with the test prefix as uncounted entries. It covers source outside the gate too, including live, scheduled and benchmark tooling. The initial census ran no builds, tests, benchmarks or remote jobs. The [follow-up selector audit](monorepo.md#routing-after-the-crate-split) ran local routing checks and inspected Cargo feature resolution.

| Source | Files | Declarations |
|---|---:|---:|
| Rust under src, including nested test modules | 956 | 6,702 |
| Rust under tests outside src | 284 | 2,208 |
| Python SDK | 113 | 911 |
| Python scripts and benchmark tooling | 3 | 19 |
| TypeScript SDK | 67 | 388 |
| UI including brand tests | 16 | 74 |
| Docs | 11 | 85 |
| Shell entry points | 13 | uncounted |
| Total | 1,463 | 10,387 |

The scan counted line-leading Rust test and tokio test attributes, Python test_ function definitions including async, and JS/TS test or it calls including common modifiers. It found 825 Rust ignore attributes. These often assign a journey to a dedicated lane. Counts do not resolve cfg, macros, parameter expansion, imported aliases, doctests or runtime skips. Server and fixture columns count textual references and sleep calls in whole files, including helpers and production code. They are triage signals only. The last four columns come from [single-path selection](monorepo.md). The Linux matrix count excludes separate platform, docs, UI and image jobs. Empty affected-package fields denote full or Bifrost routing.

## Time evidence

[Recorded Linux measurements](../../../active/platform-console/design/rust-build-cycle-evidence.md#L134) on a related working tree include installed CLI 28m10s, identity 4m04s, identity UI 1m38s, board 1m32s, gateway 1m36s and storage 50s. Those six standalone observations total **37m50s**. They do not establish a warm gate floor. They include different prerequisite and cache states. The same report lists failures in usage, policy citations, hosted compaction and Vortex. Recheck them before treating a run as complete. Standalone operator, peer, Kind, release cost and benchmark tasks are not extra terms to add to the gate.

Historical GitHub run and job timestamps, rounded to seconds. Links go to the original runs. These older successful workflows used separate TS and Rust journey jobs and a different dependency stage. They predate the current build split. Detailed logs for the October PR returned HTTP 410. Job times include startup and teardown and overlap each other.

| Successful run | End to end | Rust journeys | Rust families | Bifrost | TS |
|---|---:|---:|---:|---:|---:|
| [Oct 29 full PR](https://github.com/bohmian-ai/wyrd/actions/runs/40879516611) | 72m39s | 68m00s | 44m56s | 36m05s | 35m07s |
| [Oct 28 nightly](https://github.com/bohmian-ai/wyrd/actions/runs/40689418761) | 85m56s | 61m31s | 50m42s | 42m51s | 26m55s |
| [Oct 29 nightly](https://github.com/bohmian-ai/wyrd/actions/runs/40876221577) | 89m16s | 61m14s | 34m02s | 34m35s | 32m27s |
| [Oct 30 nightly](https://github.com/bohmian-ai/wyrd/actions/runs/41056992194) | 78m27s | 44m55s | 44m10s | 34m36s | 21m54s |

The [Dec 23 run](https://github.com/bohmian-ai/wyrd/actions/runs/51220932653/job/158210710512) on a different SHA failed during locked mise installation. Its combined job reports a missing CMake Linux x64 checksum and pnpm sidecar. The [current lock](../../../../mise.lock#L38) has URLs without those CMake checksums and references an absent `.mise/locks/npm-pnpm/11.4.0`. Regenerate through the owning tool and include the referenced assets. Validate a fresh locked install on supported runners. Keep checksum enforcement. This failure says nothing about test speed.

## Proposed execution model

**Local.** [mise.toml](../../../../mise.toml#L32) runs one task at a time. Traversing the gate's declared depends edges finds 66 tasks including aggregates and 24 direct Postgres wrapper occurrences. Nested invocations and script internals may add work. Keep one Cargo owner per checkout as [TESTING.md](../../../../TESTING.md#L88) requires. Move repeated build prerequisites into the same task graph, preserve standalone commands and isolate the unembedded build from all embedded consumers. Keep code generation and package rewrites out of concurrent readers. Reuse the existing Postgres and identity wrappers within compatible groups. For one test runner, schedule long independent cases early subject to nextest exclusivity. Never start multiple independent nextest pools against the same cluster assuming their limits combine.

If the warm serial total still exceeds the hour, profile which immutable, already-built portions of pytest, Vitest or browser execution can overlap without Cargo, package writes, shared homes, fixed ports or shared Postgres. Start with two independent groups on distinct wrapper projects and make the parent reap both on error or cancellation. Count peak memory, connections and slowdown of siblings. Keep sensitive timing assertions separate. Do not raise global mise jobs. If the necessary work alone exceeds an hour, report the measured shortfall and resolve the responsible lane before broadening concurrency.

**Full CI.** The [selector](../../../../.github/scripts/select-ci.py#L184) combines eight gate shards into seven workers. The [workflow](../../../../.github/workflows/lints-test.yml#L89) executes TS then Rust journeys sequentially on one 8 CPU, 16 GiB RunsOn worker to reuse builds. The current full-run summary only times whole shards. [Nightly](../../../../.github/workflows/nightly.yml#L25) uses that same plan plus independent Postgres checks. Full PR CI also waits on SDK platform jobs, UI when selected, Debian amd64 and arm64, and the serial Rocky bundle → image chain. Compare the slowest finish against workflow creation, including the final required job. Keep each image's exact runtime, restart and identity proof. A full workflow can miss the target even with every individual job below an hour.

Optimize the existing runners first. The maintainer agreed to one additional RunsOn worker for installed CLI journeys **if the combined worker remains over budget**. It owns the toggled binary and fresh-install state. Leave TS, SDK, examples and identity together initially to reuse the native builds. Compare the maximum finish of both new workers against the old finish, including extra setup, duplicated builds, disk, cache restore, queueing and runner-minutes. If the remaining worker dominates, evaluate separating TS and Rust journeys instead within the same runner budget. Additional spending requires a separate decision. Maintain one cache writer per compatible backend and key. Preserve scoped selection, required job checks and nightly parity. Apply the same analysis to the Rocky chain if it sets the finish. Test moving only host-side prerequisites before the bundle arrives, preserving architecture and artifact identity. Do not shorten timeouts to claim success.

## Distributing Rust family tests

Today [one worker](../../../../mise.toml#L2338) runs the Wyrd, Skald, Vala and shared families in sequence. A smaller crate can compile faster while waiting just as long behind the other families. Separate the logical family from its CI worker assignment. Preserve the ordinary local commands and the single Cargo owner in each checkout.

Use the [existing matrix planner](../../../../.github/scripts/select-ci.py#L193) to distribute disjoint package groups among compatible existing workers. Keep the family runner's metadata discovery and package filter. In CI pass each worker its own intersection with the selected packages. Omit empty intersections explicitly. An absent or empty filter means all packages to the current runner. A new crate must enter its family even when there is no timing history.

Group packages by build features, dependencies and service needs first. Use job and test durations to move work from the last finisher to workers with spare time. Keep compatible builds together when moving them would repeat expensive linking, provisioning or cache restores. Run each worker's Cargo steps serially. Avoid a worker per crate. Compare the later finish of affected workers including queue and setup, and report total runner-minutes. Rebalance within the existing allocation. The conditional installed CLI worker remains the only approved increase.

Use one assignment for full PR and nightly gate work. Preserve the independent nightly Postgres checks, platform coverage, cache writer rules and image chain. Compare the union of executed cases with expected family membership and required features independently of the partitioner. A duplicate in one environment cannot offset a missing case elsewhere. Check the final required result with a failed, cancelled or missing selected partition and a deliberately unselected job. The latter may skip. Verify both full and scoped plans using the real workflow inputs and job summaries.

## Proof of an hour

- After the changes, verify a warm local full gate with ordinary dependency and compiler caches, a representative local edit, no manually provisioned services and all normal setup inside the clock. Use the complete continue-on-error aggregate for diagnosis. Count failures and skips. Report cold local separately.
- Report post-change full PR and nightly results by runner, cache state and change class. Measure queue, checkout, tools, restore, compile/link, fixture setup, execution, cleanup, cache save and required checks. Include cache misses in CI. Use existing task logs and runner reports with per-test elapsed, outcome and lane identity. Keep summaries on failure. Separate total compute from elapsed time.
- Proposed planning budgets are 55 minutes of local work with five minutes of headroom, and 50 minutes for the longest CI branch including its setup with ten minutes left for selection, queues and finalization. These are targets. For a measured time T, the required saving is at least T minus the budget. Never sum simultaneous waits as wall-time savings.
- Compare the agreed retirement map and intended test IDs with the post-change collected and executed IDs, keyed by surface, package, binary, test and environment. Map each intentional consolidation to its surviving assertion. Check scoped, full and standalone routing, reordered fixtures, failure cleanup and a deliberately broken observable for each consolidation family. Missing expected cases, unhandled skips and unsuccessful runs cannot demonstrate the target.
- The maintainer requires three consecutive successful warm local full gates and three consecutive successful end-to-end full CI runs, each strictly below 3,600 seconds. Include CI queueing and setup through the last required check. Then track the distribution and every miss. Report the maximum, runner-minutes and any failures. Three successes do not establish a long-run percentile.
