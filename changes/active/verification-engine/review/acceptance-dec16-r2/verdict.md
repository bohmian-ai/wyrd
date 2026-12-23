# ACCEPTANCE_FIX_REQUIRED

Acceptance mode for SPEC-verification-engine revision 4, TASK-001 through TASK-010 and [acceptance.md](../../acceptance.md). Five [validated findings](findings-validation.md) need corrections under settled behavior. No spec decision is pending. A smaller agent can follow the other reviewed decisions and dependencies. Keep the affected steps out of implementation until the plan is corrected.

## Subject and independence

One citation-engine WORKING_TREE at HEAD `d7d81b501930508cdf38680e3ef962417d508d2a`. SHA-256 of git diff --binary HEAD is `3eba8286de8b29fcc62e4a685169a3a9f54d0a3ffa6646c8bfd709faff198a29`. Sorted NUL-delimited untracked paths through xargs -0 sha256sum and sha256sum give `54e20bb73c5359c37aebb858422afe1c3f27d97e8277125952dbc5e55fdbf3c5` excluding only this review directory.

The fresh [behavior reviewer](task-review-behavior.md) covered all tasks, capacity, lifecycle and handoffs. The [domain reviewer](domain.md) covered 007–008 and affected grant and source retention paths. The [system reviewer](system.md) covered 009–010 recovery and migration. The coordinator reran the supplied selections. I independently checked coverage, all 21 [prior findings](../acceptance-dec16/findings-validation.md), all five proposals and the execution logs. The tracked source and controls are unchanged. Prior [invariant](../acceptance-dec16/invariant.md), [repository](../acceptance-dec16/repo.md) and [maintainer](../acceptance-dec16/maintainer.md) evidence covers unchanged mechanisms. Fresh primary and specialist checks covered the changed decisions in those areas, so no further assignment was needed.

Authority includes the approved [spec](../../spec.md), execution and group sections of wyrd-design.md, managed visibility and Forge sections of bifrost-design.md, retained access in wyrd-security-posture.md, operations recovery and deployment, repository and SQL rules, TESTING.md, benchmark rules and the decision and proof requirements in changes/spec-driven-development.md.

## Reconciled acceptance matrix

PASS and FAIL apply to planned instructions and proof. All new task selectors remain planned. Each row names the relevant step, owner or fixture and discriminating observation. The validation record supplies source locations and corrections.

| VE | Steps and proof boundary | Plan |
|---|---|---|
| 01 | 002.2, 005.2 · application sink, provider hold, two permits, loss and matched outcomes | PASS |
| 02–03 | 003.2–3 · S1/S2 receipt, committed pair, rollback, keyed replay and PR disposition races | PASS |
| 04–06 | 004.1–2 · W1 logical fold, held writer, mixed lease takeover, uncertain commit, release and approval | PASS |
| 07 | 005.1 · S3 digest walk, hidden tail, provider ledger, mixed preparation and shutdown | PASS |
| 08 | 006.1 · selected terminal priority, exact details, released compute and preserved lease | PASS |
| 09–10 | 006.1–2 · committed reply loss, group dispatch, revocation, versioned restart and clear | FAIL FIND-006-1 |
| 11–12 | 002.1, 005.1, 008 completion · B1 registry, canonical vectors, malformed frames and selected chain | PASS |
| 13 | 003.1, 006.1, 010.1 · queue OID, status writers, single and batch settlement replay, two builds | FAIL FIND-006-1 |
| 14 | 006.2 · conflicting versions, pending replay and terminal discovery after retirement | PASS |
| 15–16 | 007.1 · live and retained inspection, parent, File, client journey setup and denial | FAIL FIND-007-3 |
| 17 | 007.2, 008 completion, 010.1 · logical grants, profiles, local and peer filtering and shipped range SQL | FAIL FIND-007-4 |
| 18–19 | 008.1–2 · first ingest, recursive refused source, cutoff and GitHub outcome identity and restart | PASS |
| 20 | 005.2, 006.2, 007.1–2, 009.2 · actual batch scope, 1/50 statements, dispatch waves, pruning and waits | PASS |
| 21 | 004.3, 005.2 · freeze preflight, boundary charges, simultaneous effects and protected closure | PASS |
| 22–23 | 009.1–2 · cancellation while paused, changed proof, late eligibility, whole-file removal and pins | FAIL FIND-009-3, FIND-009-4 |
| 24 | 010.1 · formats 3–7, retained builds, manifest, grants, session loss and restart | PASS |
| 25 | 002.2, 004.1, 005.2, 009.2 · comparable flushes, metadata, custody and actual reclamation | FAIL FIND-009-3, FIND-009-4 |
| 26 | 001.1–2, 010.2 · C1/C2, route and arrival controls, visibility inversion, pooled intervals and clean comparison | PASS |

## Supplied behavioral verification

I checked the six serial logs in /tmp/ve-r2-_p05upqs/1 through 6 against the exact selections in acceptance.md. All 26 cases executed. The 22 controls passed and the four new probes reached expected failures.

| Log | Observed result and limit |
|---|---|
| 1 · C1 | 2 passed, 1 failed. verification/mod.rs:1015 found zero routine direct single cases. No dispatch measurement. |
| 2 · C2 | 4 passed. run.rs:3021 checks wyrd_tool, nested code.run and the original program and conversation controls against workload.rs:305–316. |
| 3 · B1 | 1 passed, 1 failed. tables/mod.rs:1499 still lists six physical names. No projection or permission proof. |
| 4 · Q1 | 1 passed, 1 failed. pg_verifier_executions.rs:437 reached 42P01 for the missing queue. Digest provenance remains planned. |
| 5 · W1 | 2 passed, 1 failed. state.rs:1545 repeated producer 000 in flush 001. Logical decoding remains planned. |
| 6 · S1–S5 | 12 passed on the existing server and repository PostgreSQL. These characterize current routes, admission, snapshots, group, settlement and delivery. |

## TDD and closure

The revised plan places the dispatch probe before the client change and distinguishes future public shapes from behavioral failures. Correct the proposed settlement, client, range and maintenance controls before relying on their RED observations. No historical TDD violation is established. These results do not establish future implementation, performance, deployment or migration success. No benchmark, full suite or cutover was run.

The [closure list](findings-validation.md#prior-closure-checks) closes 18 prior findings. FIND-006-1, FIND-007-3 and FIND-007-4 remain partially corrected. FIND-009-3 and FIND-009-4 are newly identified reachability and publication gaps at the existing Forge boundary. The next review can focus on those five corrections and their consumers. This acceptance review authorizes no implementation.
