# TASK-009 focused remediation review

FIX_REQUIRED

## Subject and scope

- Cumulative base: `64c0668ab3d5f215ec086f8eb940bf74267aafa6`.
- Immutable detached candidate: `5f8170c4dba8e63f3587c77d89b9ef8c6ca9c03d`.
- Prior candidate: `e3fb240b8c18d4b3b57ec0656d9abf701f8060d0`.
- Remediation: `43f043c8cc3c4392947d2856689ecea7377d7f98`.
- Approved spec revision 4, REQ-031; original TASK-009-expiration.md; prior review/TASK-009-r1 and its R1 remediation.

The cumulative task diff is `git diff 64c0668ab 5f8170c4d`; closure uses `git diff e3fb240b8 5f8170c4d`. The candidate's merge after remediation adds only unrelated review Markdown. No integrated predecessor code is assumed. The change to revision 4 removes Change Requests without changing REQ-031. The task header's revision 3 records the expiration amendment; approved revision 4 governs this review.

Authority: supplied instructions; root and applicable directory rules; maintainer-designated revised task-review skill, TESTING.md, implementation-execution.md and spec-driven-development.md; packet plan decisions and hard rules; owning Bifrost scheduling/fencing/retention/cleanup and security sections; Coordination clock; Rust/maintainer style guides and UI skill. Behavioral proof is required; historical per-scenario TDD ordering is not a gate.

## Independent assignments and navigation

One fresh remediation validator checked FIND-TASK-009-1..3 closure, changed source, affected callers, proof and prior coverage in findings-validation.md. A fresh focused validator separately checked the newly proposed mandatory-check evidence gap in gate-validation.md. This preserves independent source validation of the new finding. The original primary/domain/UI reports cover unchanged public and UI boundaries. No separate broad discovery, invariant, system, maintainer or UI reviewer is needed for the bounded fixes: existing Forge lease/settlement, SQL time and schedule owners remain in place and are directly traced. No new contract or owner boundary requires additional expertise.

Navigation: expiration policy/discovery SQL and ExpirationDeclaration produce horizons; Forge expiration planning produces the task; worker dispatch passes lease/stop to commit_partition_expiry; lease renewal and authority heartbeat fence the single catalog submission; settlement handles unknown acceptance; schedule membership feeds gc.rs maintenance and existing snapshot/object cleanup. Focused partition_expiry and SQL/spec tests exercise these seams. All prior findings' affected paths and the added bounding_horizons helper were inspected.

## Reconciled coverage

All rows map to REQ-031 and its applicable repository invariants. Source/test references are relative to their owning crate.

| Scenario | Implementation and strongest applicable proof | Status |
|---|---|---|
| S01a | Unchanged authorized HTTP policy owner and tenant SQL; prior restart/readback and no-policy/no-request-deletion proof carries forward. | PASS |
| S01b | Unchanged permission/audit, declaration validation, CLI/BFF/UI owners and prior negative journeys. Added bounding_horizons retains default/minimum/deployment behavior, with supplied five-test spec execution. Consumer bindings remain with TASK-004/006/007/008. | PASS |
| S02a | forge/expiration.rs uses SQL-derived planning/revalidation cutoffs; table_expiration.rs derives UTC days/calendar months from statement_timestamp. Actual skew, SQL bracket and hourly/day/spec/dimension assertions inspected; supplied eight redux/two SQL/five spec passes. FIND-TASK-009-2 closed. | PASS |
| S02b | commit_partition_expiry receives current lease/stop, confirms fence/window after preparation, submits once and reports uncertain acceptance. Real regression checks stale no-overwrite, successor policy revalidation and accepted-but-cancelled replay; prior custody/reader-window proof retained. FIND-TASK-009-1 closed. | PASS |
| S03a | Supplied post-fix production HTTP-policy/Forge/query/held-append journey passes again; foreground source paths unchanged and no new policy or maintenance wait reaches ingest/query. | PASS |
| S03b | Membership refresh precedes empty selection; new leader reclaims an emptied quiet table after the reader window, retaining hot custody and another tenant. Same branch covers no removal with newer survivors. Existing late-promotion/declaration proof retained. FIND-TASK-009-3 closed. | PASS |
| Mandatory verification | Review-time fmt:check, tenant isolation and storage drift pass. Current mandatory Clippy evidence is absent; earlier success predates changed inputs. FIND-TASK-009-4 in findings-validation.md. | FAIL |

## Mock and query audit

No UI route, load function, BFF route or public server handler changes in the remediation diff. Prior source-backed mock comparison and query-count proof therefore carry forward. The mock has no expiration page; the recorded ruling uses the Secrets list pattern with inline set/clear and policy/effective horizon. The recorded permitted differences remain unchanged.

The expiration page load performs one tenant-scoped policy inventory SELECT. Accepted set/clear plus reload performs registration SELECT, mutation, inventory SELECT: three policy data statements. Shared auth and transaction/tenant-binding statements are separate fixed costs recorded in the prior UI report. No OLAP read, N+1, duplicated/combinable inventory read, application aggregation or independent serial read is introduced. Event-time pruning and aggregate exactness do not apply to policy inventory. The existing real browser query-count regression pins one inventory request and no query request for navigation/direct loading. The fixes add only background cutoff SQL per candidate/per claimed commit, outside UI loads and foreground query/ingest.

## Findings, limits and convergence

FIND-TASK-009-1..3 are closed; findings-validation.md contains the source/proof reasoning. The only retained blocker is FIND-TASK-009-4, independently confirmed in gate-validation.md and narrowed after review-time format/tenant/storage checks passed. The correction is current lint evidence, not additional product work.

Supplied behavioral results bind to the remediation source; the candidate merge changes only review Markdown. Original public/UI evidence carries forward on unchanged relevant inputs. Independent runtime attempts cannot execute: the warm-cache build lock is read-only and the Postgres wrapper cannot access Docker. These environment limits are not product defects. The exact commands/results and current checks are recorded in findings-validation.md. No benchmark, broad gate or full journey suite was run or required. The cumulative diff passes git diff --check.

This is the first remediation review after the original r1 findings, not two unsuccessful implementation rounds. The fixes converge on all three diagnosed causes. Remaining work is bounded proof of the configured mandatory lint lane on current source inputs; no spec revision or redesign is needed.

Remediation record: TASK-009-R2-current-lint-evidence.md in this directory. It requests the existing mandatory lint lane's current successful result, permitting already-executed evidence on identical inputs and preserving the passing review-time checks.

Source and tests remain immutable. Only review records were written; no commit, push or identity change was performed. Final integrity checks confirm HEAD remains 5f8170c4dba8e63f3587c77d89b9ef8c6ca9c03d, the tracked diff is empty, and all untracked files are the four records in this review directory.
