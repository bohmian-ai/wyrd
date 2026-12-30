# Verification retirement

**Completed** on 2026-12-30 for `SPEC-verification-retirement` revision 2 at
`main` `6708327d1` (PRs
[#340](https://github.com/bohmian-ai/wyrd/pull/340) and
[#342](https://github.com/bohmian-ai/wyrd/pull/342)–[#350](https://github.com/bohmian-ai/wyrd/pull/350)).
All eight implementation slices (`TASK-001`–`TASK-008`) and both integrated
change-review repair PRs ([#349](https://github.com/bohmian-ai/wyrd/pull/349),
[#350](https://github.com/bohmian-ai/wyrd/pull/350)) passed independent
read-only Codex `gpt-6.3-astra` medium review across `REQ-001`–`REQ-013` and
were verified against their exact landed trees on `origin/main` (`6708327d1`).
During Round 2 `$wyrd-change-review`, Astra confirmed zero open packet-owned
findings or retirement protocol regressions while holding unconditional PASS on
five pre-existing unrelated CI gate failures; the maintainer granted an
explicit exception for those unrelated failures and authorized retiring the
packet into this historical record (see
[Acceptance evidence](#acceptance-evidence)).

Verification producers now own their durable decisions independently of the
PostgreSQL execution queue (`wyrd.verification_queue`), and a background
retirement worker deletes settled jobs once they are at least five minutes old
(PostgreSQL clock), unleased, and proven published in Bifrost. Manual retries,
schedules, group selections and verdict baselines, GitHub PR review members,
Operator deliveries, execution inspection, repeat cancellation, and approval
replay continue working after queue rows disappear. This closes
[change 4](../../initiatives/verification-engine/roadmap.md#delivery-order)
and the Stage 1–4 verification engine rebuild.

## Decisions and lasting constraints

- **Four-layer separation of ownership (REQ-001, REQ-002).**
  - **Producers** own admission and long-lived decisions in dedicated
    tenant-first tables with forced RLS:
    `verification_submission_keys` (temporary 5-minute post-settlement manual
    retry protection), `verification_bindings` (`next_run_at`,
    `last_execution_id`, scheduled subject), `verification_group_selections`
    (group selection identity and partial unique baseline index),
    `verification_pr_members` (PR reservation, activation, supersession, and
    extraction markers), and `operator_dispatches` (frozen delivery authority,
    target, and summary without a queue foreign key). All four producers hand
    one typed job to
    [`submissions.rs`](../../../crates/wyrd/wyrd-server-verification/src/submissions.rs)
    with one admission commit per tenant batch.
  - **Queue / coordination** (`wyrd.verification_queue`) owns live leases,
    cancellation, publication tracking, a single lease-fenced completion winner
    decision (`Applied` / `Replayed` / `StaleLease`), and proof-gated deletion.
    Claim derives inputs from stored columns rather than switching on `origin`;
    [`Completion::settle_many`](../../../crates/wyrd/wyrd-sql/src/queries/verification_settlement.rs)
    invokes group, Operator, and PR owners only for newly applied winners in
    the same transaction with preserved lock order and batching. A new producer
    using existing input and provenance contracts needs only its own
    implementation and server wiring (`origin` remains provenance metadata only,
    read by the schedule owner for replay filtering and by the server when
    attaching GitHub delivery to PR runs).
  - **Engine** (Vala `vala-verify` and `vala-verify-history`) keeps
    `VerificationQueue` and `HistoryQueue` unchanged, with zero PostgreSQL or
    producer awareness.
  - **Durable evidence** (Bifrost) owns immutable published execution
    lifecycles, selected history/results, post-deletion readback/cancellation
    and approval truth, and independent Scribe receipt and WAL reclamation.
- **Bounded manual retries and commit-uncertainty honesty (REQ-003, REQ-004).**
  Optional opaque idempotency keys on HTTP and MCP enqueue remain protected
  while active and until `settled_at + 5 minutes` by PostgreSQL
  `statement_timestamp()`, cascading when the job is deleted. Commit
  uncertainty preserves truthful replay/conflict/`503` behavior (no phantom
  `202`s and `404` on missing Card), keyed group inputs confirm against
  Bifrost, and the 5-minute retry window is documented in
  [`routes.rs`](../../../crates/wyrd/wyrd-server-verification/src/control/routes.rs),
  [`verification.rs`](../../../crates/wyrd/wyrd-server-mcp/src/verification.rs),
  and [`mcp-tools.md`](../../../docs/src/content/docs/reference/mcp-tools.md).
- **Decoupled scheduler replay and approved spec revision 2 (REQ-005, REQ-012).**
  Following an architectural audit during `TASK-002`, the maintainer approved
  `SPEC-verification-retirement` revision 2 aligning REQ-012 with
  [`wyrd-security-posture.md`](../../../architecture/wyrd-security-posture.md):
  1. Prior schedule occurrence lookup including published fallback
     (`1 PG, 1 Bifrost, 2 waves` at 1 and 50 occurrences) applies **per
     accepted authority scope** so distinct accountable subjects never share a
     single Oracle principal read; replay runs in a bounded scheduler-owned
     loop with pre-staging reservation and zero Bifrost calls in
     `SubmissionSink`.
  2. The background retirement proof and conditional deletion page
     (`2 PG, 1 Bifrost, 3 waves` at 1 and 50 jobs) runs as autonomous tenant
     maintenance under one narrowly scoped tenant `SYSTEM` read across owners
     without fabricating historical owners as subjects.
- **Surviving consumers and retained access (REQ-006–REQ-008, REQ-011).**
  Group reselection, atomic verdict-baseline comparison, PR review
  reservation/extraction, evidence subscriber/wake queries, bounded keyset-paged
  GitHub delivery recovery, Operator delivery retries/deadlines, execution
  inspection, repeat cancellation (audited `verifier:run`, rejecting
  conflicting or malformed published Verifier summaries, excluding direct
  calls), and approval replay operate cleanly after queue rows are removed.
  Direct verify remains queue-free with zero SQL, queue, or Bifrost queries on
  the held reply path.
- **Forward fresh-install migrations and writer-stop boundary (REQ-009, REQ-013).**
  Three forward migrations install the complete layout in order:
  1. [`20261220100000_verification_progress.sql`](../../../crates/wyrd/wyrd-sql/migrations/20261220100000_verification_progress.sql)
  2. [`20261221100000_verification_retirement.sql`](../../../crates/wyrd/wyrd-sql/migrations/20261221100000_verification_retirement.sql)
     (locks `verifier_executions` and `operator_dispatches` and refuses
     populated pre-cutover state before destructive DDL)
  3. [`20261222100000_verification_queue_settled.sql`](../../../crates/wyrd/wyrd-sql/migrations/20261222100000_verification_queue_settled.sql)
     (tenant-first partial index `WHERE settled_at IS NOT NULL` for bounded
     settled-page discovery without scanning active backlogs)

  Installation requirements and the old-writer stop boundary live in
  [`deployment-and-release.md`](../../../architecture/operations/deployment-and-release.md#verification-queue-installation).
  No dual writes, compatibility shims, populated pre-release upgrades, or
  implicit resets exist.
- **Proof-gated background retirement and drain guarantees (REQ-010, REQ-012, REQ-013).**
  [`runner/retirement.rs`](../../../crates/wyrd/wyrd-server-verification/src/runner/retirement.rs),
  [`published/proof.rs`](../../../crates/wyrd/wyrd-server-verification/src/published/proof.rs),
  and
  [`verifier_executions/retirement.rs`](../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions/retirement.rs)
  sweep settled rows using interleaved tenant discovery (one page per tenant
  per round with a fixed execution upper bound so busy tenants cannot starve
  quiet tenants), verify terminal lifecycle and full selected history outside
  any database lock, and conditionally delete in PostgreSQL rechecking version,
  terminal state, 5-minute age, lease, and publication. Retention count and
  oldest-age gauges report every retained reason (`recent`, `unpublished`,
  `unproven`, `unavailable`, and lock-skipped `deferred`). Scribe receipt and
  WAL reclamation remain independent of queue retirement.
- **Out of scope / deferred.**
  Hosted throughput work (`verification-throughput`), comparative benchmarks,
  unused history byte reclamation, deployment, and release remain separate.

## Landed work

| Work | PR | `main` commit |
|---|---|---|
| `TASK-001` — Shared lease-fenced completion, parent-absent `operator_dispatches`, and prospective retirement schema | [#340](https://github.com/bohmian-ai/wyrd/pull/340) | `d511c2c45` |
| `TASK-002` — Shared typed enqueue, binding-owned schedule state, bounded scheduler replay loop, and approved `SPEC-verification-retirement` revision 2 | [#342](https://github.com/bohmian-ai/wyrd/pull/342) | `16a7bffcc` |
| `TASK-003` — Temporary `verification_submission_keys` (5-minute PG expiry), commit-uncertainty honesty, keyed group input confirmation | [#343](https://github.com/bohmian-ai/wyrd/pull/343) | `f2be37bcb` |
| `TASK-004` — `verification_group_selections` with partial unique baseline index, group reselection, and atomic verdict-baseline comparison | [#344](https://github.com/bohmian-ai/wyrd/pull/344) | `f40876516` |
| `TASK-005` — `verification_pr_members`, PR reservation/extraction, member-based evidence subscribers, bounded keyset-paged GitHub delivery recovery | [#345](https://github.com/bohmian-ai/wyrd/pull/345) | `1382156cc` |
| `TASK-006` — Post-removal execution inspection, audited repeat cancellation from proven published lifecycles, queue-free approval replay | [#346](https://github.com/bohmian-ai/wyrd/pull/346) | `4e1a0fbb9` |
| `TASK-007` — Ordinary forward migration cutover, decoupled `Completion::settle_many`, removal of prospective switches, HTTP/MCP retry wording | [#347](https://github.com/bohmian-ai/wyrd/pull/347) | `e2aa4083c` |
| `TASK-008` — Proof-gated background retirement sweep, partial settled index migration, interleaved bounded tenant sweeps, lock-deferral gauges, and full drain proofs | [#348](https://github.com/bohmian-ai/wyrd/pull/348) | `c830090eb` |
| Integrated review repair — Shrink oversized test files below pre-TASK-007 baselines, add per-producer row/byte accounting across all 5 stores, document all 3 migrations | [#349](https://github.com/bohmian-ai/wyrd/pull/349) | `9f1d65558` |
| CI test hardening — Tolerate transient `503 WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` in group polling helper and align 200-run admission deadline | [#350](https://github.com/bohmian-ai/wyrd/pull/350) | `6708327d1` |

## Acceptance evidence

- **Independent reviews:** Every slice (`TASK-001`–`TASK-008`) and both
  integrated repair PRs (#349, #350) passed independent read-only Codex
  `gpt-6.3-astra` medium review prior to merge (with a formal architectural
  audit after `TASK-002` Round 3 producing approved spec revision 2). Round 2
  `$wyrd-change-review` on `main` (`6708327d1`) verified all 10 PRs 1:1 on
  `main` with **zero open packet-owned defects**.
- **Verified packet-owned checks:**
  - `TASK-007` (`9e35f5e09`, OpenAPI at `963d6ca1d`): SQL `113/113` (including
    populated-store migration refusal and unchanged ledger), mixed-batch writer
    `1/1`, `server_verification` `16/16` (including unknown `import` producer
    end-to-end, approval takeover, runner reclaim, restart publication,
    dispatch revocation, and zero-SQL held direct reply), `server_registry`
    `10/10`, upgrade journey `1/1`, Python SDK journey `1/1`, OpenAPI `30/30`,
    focused Clippy, `fmt:check`, `check:deps`, `check:tenant-isolation`,
    `check:docs`, `codegen:check`, and `git diff --check`.
  - `TASK-008` (`a1e92488f`) and repairs (`1f8bc6fc4`, `7f3454ed6`): SQL
    `110/110` plus `32/32` migration checks (including sparse-settled EXPLAIN
    with 50,000 active jobs before 60 settled), proof unit `6/6`, focused
    `server_verification` journeys (`8/8` + `5/5` + `2/2`, verifying
    busy-tenant anti-starvation, `deferred` lock accounting, `2 PG / 1 Bifrost`
    page cost at 1 and 50 jobs, protected vs 30-byte unused history accounting,
    independent row and `pg_column_size` byte accounting across all five
    producer stores, and full drain to zero eligible jobs, Scribe receipts, and
    reclaimable WAL segments), mutation/falsifiability verification, focused
    Clippy, `fmt:check`, `check:deps`, `check:tenant-isolation`, `check:docs`,
    `codegen:check`, and zero packet-caused `lint:workspace:governance`
    violations (`pg_migration.rs` 2,856 <= 2,976; `pg_verification_runtime.rs`
    6,962 <= 7,095).
- **Integrated CI gate status and maintainer exception (REQ-013):**
  Local `mise run -c gate` stopped on host disk headroom; GitHub Actions eight-shard
  CI runs ([52698321667](https://github.com/bohmian-ai/wyrd/actions/runs/52698321667)
  on `c830090eb` and
  [52702585656](https://github.com/bohmian-ai/wyrd/actions/runs/52702585656) on
  `9f1d65558`, with
  [52711127720](https://github.com/bohmian-ai/wyrd/actions/runs/52711127720)
  triggered on `6708327d1`) passed `gate:rust:gateway`, `gate:storage`,
  `gate:typescript`, `ui`, `typescript (macos-15)`, and `rocky bundle (amd64)`.
  Five shards had pre-existing unrelated failures (not credited as passed;
  explicitly excepted by the maintainer for packet retirement while tracked
  separately with their owners):
  - `gate:checks`: `examples/quickstarts/rust/Cargo.toml` missing `[lints] workspace = true`.
  - `gate:python`: pre-existing `TypedDict` key `result_id` error at
    `sdks/wyrd-sdk-python/tests/integration/test_verify_in_real_time.py:619`
    (`5430a299bc`).
  - `gate:rust:families`: `3,961/3,964` passed on `52698321667`; the two
    packet-adjacent test failures were fixed in `#350`, leaving pre-existing
    `a_stalled_outcome_keeps_its_lease_and_slot_but_no_compute`
    `accepted_revision` scheduling race.
  - `gate:rust:bifrost`: `414/416` passed; unrelated Oracle roster refresh and
    Scribe cold-ingest failures.
  - `gate:rust:journeys`: pre-existing Board fixture bugs (`board_deliveries`
    5-minute expiry, missing `verify.summary` grant, stopped publisher in
    `board_reviews`) and `usage_ui_journey` duplicate session request.
