# Verification and Gateway benchmarks

**Completed** on 2027-01-01 for `SPEC-verification-benchmarks` approved
revision 2 at `main` `e98174461` (PRs
[#355](https://github.com/bohmian-ai/wyrd/pull/355),
[#378](https://github.com/bohmian-ai/wyrd/pull/378),
[#380](https://github.com/bohmian-ai/wyrd/pull/380)–[#384](https://github.com/bohmian-ai/wyrd/pull/384),
plus upstream Arrow pool fix [`bohmian-ai/arrow-rs#1`](https://github.com/bohmian-ai/arrow-rs/pull/1)
pinned at `36b5f638eac388a87a72fc8dd182d98c6ea88172`). All five
implementation slices (`TASK-001`–`TASK-005`) and the integrated repair
passed independent read-only Codex `gpt-6.3-astra` medium review. Final
`$wyrd-change-review` returned **PASS** on `e98174461` across
`REQ-001`–`REQ-019`.

Developers can now run the seven-case Verification L1 sweep and five-case
Gateway L1 sweep on Fast (`10 s` warmup + `3 × 10 s`) and Full (`--soak`,
`30 s` warmup + `3 × 30 s`) clocks with shared readers, diagnostics and
reconciliation; all live L2 benchmark execution across Verification,
Gateway and Bifrost is retired while preserving historical L1/L2 record
readers and ClickBench; and the opt-in four-gateway leaderboard compares
Wyrd, LiteLLM Proxy, Maxim Bifrost, Kong AI Gateway and a provider-only
control on one synthetic 8,000-token document workload in buffered and
streaming modes.

**Linux benchmark execution remains separately authorized.** Under the
maintainer's macOS implementation-only exception, optimized `dist` LTO
builds, live Mac L1 sweeps, `samply`/`pprof` captures, the Linux
three-host leaderboard pilot, live `/proc/<pid>/smaps_rollup` PSS
validation, official baselines and publication are explicitly deferred to
Linux. See [deferred Linux follow-ups](#deferred-linux-follow-ups).

## Landed changes

| Slice | PR | Landed commit | Scope |
|---|---|---|---|
| Packet baseline | [#355](https://github.com/bohmian-ai/wyrd/pull/355) | `f0c068ed8` | `AGENTS.md` Linux `/proc`/cgroup benchmark-measurement exception, `SPEC-verification-benchmarks` rev 2, retired `changes/backlog/gateway-benchmarks/spec.md`, updated initiative docs |
| `TASK-001` | [#378](https://github.com/bohmian-ai/wyrd/pull/378) | `aa3a52366` | Single-Assert direct Verification across Rust, Python and TypeScript; queued durable-completion credit (distinguishing first wins from replays and stale claims through commit); hosted reconciliation; pinned Arrow `TrackedReservation` pool leak fix |
| `TASK-002` | [#380](https://github.com/bohmian-ai/wyrd/pull/380) | `1de47a4fe` | Gateway L1 Fast and Full clocks, per-window 1,000-sample checks on c1 and both stream handoffs, per-request metadata and payload capture verification, shared L1 comparison reader, extracted open-loop scheduler |
| `TASK-003` | [#381](https://github.com/bohmian-ai/wyrd/pull/381) | `7e4f7ef77` | Standalone `crates/vala/vala-verify-bench` (`verification-engine` binary) for engine c1/c64, Mixed Rust direct+queued case with confirmed half-solo queue reference gating, seven-case Verification default (`Fast` / `--soak` `Full`), selective SDK addon builds, shared-rate SDK bracketing, Linux-only committed-tree history rules |
| `TASK-004` | [#382](https://github.com/bohmian-ai/wyrd/pull/382) | `9947d11e8` | Repository-wide retirement of live L2 tasks (`bench:l2:*`, L2 `bench:smoke`), CLI dispatch/flags, `client_queue/*`, `gateway/capacity.rs`, `query/competing.rs` and calibration; preserved historical L1/L2 readers, ClickBench and surviving L1 consumers |
| `TASK-005` | [#383](https://github.com/bohmian-ai/wyrd/pull/383) | `5792af09a` | Dedicated `leaderboard` binary (`crates/wyrd/wyrd-capacity/src/bin/leaderboard/`), `mise run benchmark:gateway:leaderboard` and `--smoke`, 8,000-token corpus and simulated provider (1.18 s buffered, 200 ms + 49×20 ms streaming), pinned product configs under `benchmarks/leaderboard/`, 401/403 denial checks, uninterrupted one-clock 60 s metadata-only reconciliation, Linux `/proc/<pid>/smaps_rollup` PSS collector, regenerated buffered/streaming tables |
| Integrated repair (F1) | [#384](https://github.com/bohmian-ai/wyrd/pull/384) | `e98174461` | Rounded shared scheduler lateness upward (`div_ceil(1_000)`) in `wyrd_capacity::capacity::schedule` so `5,000,000 ns` passes (`VALID`) and `5,000,001 ns` invalidates Gateway's `<= 5 ms` limit |

## Lasting decisions and owners

All durable contracts, commands, configurations and rules live with their
owning files:

- **Benchmark workflow, L1/leaderboard rules and history eligibility:**
  [benchmarks/README.md](../../../benchmarks/README.md),
  [benchmarks/AGENTS.md](../../../benchmarks/AGENTS.md),
  [TESTING.md](../../../TESTING.md),
  [mise.toml](../../../mise.toml) and
  [AGENTS.md](../../../AGENTS.md#locked-decisions) (read-only Linux `/proc`
  and cgroup benchmark-measurement exception).
- **L1 harness, shared scheduler and historical readers:**
  [crates/wyrd/wyrd-capacity/src/capacity/schedule.rs](../../../crates/wyrd/wyrd-capacity/src/capacity/schedule.rs),
  [crates/wyrd/wyrd-capacity/src/bin/capacity/](../../../crates/wyrd/wyrd-capacity/src/bin/capacity/),
  [scripts/benchmarks/l1.sh](../../../scripts/benchmarks/l1.sh) and
  [crates/vala/vala-verify-bench/](../../../crates/vala/vala-verify-bench/)
  (standalone engine binary; zero `vala-*` dependencies in `wyrd-capacity`).
- **On-demand Gateway leaderboard:**
  [crates/wyrd/wyrd-capacity/src/bin/leaderboard/](../../../crates/wyrd/wyrd-capacity/src/bin/leaderboard/),
  [scripts/benchmarks/leaderboard.sh](../../../scripts/benchmarks/leaderboard.sh)
  and [benchmarks/leaderboard/](../../../benchmarks/leaderboard/) (pinned
  Wyrd without `bench`, LiteLLM Proxy, Maxim Bifrost and Kong AI Gateway
  configurations; opt-in and excluded from routine builds, L1 history and
  CI performance gates).
- **Production isolation:** zero un-gated benchmark code in production
  server crates (`wyrd-server*`, `wyrd-gateway`, `vala-*`, `skald-*`,
  `wyrd-sql`). `wyrd-server` benchmark instrumentation compiles strictly
  behind `#[cfg(feature = "bench")]`, and the leaderboard measures the
  shipped `wyrd-server` build without `bench`.

## Acceptance evidence

- **TASK-001 (`aa3a52366`, PASS R2):** durable settlement credit, hosted
  reconciliation and SDK timing unit/integration tests; Arrow
  `TrackedReservation` pool leak resolved in `bohmian-ai/arrow-rs#1`.
- **TASK-002 (`1de47a4fe`, PASS R3):** Gateway L1 Fast/Full clock
  mechanics, independent 1,000-sample floor checks on c1 and both stream
  handoffs, capture integrity and shared comparison reader tests.
- **TASK-003 (`7e4f7ef77`, PASS R3):** 283 focused tests across
  `vala-verify-bench` and `wyrd-capacity`, Clippy `-D warnings`,
  formatting, `scripts/checks/deps.sh` and `mise run check:workspace-hack`.
- **TASK-004 (`9947d11e8`, PASS R1):** 261 focused tests, zero
  `bench:l2:*` or L2 `bench:smoke` tasks in `mise tasks ls --hidden`,
  identical `report` / `compare` / `results` output across 34 saved
  historical L1/L2 records and 5 compare pairs, and pre-/post-removal
  real server + PostgreSQL debug smokes for `direct-verify-model-c1`
  (`gateway.wait.*` metrics) and `ui-sql/memtable-ui-c1` (real Gateway
  seeding and query validation).
- **TASK-005 (`5792af09a`, PASS R3):** 291 focused tests,
  `mise run lint:workspace:governance` (exit 0), Clippy, formatting and
  `deps.sh`; real macOS arm64 `--smoke` (`20270101T181904Z`, exit 0 in
  227.78 s) across all five paths × both modes (10 runs, 100% persisted
  metadata-only log reconciliation, 401/403 denial checks before upstream,
  0 errors, byte-for-byte `--report` table regeneration, zero leftover
  containers/volumes).
- **Integrated repair (`e98174461`, PASS):** 292 focused tests including
  `a_nanosecond_past_the_lateness_limit_invalidates_the_case` (`5,000,000 ns`
  `VALID` vs `5,000,001 ns` `INVALID`), `mise run lint:workspace:governance`,
  Clippy, formatting and `git diff --check`.

## Deferred Linux follow-ups

Approved by the maintainer under the macOS implementation-only exception;
each requires separate authorization on prepared Linux hosts:

- Optimized `dist` LTO builds (`mise run bench:build` and leaderboard
  `dist` runs) and official performance baselines.
- Live seven-case Verification L1 sweeps (`Fast` and `--soak` `Full`),
  live Mixed overlap, engine c64 drain timing, confirmed solo queue
  reference and highest shared SDK rate bracketing on the designated Linux
  history host (`benchmarks/verification-host`).
- Live Gateway L1 Fast and Full sweeps (including high-volume unpaced
  readback within the 150 s allowance) and symbolized CPU/heap profiling
  captures (`samply` and `pprof`).
- Three-host Linux Gateway leaderboard pilot at 200 req/s, live
  `/proc/<pid>/smaps_rollup` peak sampled stack PSS collector validation
  (shared mapping residency + private allocation + incomplete coverage
  refusal), official reversed-order confirmation, rankings and publication.
