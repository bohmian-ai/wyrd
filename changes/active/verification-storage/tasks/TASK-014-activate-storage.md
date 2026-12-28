---
id: TASK-014
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-012, REQ-013, REQ-014, REQ-015]
depends_on: [TASK-009, TASK-010, TASK-011, TASK-012, TASK-013]
---

# Install one verification format on a fresh server

All five [consumer PRs](TASK-001-hosted-restart.md#after-007) must be on
main. Follow [activation and acceptance](../design/notes.md#activation-and-acceptance)
and [shared proof](TASK-001-hosted-restart.md#shared-proof). The rename
breaks unswitched SQL callers and the writers change what readers decode.
Land the install, switch and removal together. Before implementation,
trace the [serving inventory](TASK-007-discovery.md#serving-only-uses-left-for-008)
against landed consumers. Return any missing behavior to its own slice.
No new owner, optimizer redesign, retirement, release or compatibility path.

## Acceptance

1. **REQ-001–003.** Promote the single prospective verification_progress
   migration into [normal installation](../../../../architecture/operations/deployment-and-release.md#verification-queue-installation).
   Switch all relation callers including approvals, PRs, Drift baselines,
   target, dispatch and workspace deletion. Use `mise run test:sql` once
   for the required empty-store leased sequence twice and affected SQL
   clients. Verify one application, stable checksums, startup rejection of
   incorrect schema or RLS, invalid pairs, isolation, grants, seeded index
   plans, renewal, wakeup, cancellation notification, release and single
   and batch completion across two tenants. A migrated dev fixture misses
   installation failures.
2. **REQ-001, 003–005, 008–012.** Switch registrations, Gate, grants,
   outbox, scheduler, worker, publisher, Oracle and consumers. Remove
   isolated switches, superseded tables and grants, cumulative recovery
   and separate result retries. Inspect normal build dependencies,
   startup and actual writes, including admission-day routing across
   midnight. Preserve independent approvals, evidence, Files, PR membership
   and deliveries. Publish 011's example and saved-query guidance with
   callers, docs, fixtures, examples and generated surfaces. Only
   `executions` and `execution_history` resolve for execution SQL.
   Require `result_id IS NOT NULL` for judgment queries and no role widening.
3. **REQ-004–011, 015.** On the ordinary server use 001's lost-worker
   trigger and [retained detail journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L3562).
   Check direct and worker-only targets, single and multi-step judgments,
   citations, ordered detail, actual effect counts, selected identity,
   delayed publication and retained queue rows. Verify no direct queue
   state or wait. Reconcile affected pg_hosted_compaction, pg_hosted_artifacts
   and pg_deferred_evidence cases for authority ceilings, lost access,
   missing SYSTEM, unavailable sources and exact File recovery without
   substitution or false judgment. Reuse 001–004's unchanged race, pressure,
   duplicate, failure and cost cases. Recheck invalidated paths only.
4. **REQ-005, 009–015.** Carry 009–013's assertions onto ordinary wiring.
   Confirm group retention and dispatch, PR signoff and review navigation,
   peer revocation, Verify budgets and CSV, schedule and Operator results.
   Keep 007's midnight admission/finish windows, Drift pruning and binding
   selection. Count a selected CI result once when it exercised the same
   installation and assertions. No second copy of an isolated journey.
5. **REQ-009–015.** Match HTTP, CLI, MCP, Rust, Python and TypeScript
   success, refusal and denial to actual selected cases on repository
   PostgreSQL. Include wait timeout, cancellation, pending detail and
   feedback where supported. Check durable work, orchestration, capacity
   and real-time coverage. In Rust and Python `grouped_refund_changes_verdict`,
   wait for the expected published result IDs before reading execution SQL.
   Require the four exact executions in order, passed, failed, failed,
   passed, and deliveries only on changes as in 009. Live completion alone
   cannot prove retention. In Python `test_docsite_scheduled_verification_example`
   require the real schedule to publish the passing then failing windows.
   Diagnose a catalog failure separately from a verdict. Confirm Rust
   `predicates_are_typed_bounded_and_tenant_scoped`
   (permission refusal, not a missing table) and
   `refinement_progresses_while_persistence_is_held` (no direct queue state).
   Run uncovered cases by exact selector. Check docs, generation, dependency
   and tenancy gates. Confirm integrated results on main in change review.

Local proof starts with items 1–3's changed boundaries. For 4–5 identify
the required case, existing evidence or selected CI lane, and remaining
gap in the same entry. Never count a pending run as a pass. The prior
worktree's logs guide reproduction only. Keep mandatory CI and integrated
journeys without running their full families locally for task handoff.
