# Verification replay

**Completed** on 2026-12-26 for `SPEC-verification-replay` revision 1 at
`main` `c45b9f468` (PRs [#312](https://github.com/bohmian-ai/wyrd/pull/312),
[#313](https://github.com/bohmian-ai/wyrd/pull/313),
[#314](https://github.com/bohmian-ai/wyrd/pull/314),
[#315](https://github.com/bohmian-ai/wyrd/pull/315), and
[#316](https://github.com/bohmian-ai/wyrd/pull/316)). All three planned slices
(`TASK-001`–`TASK-003`), integrated-review remediations (#315–#316), and final
`$wyrd-change-review` on `origin/main` (`c45b9f468`) passed independent Codex
`gpt-6.3-astra` medium review across `REQ-001` through `REQ-009`.

A fresh production Vala verification engine can now resume a queued execution
from a claim, selected incremental history bytes, and supplied resources alone
without repeating selected work, inflating spend, or exceeding logical or live
memory limits. Hosted queued callers retain their existing cumulative
checkpoint format and direct calls remain free of recovery work until
[change 3](../../initiatives/verification-engine/roadmap.md#delivery-order)
(`verification-storage`).

## Decisions and lasting constraints

- **One engine and isolated activation (REQ-001).**
  Production Vala (`vala-verify`, `vala-verify-history`, `vala-verify-eval`,
  `vala-verify-agent`) owns selection, canonical framing/hashing, chain
  validation, reconstruction, and capacity admission; in-memory adapters supply
  IO and resources only. Compile-time static dispatch (`ClaimRecording` and
  generic history admission) keeps hosted queued callers on cumulative
  checkpoints with zero estimation overhead and keeps direct execution free of
  claims, history work, or durability waits. `vala-verify-eval` and
  `vala-verify-history` retain their independent builds and Hakari exclusions
  (no Arrow, DataFusion, Parquet, `vala-drift`, server crates, or Skald
  runtimes). Zero HTTP requests, SQL/Bifrost statements, read waves,
  migrations, public API surfaces, or production format switches were added.
- **Incremental recording and exact canonical identity (REQ-002, REQ-003).**
  [`vala-verify-history`](../../../crates/vala/vala-verify-history/src/lib.rs)
  encodes new facts once via `fact.rs` and `chain.rs` using versioned,
  length-delimited canonical bytes and domain-separated SHA-256 (distinct
  input, batch, and transport domains) binding tenant, execution, revision,
  predecessor, admitted root, ordered fact types, count, and contents while
  excluding lease secrets. Queue activation (`submit_history`) selects revision
  0 only after full input acknowledgement. `RunState` preserves synchronous
  live updates, at most one frozen batch in flight, coalescing across stalled
  writes, and required selection before retry, deferral, parking, or terminal
  settlement.
- **Ownership, reconciliation, and validation before effects (REQ-004, REQ-005).**
  `SelectedProgress` in [`progress.rs`](../../../crates/vala/vala-verify/src/progress.rs)
  waits for every frame acknowledgement before conditionally advancing one
  revision under the unexpired lease token and exact predecessor, retries
  uncertain appends identically, and reconciles lost replies against ownership
  and the selected pair so at most one logical advance occurs across takeovers
  and losers never become predecessors. Recovery and inspection share
  `read_history` and `HistoryReader` in [`reader.rs`](../../../crates/vala/vala-verify-history/src/reader.rs),
  walking backward to the pinned input (including revision 0), assembling
  reordered frames, collapsing exact duplicates, discarding siblings, and
  folding forward only after clean stream completion. Missing, incomplete,
  corrupt, or mismatched histories defer without fallback, attempt spend, or
  deadline reset (`execution_state_unavailable` / `execution_state_incompatible`,
  preserving distinct corruption diagnostics, evidence, and cancellation).
- **Full continuation and exact terminal fidelity (REQ-006, REQ-007).**
  Recovery checks runnable Verifier and subject identity against verified
  admission before constructing `RunState`, and restores released/reused
  attempt occurrences, interrupted spend and remaining tool/graph budgets,
  nonempty settlement sources and citation lineage, frozen fanout, speculative
  dispositions, waits/clears, approval/evidence IDs, ordered Agent turns and
  compaction replacements, ordered tool/File receipts with exact
  `StoredObjectRef` identity and cumulative byte budgets, and accepted
  authority non-widening / live-source revocation isolation.
  `RequirementResult.actual` in [`execution.rs`](../../../crates/wyrd-spec/src/verification/execution.rs)
  preserves explicit JSON `null` distinctly from omission. Selected terminal
  decisions and sanitized no-result failures restore before expiry/exhaustion
  checks without rejudging or calling providers, releasing compute at graph
  exit while retaining lease renewal and claim capacity through fenced
  settlement and suppressing late successes after cancellation or takeover.
- **Capacity admission and bounded live memory (REQ-008, REQ-009).**
  [`Extent`](../../../crates/vala/vala-verify-history/src/extent.rs) enforces
  the 32 MiB (33,554,432 bytes) and 50,000 logical fact caps with a 64 KiB
  (65,536 bytes) and 1-fact closure reserve; open histories stop at 33,488,896
  bytes / 49,999 facts and `Chain` rejects post-terminal revisions
  (`CandidateError::Closed`). [`HistoryAccount`](../../../crates/vala/vala-verify/src/account.rs)
  and linear-pass [`plan.rs`](../../../crates/vala/vala-verify/src/account/plan.rs)
  refuse impossible plans before activation (counting mandatory actions,
  checks, settlements, frozen fanout items, item-field bindings, frame headers,
  partial Agent budgets, per-member repeat sums, and outcome-only evidence
  without false 413 refusals), enforce concurrent per-attempt room reservations
  and per-producer `EvidenceReader::consumed_by` limits before acquiring shared
  compute permits, and record bounded `execution_history_exhausted` closure
  inside the reserve. [`footprint.rs`](../../../crates/vala/vala-verify-history/src/footprint.rs)
  and [`reader.rs`](../../../crates/vala/vala-verify-history/src/reader.rs)
  charge decoded allocations, buffers, grouped directories, restored input
  copies (`RunState::restore_admitted`), and transient copies through drain
  while discarding losing branches and handling >32 MiB physical scans of
  in-limit chains.
- **Deferred to `verification-storage` (change 3).**
  Hosted scopes do not yet declare per-effect maxima and hosted evidence
  readers still use the fail-closed `consumed_by` default; both must be wired
  together with real PostgreSQL fencing, Scribe visibility, hosted publication,
  and reader cutover when hosted incremental replay activates. Comparative
  benchmarks remain outside this change per the initiative benchmark policy.

## Landed work

| Work | PR | `main` commit |
|---|---|---|
| `TASK-001` — Selected restart, canonical identity, ownership, streaming reader, packet & macOS UI filename fix | [#312](https://github.com/bohmian-ai/wyrd/pull/312) | `a0674798c` |
| `TASK-002` — Full graph reconstruction inventory, exact unnormalized terminal/no-result recovery, `RequirementResult.actual` null fix, stalled settlement | [#313](https://github.com/bohmian-ai/wyrd/pull/313) | `8966645de` |
| `TASK-003` — 32 MiB / 50,000-fact capacity admission, closure reserve, per-attempt enforcement, static dispatch, decoded-footprint memory accounting | [#314](https://github.com/bohmian-ai/wyrd/pull/314) | `0a1da5de5` |
| Integrated review remediation — Partial Agent budget lower bounds & grouped recovery directory memory accounting | [#315](https://github.com/bohmian-ai/wyrd/pull/315) | `65c4345fd` |
| Integrated review remediation — Per-member mixed-repeat summation & item-filtered Agent-check upper bounds | [#316](https://github.com/bohmian-ai/wyrd/pull/316) | `c45b9f468` |

## Acceptance evidence

- **Independent reviews:** `TASK-001` (`2b0fd6c24`), `TASK-002` (`5f20a0d30`),
  `TASK-003` (`b6939046f`), integrated-review remediations (`07aa5867e`,
  `9db613f36`), and final `$wyrd-change-review` on `origin/main` (`c45b9f468`)
  all passed independent read-only Codex `gpt-6.3-astra` medium review across
  `REQ-001`–`REQ-009` with reconciled patch identity on `main`.
- **Focused verification across landed revisions:**
  - Vala suites: `vala-verify-history` 19/19 (0 leaky), `vala-verify` 91/91
    (0 leaky), `vala-verify-eval` 102/102, `vala-verify-agent` 21/21,
    `wyrd-spec` `verification::` 73/73, `wyrd-server-verification` 161/161.
  - Affected hosted & direct Postgres journeys via `dev:journey`:
    `batched_checkpoints_recover_exactly_the_accepted_batch`,
    `direct_execution_judges_inline_without_enqueueing`,
    `a_pending_approval_is_decided_once_and_resumes_the_same_execution`,
    `retained_publications_keep_their_busy_attempt`,
    `deferred_engine_admission_requeues_without_spending_attempts`,
    `recovered_authority_bounds_every_agent_tool`,
    `hosted_authority_grant_and_external_source_revocation`,
    `hosted_inspect_compact_recover_and_reread_pinned_run`,
    `accepted_authority_survives_account_and_context_changes`, and
    `server_registry` `pg_pull_request_reservations` — all passing.
  - Hygiene & boundaries: `dev:lint`, `--all-targets -D warnings` Clippy across
    all touched crates, `fmt`, `codegen:check`, `check:deps`,
    `check:workspace-hack`, `cargo tree` isolation on `vala-verify-eval` and
    `vala-verify-history`, and `git diff --check` clean.

## Authorities

- [Verification progress and settlement](../../../architecture/wyrd-design.md#verification-progress-and-settlement)
- [Execution state and recovery limits](../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery)
- [Bifrost verification history contract](../../../architecture/bifrost-design.md#L496-L551)
- [Security posture](../../../architecture/wyrd-security-posture.md#L165-L187)
- [Verification engine initiative design](../../initiatives/verification-engine/design.md)
- [Verification engine roadmap](../../initiatives/verification-engine/roadmap.md)
