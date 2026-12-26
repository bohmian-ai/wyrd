# Verification runtime

**Completed** on 2026-12-26 for `SPEC-verification-runtime` revision 1 at
`main` `72676a08b0` ([PR #308](https://github.com/bohmian-ai/wyrd/pull/308),
squashed from `1cd342fe1d..83d7e8617b`). All 13 planned slices
(`TASK-001`–`TASK-013`), the integrated review remediation (F1–F3), the rebase
onto `main` (`1cd342fe1d`), and final `$wyrd-change-review` on `72676a08b0`
passed independent Codex `gpt-6.3-astra` medium review across `REQ-001` through
`REQ-010`.

Direct and queued verification now execute through one four-crate Vala engine
(`vala-verify`, `vala-verify-eval`, `vala-verify-history`, `vala-verify-agent`)
with either in-memory or server resources, preserving production checkpoints,
routes, error codes, authorization, and evidence while isolating evaluation and
history test builds and moving token estimation to `wyrd-skald-providers`. This
was [change 1](../../initiatives/verification-engine/roadmap.md#delivery-order)
of the verification engine rebuild, whose
[design](../../initiatives/verification-engine/design.md) and
[roadmap](../../initiatives/verification-engine/roadmap.md) govern changes 2–5
(`verification-replay`, `verification-storage`, `verification-retirement`, and
`verification-throughput`).

## Decisions and lasting constraints

- **One engine and four owners (REQ-001).**
  The server constructs one process-wide `vala_verify::VerificationEngine` at
  [runtime.rs](../../../crates/wyrd/wyrd-server-verification/src/runtime.rs) and
  delegates `execute`, `submit`, and `run_worker` through the same production
  implementation used with in-memory resources. The four crates own disjoint
  responsibilities:
  - [`vala-verify`](../../../crates/vala/vala-verify/src/lib.rs): composes the
    other three crates and owns admission ordering, scoped dispatch, live
    `RunState`, claim decisions, flushing, and fenced settlement.
  - [`vala-verify-eval`](../../../crates/vala/vala-verify-eval/src/lib.rs): owns
    the graph walk, readiness, fanout, attempts, approval waits, native checks,
    typed Drift judgment, trace/citation rules, tool spend, `ActionExecutor`,
    `CheckExecutor`, and synchronous `Checkpoints`.
  - [`vala-verify-history`](../../../crates/vala/vala-verify-history/src/lib.rs):
    owns cumulative checkpoint conversion to and from
    [execution state](../../../crates/wyrd-spec/src/verification/state.rs) using
    one shared decoder for recovery and inspection.
  - [`vala-verify-agent`](../../../crates/vala/vala-verify-agent/src/lib.rs):
    depends on evaluation and Skald, lazily binds declared capabilities, adapts
    media/answers/sessions over Skald-free `SessionState`, and owns shared
    schema-based verdict conversion.
  The host implements `ExecutionResources`, `VerificationRecording`, and
  `VerificationQueue`; it supplies no graph verdict, executor choice, or retry
  policy, and no SQL row, server state, or concrete outbox enters Vala.
- **Direct caller parity and admission order (REQ-002).**
  `VerificationEngine::execute` enforces workspace standing (`admit_tenant`,
  ported from `main`) before target resolution, followed by caller
  authorization, combined nonblocking input/result staging reservation, Bifrost
  ingress admission, execution capacity, and deadline tightening, returning the
  compact judgment without waiting for durability or visibility while staging
  asynchronously and creating no queue or recovery state.
- **Recoverable admission (REQ-003).**
  `VerificationEngine::submit` reserves queue capacity before staging one owned
  input across manual, scheduled/group, and PR origins; Scribe acknowledgement
  releases the continuation to the batched writer; disconnect after staging
  recovers by idempotency key; changed content conflicts without mutating the
  original admission.
- **Checkpoint recovery and fresh-engine replay (REQ-004).**
  Live graph mutations update `RunState` synchronously under a short mutex never
  held across `.await`, coalesce behind at most one in-flight cumulative
  snapshot on the bounded CPU encoding lane, and flush before retry, deferral,
  parking, or settlement. A fresh engine resumes from stored values alone
  without repeating recorded work or replenishing budgets. A hidden newer
  revision remains a known limitation of the current checkpoint protocol until
  change 2 (`verification-replay`).
- **Terminal delivery and ownership fencing (REQ-005).**
  `Claim::run` restores terminal decisions before exhaustion/expiry checks,
  drains started host work before returning `Stale` or releasing capacity,
  checks lease loss before staging result delivery, and settles through
  token-fenced `VerificationQueue::settle(&mut Lease)`. Shutdown stops claims,
  drains within grace, and releases abandoned work via borrowed
  `VerificationQueue::Late<'a>`.
- **Scoped execution, exact File identity, and live-source revocation (REQ-006).**
  Arrow sample scoring lives in
  [window.rs](../../../crates/vala/vala-drift/src/window.rs) and feeds typed
  Drift reports by value into `vala-verify-eval`. Agent execution binds lazily
  on demand; Skald owns prompting, tool turns, and compaction while Vala
  restores queued turns through `QueuedSession`.
  [Accepted authority](../../../architecture/wyrd-security-posture.md#L165-L187)
  is enforced on every protected call including Python `call_tool`, with
  asynchronous audit, no SYSTEM elevation, and zero upstream requests on
  denial or live source revocation. `RunState::publication_receipt` preserves
  descriptor-free replay lookup with zero storage/inventory reads, while
  `RunState::accept_publication` compares full `StoredObjectRef` descriptors
  (including `storage_path`) and returns `Conflict` if a different File with
  the same bytes/digest/length is proposed for an existing call.
- **No added hot-path cost (REQ-007).**
  Static dispatch, concrete futures, borrowed metadata, shared cold target
  lookups, and zero added HTTP requests, PostgreSQL/Bifrost statements, read
  waves, locks across `.await`, or external waits were verified across every
  moved boundary.
- **Provider accounting isolation (REQ-008).**
  Model-specific input token estimation and model tables live in
  [accounting.rs](../../../crates/skald/skald-providers/src/accounting.rs),
  shared by provider defaults, runtime, and mocks while keeping usage values and
  `reserved_output_tokens` in `wyrd-skald-spec`.
- **Independent builds and Hakari exclusions (REQ-009).**
  `vala-verify-eval` and `vala-verify-history` are excluded in
  [hakari.toml](../../../.config/hakari.toml) `[final-excludes]` so both build
  and test cleanly without `workspace-hack`, Arrow, DataFusion, Parquet,
  `vala-drift`, server crates, or Skald runtimes (transitively reaching only
  `wyrd-skald-spec` through `wyrd-spec`). Only `vala-verify-agent` directly
  imports Skald, with no edge to `vala-verify` or `vala-verify-history`.
- **Safe integration limits (REQ-010).**
  Replaced server graph runners, duplicate routing, and `HostedSessionStore`
  were removed with no compatibility aliases, schema migrations, wire-shape
  changes, or activation flags. Comparative build targets and verification
  benchmarks remain deferred to later initiative stages per
  [design.md](../../initiatives/verification-engine/design.md#required-benchmarks).

## Landed work

| Work | PR | `main` commit |
|---|---|---|
| `TASK-001`–`TASK-013` (four-crate Vala engine, Skald provider accounting, direct/queued/recovery/settlement/worker migration, integrated review remediations F1–F3, rebased onto `main` `1cd342fe1d`) | [#308](https://github.com/bohmian-ai/wyrd/pull/308) | `72676a08b0` |

Implementation slices `TASK-001`–`TASK-013` and integrated review remediation
PR [#307](https://github.com/bohmian-ai/wyrd/pull/307) were developed and
independently verified on `verification-engine`, transplanted onto `main`
(`1cd342fe1d`) after PR #261 and Vortex `ca4c38922` landed, re-verified on the
rebased tree, and squash-merged into `main` at `72676a08b0` under explicit
maintainer direction.

## Acceptance evidence

### Independent reviews

- All 13 task slices (`TASK-001`–`TASK-013`) passed independent read-only Codex
  `gpt-6.3-astra` medium review (with all task findings remediated before PASS).
- Integrated review closed three findings before PASS across `REQ-001`–`REQ-010`:
  - **F1 (REQ-006):** Enforced exact `StoredObjectRef` identity in
    `RunState::accept_publication` while keeping descriptor-free
    `publication_receipt`; mutation-verified via
    `state::tests::a_call_keeps_its_original_file` and
    `pg_durable_verifier_work::file_identity::a_reclaimed_call_refuses_a_same_digest_file`.
  - **F2 (REQ-006):** Repaired
    `pg_hosted_compaction::hosted_authority_grant_and_external_source_revocation`
    (test-only) to assert exact journal `ToolResult` codes, persisted compaction
    checkpoints before `Mcp` Card deletion, and all upstream HTTP requests.
  - **F3 (REQ-010):** Resolved all 10 `vala-verify` plus 1 `vala-verify-agent`
    `--all-targets` Clippy diagnostics without suppressions or artificial awaits.
- Rebase onto `main` (`1cd342fe1d..83d7e8617b`) and final `$wyrd-change-review`
  on `origin/main` (`72676a08b0`, identical tree SHA `01563e89b1`) passed
  independent Codex `gpt-6.3-astra` medium review.

### Build isolation and verification results

- **REQ-008 estimator-only rebuild proof:** Warm `cargo check --locked -p wyrd-skald-providers -p vala-verify-eval -p vala-verify-history -v` (234 fresh, 0 rebuilt) followed by a private edit in `crates/skald/skald-providers/src/accounting.rs` rebuilt only `wyrd-skald-providers` while `wyrd-skald-spec`, `wyrd-spec`, `vala-verify-history`, and `vala-verify-eval` stayed `Fresh` (reverted cleanly).
- **REQ-009 dependency trees & dev server `--timings`:** All 4 normal trees and
  both isolated `-e normal,build,dev` graphs verified against REQ-009; ordinary
  dev server build (`188.7s`, 22 rebuilt / 1275 fresh) showed zero duplicate
  feature variants, all four Vala crates compiling independently in 0.6s–2.2s,
  and `wyrd-server-verification` taking 136.7s (132.5s frontend / 4.2s codegen;
  separate `-Ztime-passes` showed 60.0s MIR borrow checking, confirming no
  monomorphization bloat).
- **Final rebased `main` (`1cd342fe1d..83d7e8617b`) local checks:**
  - `check:workspace-hack`, `check:deps`, `cargo fmt --all -- --check`,
    `git diff --check`, `--all-targets -D warnings` Clippy across all 4 Vala
    crates, `dev:lint -- wyrd-server-verification`, `cargo clippy --locked -p wyrd-testing --test server_verification -- -D warnings`,
    and `cargo check --locked -p wyrd-server -p wyrd-cli -p wyrd-mcp -p wyrd-ai`:
    all exit 0.
  - Vala & host unit suites: `vala-verify-history` 2/2, `vala-verify-eval`
    100/100, `vala-verify-agent` lib 20/20 + integration 36/36, `vala-verify`
    52/52, `vala-drift` 78/78, `wyrd-server-verification` lib 161/161.
  - Real PostgreSQL + Scribe + `wyrd-server` journeys: `server_verification`
    231/231 (`pg_verification_runtime` 68/68, `pg_direct_execution` 5/5,
    `pg_hosted_compaction` 3/3, `pg_durable_verifier_work` 22/22,
    `pg_hosted_artifacts` 23/23, plus all other `server_verification` modules),
    `server_registry` 48/48, `scribe` 1/1, CLI `github_journey` 5/5, MCP
    `verification` 32/32.
  - Prior integrated run on `verification-engine` also verified `sandbox_worker`
    18/18, `server` `verification_runtime` 40/40, Rust SDK 99/99, TypeScript SDK
    84/84, and Python SDK 105/115 (10 pre-existing citation/policy TDD baselines
    subsequently cleaned up on `main`).
- **Pre-existing `main` CI caveats at merge of PR #308:** Two inherited
  `1cd342fe1d` failures remained outside this packet (`examples/quickstarts/rust/Cargo.toml`
  in `lint:workspace:governance` and the macOS case-insensitive
  `Bindings.tsx`/`bindings.ts` collision in `ui:build:spa`; Linux `ui` passed).
  The maintainer authorized force-merging PR #308 past those pre-existing
  checks while leaving both tracked separately on `main`.

## Authorities

- [Verification architecture](../../../architecture/wyrd-design.md#L2610-L2650)
- [Security posture](../../../architecture/wyrd-security-posture.md#L165-L187)
- [Verification engine initiative design](../../initiatives/verification-engine/design.md)
- [Verification engine roadmap](../../initiatives/verification-engine/roadmap.md)
