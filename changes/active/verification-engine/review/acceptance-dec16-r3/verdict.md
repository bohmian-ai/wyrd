# ACCEPTANCE_FIX_REQUIRED

Acceptance mode, approved [revision 4](../../spec.md), TASK-001 through TASK-010 and [supplied controls](../../acceptance.md). Only [FIND-007-3](findings-validation.md) remains. Correct the Rust journey boundary in TASK-007 step 1. No product decision or new fixture is required.

## Subject and independent coverage

Citation-engine WORKING_TREE at HEAD `d7d81b501930508cdf38680e3ef962417d508d2a`. SHA-256 of git diff --binary HEAD is `3eba8286de8b29fcc62e4a685169a3a9f54d0a3ffa6646c8bfd709faff198a29`. Sorted NUL-delimited untracked paths through xargs -0 sha256sum and sha256sum give `233488bd39e7c7fb5118d513719db516844f52d717af92dc82cfb57cb962ddcb` excluding only this review directory.

The [fresh discovery reader](task-review-behavior.md) covered all five corrections. I independently traced the changed steps and consumers, including Rust fixture authority, and checked the coordinator's six execution logs. I confirm the Rust restriction. The existing server fixture can preserve the proof without widening the control list.

Carry forward [behavior](../acceptance-dec16-r2/task-review-behavior.md), [domain](../acceptance-dec16-r2/domain.md) and [system](../acceptance-dec16-r2/system.md) coverage for unchanged handoffs, authorization, recovery and cutover, including the earlier invariant, repository and maintainer checks identified in the [prior verdict](../acceptance-dec16-r2/verdict.md). The corrections change planned fixtures and use existing settlement, projection and Forge owners. They introduce no additional specialist boundary. Authority remains revision 4, wyrd-design group settlement, wyrd-security-posture retained reads, bifrost-design managed visibility and Forge, operations recovery, repository and SDK rules, TESTING.md and spec-driven-development decision and proof rules.

## Reconciled matrix

PASS concerns planned decisions and test design. The linked prior matrix supplies the unchanged source and scenario detail.

| VE | Steps and discriminating proof | Plan |
|---|---|---|
| 01–08, 11–12, 14, 21 | 002–006 and 008. Direct permits, receipt and selection, lease recovery, bytes, publication and resource controls carried forward | PASS |
| 09–10, 13 | 006.1–2, 003.1, 010.1. Applied fallback, previous verdict comparison, unchanged version and pending clear through both settlement paths | PASS |
| 15–16 | 007.1. Server and language hooks distinguish retained inspection from live access. Rust SDK setup still exceeds the permitted controls | FAIL FIND-007-3 |
| 17 | 007.2, 008 completion, 010.1. Caller range, other exported queries, profiles, grant continuity and peer filtering | PASS |
| 18–20, 24 | 004–010. Group selection, delivery, read budgets and migration evidence carried forward | PASS |
| 22–23, 25 | 009.1–2 with 002, 004 and 005. Drain, protected retry, single-file demand, whole-file removal and measured reclamation | PASS |
| 26 | 001, 010.2. Route, visibility and comparison controls carried forward | PASS |

## Verification and convergence

The unchanged test diff SHA-256 is `7b4ac660f79ad4a1c77f421de1e23a2217172e018bb2c0ab06b63afb1f2dfabc`. Logs 1–6 under /tmp/ve-r2-_p05upqs match the acceptance selections. C1 passed two controls and found zero routine direct single cases. C2 passed four. B1 passed one and found six physical names. Q1 passed one and reached 42P01 for the absent queue. W1 passed two and repeated producer 000 in flush 001. S1–S5 passed twelve. Those 22 passes and four expected failures characterize the starting engine only.

TDD remains planned for future selectors. No historical violation is established. No new implementation, benchmark, migration or deployment was exercised. Of 23 distinct findings, 18 remain closed and four close this round. The sole incomplete correction concerns the existing SDK setup rule. Recheck only the Rust journey and its server handoff after correction. This review authorizes no implementation.
