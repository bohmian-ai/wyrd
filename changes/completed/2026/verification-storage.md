# Verification storage

**Completed** on 2026-12-28 for `SPEC-verification-storage` revision 2 at
`main` `5430a299bc` (PRs
[#320](https://github.com/bohmian-ai/wyrd/pull/320)–[#333](https://github.com/bohmian-ai/wyrd/pull/333)).
All thirteen implementation slices (`TASK-001`–`TASK-007` plus remediation and
`TASK-009`–`TASK-014`, replacing the combined `TASK-008` in
[#327](https://github.com/bohmian-ai/wyrd/pull/327)) passed independent
read-only Codex `gpt-6.3-astra` medium review across `REQ-001`–`REQ-015` and
were verified against their exact landed trees on `origin/main` (`5430a299bc`)
during `$wyrd-change-review`. The maintainer directed retiring the packet into
this historical record while integrated CI
([lints-test #629](https://github.com/bohmian-ai/wyrd/actions/runs/52421975815))
completes separately (see [Acceptance evidence](#acceptance-evidence)).

Fresh Wyrd installations now run one verification storage format:
`wyrd.verification_queue` in PostgreSQL owns leases, live status, and the
fenced selected `(accepted_revision, accepted_digest)` pointer, while two
private Bifrost tables (`bifrost.verification.execution_history` and
`bifrost.verification.executions`) hold immutable history, winning outcomes,
independent GitHub delivery records, and discovery lifecycle versions. A
replacement worker waits for the exact selected history, validates the chain
through revision zero, and resumes without repeating selected effects or
exposing competing branches. This was
[change 3](../../initiatives/verification-engine/roadmap.md#delivery-order) of
the verification engine rebuild; settled queue rows remain retained until
change 4 (`verification-retirement`).

## Decisions and lasting constraints

- **One format at activation, no compatibility paths (REQ-001, REQ-002).**
  Single forward migration
  [`20261220100000_verification_progress.sql`](../../../crates/wyrd/wyrd-sql/migrations/20261220100000_verification_progress.sql)
  renames `wyrd.verifier_executions` to `wyrd.verification_queue` in place on
  an empty installation, adds immutable `admission_at`, pointer columns
  `accepted_revision` and `accepted_digest` (both required when activated, both
  absent when unactivated), monotonic `lifecycle_version`, `publication_pending`,
  and the tenant-first partial index `verification_queue_publication_pending`,
  updating `wyrd.renew_verifier_leases` and `wyrd.complete_verifier_executions`
  while preserving grants, forced RLS, cancellation triggers, and prior applied
  migration checksums. All isolated test switches, superseded execution tables
  and grants, cumulative checkpoint recovery, and separate result retries were
  removed atomically at activation. No production toggle, dual write,
  compatibility reader, populated pre-release upgrade, or implicit reset exists.
- **Two physical Bifrost tables and four logical SQL grants (REQ-003, REQ-011).**
  [`bifrost-storage`](../../../crates/vala/bifrost-storage/src/tables/verification/mod.rs)
  and [`bifrost-oracle`](../../../crates/vala/bifrost-oracle/src/oracle/verification/sources.rs)
  register only `bifrost.verification.execution_history` (private input, direct
  outcomes, incremental queued facts, and independent GitHub delivery records)
  and `bifrost.verification.executions` (narrow lifecycle versions carrying the
  winning terminal pair and winning result fields only, with `result_id IS NOT
  NULL` required for judgment counts). Both tables share one immutable UTC
  admission day fixed before staging. Oracle enforces four independent
  tenant-scoped logical `TableUid` grants (`Summary`, `Input`, `Progress`,
  `Output`) alongside current parent `executions:read` before expressions,
  joins, counts, and paging locally and across peers, masking private
  candidates and diagnostic metrics (`RestrictedExec`) and keeping approvals,
  evidence, Files, Operator `deliveries`, and PR membership at their existing
  owners. Capture-time Scribe listing authorization (`TailAdmission`,
  `PEER_PROTOCOL_VERSION = 6` vs membership `TAIL_PROTOCOL_VERSION = 1`) binds
  physical `TableUid` separately from logical grants and derives `SYSTEM`
  solely from `PrincipalKind::System`. `PublishedBoundary` keeps
  `PublishedExec` subtrees on the coordinator while preserving remote peer
  scans for joined tables.
- **Direct and queued admission, hosted limits, and selected recovery (REQ-004–REQ-008).**
  Direct verify reserves both outbox items before effects and returns without
  queue, checkpoint, recovery, or persistence waits. Submissions, schedules,
  groups, and PRs admit via Vala's `submit_history`, committing revision zero
  only after Scribe acknowledges every input frame and preserving keyed retries,
  schedule cursors, group generations, PR reservation fences, and truthful
  no-input refusals. Hosted execution enforces 32 MiB / 50,000 logical facts
  (with 64 KiB / 1 fact closure reserve), hosted `action_bound`/`check_bound`
  maxima, first-consumer `TenantEvidence::consumed_by` attribution, and live
  memory charges for buffers, decoded copies, lifecycle error text, and grouped
  directories through drain (`Ends`). Replacement claims read the selected pair
  and original expiry together, stream backward through revision zero, collapse
  duplicates, reject corruption/incompatibility without dispatch or spend, and
  advance exactly one revision under token-fenced set-based updates with
  uncertain-reply reconciliation.
- **One disposition and restart-safe publication (REQ-009, REQ-010).**
  Workers release compute at graph exit while retaining claim capacity and
  renewal through token-fenced settlement, recovering exact result identity and
  timing on restart without rejudging. Cancellation and principal revocation
  win immediately in PostgreSQL during Scribe outage and suppress losing
  success and Operator dispatch. Lifecycle versions mark `publication_pending`
  atomically on admission and status transitions, retry bounded pages after
  restart (halving pages on directory pressure), clear only acknowledged
  versions, select the greatest committed version regardless of arrival order,
  and fail closed on conflicting terminal identities.
- **Consumers, delivery, and read budgets (REQ-012–REQ-015).**
  - **Groups:** Shared pinned-value resolution
    ([`groups/values.rs`](../../../crates/wyrd/wyrd-server-verification/src/groups/values.rs))
    resolves each nonempty level in one batched statement for both runner and
    detail outside the scheduling lock, preserving repeated slots, supplied
    inputs after refusal, missing values, `on_verdict_change` dispatch chains,
    and atomic >5m `WYRD_VERIFICATION_409_SNAPSHOT_INCOMPLETE` refusal.
  - **PR reviews & GitHub delivery:** Frozen review membership stays at the PR
    owner (`VerifySql::review_association` resolves refused members without
    exposing refusals in discovery), parked executions project `waiting` in
    Verify, and private `github_delivery` / `github_delivery_cancelled` records
    in `execution_history` resume only missing deliveries without moving graph
    progress.
  - **Verify, Query, Home, Drift, Operator:** Verify and Open in Query share
    one caller-authorized selection and exact typed binds over `executions`;
    Home finish windows, Drift scoped pruning, and independent scheduled
    Operator fan-out before terminal publication are preserved.
  - **Concurrent cut reads:** Ported `wyrd-vortex` `239d01fe0e`'s cut-read
    single-flight coalescing (`CatalogLoads` + `BoundedCut` with `not_before`
    freshness and invalidation generations) into
    [`bifrost_catalog.rs`](../../../crates/vala/bifrost-storage/src/catalog/bifrost_catalog.rs)
    so burst claims share one PostgreSQL cut lookup on cache misses.
  - **Published guidance:** Administrator grant derivation and saved-query
    guidance were published to
    [`grant-and-inspect-permissions.md`](../../../docs/src/content/docs/operate/grant-and-inspect-permissions.md),
    [`bifrost.mdx`](../../../docs/src/content/docs/understand/bifrost.mdx), and
    repository examples.
- **Out of scope / deferred.**
  Settled queue row deletion (`verification-retirement`), hosted throughput
  work (`verification-throughput`), comparative benchmarks, release, and
  deployment remain separate decisions.

## Landed work

| Work | PR | `main` commit |
|---|---|---|
| `TASK-001` — Isolated prospective migration, selected restart, takeover, reconciliation, and read cost proofs | [#320](https://github.com/bohmian-ai/wyrd/pull/320) | `c16b21986c` |
| `TASK-002` — `submit_history` admission across origins, hosted effect/memory bounds, PR reservation fences | [#321](https://github.com/bohmian-ai/wyrd/pull/321) | `fb7306cefe` |
| `TASK-003` — Token-fenced settlement, cancellation/revocation races, version-fenced lifecycle publication | [#322](https://github.com/bohmian-ai/wyrd/pull/322) | `e938319b4d` |
| `TASK-004` — Direct two-slot nonblocking recording, live/published authorized reads, Oracle 4-grant sources | [#323](https://github.com/bohmian-ai/wyrd/pull/323) | `3d29531e39` |
| `TASK-005` — Cumulative group snapshot selection, supplied inputs, cutoff ties, >5m incomplete refusal | [#324](https://github.com/bohmian-ai/wyrd/pull/324) | `7ca2e2e598` |
| `TASK-006` — Independent private GitHub delivery outcomes, missing-only restart recovery, cancellation identity | [#325](https://github.com/bohmian-ai/wyrd/pull/325) | `024900da97` |
| `TASK-007` + remediation — Two execution SQL names, Verify/Query parity, `RestrictedExec`, capture-time Scribe listing authorization (`TailAdmission`, peer v6), receiver catalog cost model | [#326](https://github.com/bohmian-ai/wyrd/pull/326) | `54e481ff56` |
| Delivery plan revision — Split `TASK-008` into five consumer slices (`TASK-009`–`TASK-013`) plus atomic activation (`TASK-014`) | [#327](https://github.com/bohmian-ai/wyrd/pull/327) | `9fcc5f70b1` |
| `TASK-009` — Shared pinned group value resolution (`groups/values.rs`), directory/lifecycle memory charges (`Ends`), `on_verdict_change` 4-snapshot dispatch, updated workflow guidance | [#328](https://github.com/bohmian-ai/wyrd/pull/328) | `9d8a850b1f` |
| `TASK-013` — Scheduled Operator fan-out before terminal publication on selected storage | [#329](https://github.com/bohmian-ai/wyrd/pull/329) | `0d0c36c2ab` |
| `TASK-010` — Nullable refusal authority in publication, frozen `VerifySql::review_association`, PR signoff restart/redelivery, isolated `BoardReviews` Chromium proof | [#330](https://github.com/bohmian-ai/wyrd/pull/330) | `799107aa8c` |
| `TASK-011` — Scoped SQL grant helper (`ExecutionGrants`), `PublishedBoundary` distributed join placement, cross-pod peer output-only & revocation proof | [#331](https://github.com/bohmian-ai/wyrd/pull/331) | `5959d0f235` |
| `TASK-012` — Verify facet/request budgets and scoped Verify → Query → CSV browser proof on selected storage, plus `TESTING.md` single-command Clippy guidance | [#332](https://github.com/bohmian-ai/wyrd/pull/332) | `29fd06b93c` |
| `TASK-014` — Fresh-install migration promotion, atomic activation and deletion of serving-only paths, `waiting` status fix, published docs/examples, `239d01fe0e` cut-read single-flight port | [#333](https://github.com/bohmian-ai/wyrd/pull/333) | `5430a299bc` |

## Acceptance evidence

- **Independent reviews:** All thirteen implementation slices (`TASK-001`–`TASK-007`
  and `TASK-009`–`TASK-014`) passed independent read-only Codex `gpt-6.3-astra`
  medium review prior to merge. Independent `$wyrd-change-review` on `main`
  (`5430a299bc`) matched all fourteen PRs to their landed commits, confirmed
  atomic activation and cross-slice integration across `REQ-001`–`REQ-015` with
  zero implementation defects found, and noted integrated CI as the remaining
  verification boundary.
- **Verified local checks on the activated revision (`5430a299bc`):**
  - Fresh-install PostgreSQL suites (`mise run test:sql`: 107 + 3 passed, plus
    342 + 7 SQL checks covering double migration, checksums, RLS, grants,
    constraints, and seeded index plans).
  - Catalog and single-flight cut-read suites (`74/74` passed) and 200-run
    concurrency journey (`3/3` passed).
  - Focused journeys across Rust, HTTP, CLI, MCP (including
    `an_agent_approves_a_pending_signoff`), Python (including
    `test_a_person_approves_the_pending_signoff`,
    `grouped_refund_changes_verdict`, and
    `test_docsite_scheduled_verification_example`), TypeScript (`17/17`),
    examples (`10/10`), Oracle (`68` cases), and peer capture (`17/17`), plus
    `REQ-015` StatementCapture and seeded EXPLAIN/pruning checks at 1 and 50
    items across queue, detail, discovery, review association, and group
    resolution.
  - Static and contract gates: single-command 23-package Clippy, `docs:check`,
    `codegen:check`, `check:deps`, `check:tenant-isolation`,
    `check:workspace-hack`, `lint:bifrost:file-lines`, `fmt:check`, UI checks
    (`199/199`), and `git diff --check` clean.
- **Known CI follow-ups recorded at retirement:** At maintainer-directed
  retirement on `5430a299bc`, integrated CI
  ([lints-test #629](https://github.com/bohmian-ai/wyrd/actions/runs/52421975815))
  was still running across remaining journey/image/macOS shards with two early
  failures noted for separate follow-up:
  1. `ci (gate:python)` `py:typecheck`: `Unknown key "result_id" for TypedDict ExecutionState[dict[str, JsonValue]]`.
  2. `ci (gate:checks)` `lint:workspace:governance`: pre-existing missing
     `[lints] workspace = true` in `examples/quickstarts/rust/Cargo.toml`
     (unchanged across this packet).
  3. Pre-existing `wyrd-client` mock failure
     `resume_run_seeds_parameter_and_upload_caches_from_readback` (base mock
     missing `run_sequence`/`record_ordinal`, unrelated to this packet).

## Authorities

- [Verification progress and settlement](../../../architecture/wyrd-design.md#verification-progress-and-settlement)
- [Verification queue installation](../../../architecture/operations/deployment-and-release.md#verification-queue-installation)
- [Execution state and recovery limits](../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery)
- [Bifrost verification storage and Oracle authorization](../../../architecture/bifrost-design.md#L496-L557)
- [Security posture](../../../architecture/wyrd-security-posture.md#L165-L187)
- [Verification engine initiative design](../../initiatives/verification-engine/design.md)
- [Verification engine roadmap](../../initiatives/verification-engine/roadmap.md)
