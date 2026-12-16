---
id: TASK-003-R2
kind: remediation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
parent_task: TASK-003
requirements: [REQ-011, REQ-030]
remediates: [FIND-TASK-003-13, FIND-TASK-003-15]
---

# Complete Dashboard query-count proof and Python analytics shapes

An engineer should be able to rely on the Dashboard's bounded, deduplicated
execution and use the added analytics API with accurate Python types. Complete
the two existing partial fixes without changing product behavior.

Original task: changes/active/wyrd-ui-refresh/tasks/TASK-003-saved-analytics.md.
Reviewed candidate: 1ca8045d7b6c155ad6387d9438d431d29d31eb96.
Cumulative base: bcf54e2bcf82007d0e020af2151313c19cdea55d.
Prior candidate: f5aef60f6f2b62f9100d371046f2615957550040.
Validated gaps and exact source references: findings-validation.md in this
directory. Existing implementation-plan rulings remain binding.

## Correction boundaries

FIND-TASK-003-13 is an evidence gap. The real Dashboard browser journey in
ui-pages.integration.test.ts asserts HTTP execute and /run counts but never
counts Bifrost reads. Its two panels share SQL/binds and should execute one
read on open and one on each range change. Extend that existing connected
page/BFF/server journey using the existing bifrostReadDecisionCount probe and
test-server owner. Assert actual deltas after completed actions, including
zero for local layout-only edits. Preserve the current HTTP assertions and
existing Service count/cap proof. Production changes are unnecessary unless
the focused proof exposes a defect, which must be corrected at its owner.

FIND-TASK-003-15 is an incomplete typed projection. Finish authored types in
sdks/wyrd-sdk-python/python/wyrd/analytics/__init__.pyi for the existing closed
grant subject/request, copy and set-maintainer requests, and revision,
reference and access response envelopes used by revisions, references, access,
grant and revoke. Match required keys, optional members and discriminants to
crates/wyrd-spec/src/analytics.rs. Reuse compatible subject types where already
owned. Preserve genuinely open result cells and problem details. Runtime
validation and wire behavior remain unchanged.

You are not alone in the codebase. Preserve other task changes and adapt to
their existing owners rather than reverting them.

## Observable closure

| Existing requirement / finding | Scenario and assertion | Narrow proof |
|---|---|---|
| REQ-011, S04c, FIND-TASK-003-13 | Open the existing real Dashboard with two identical panel reads. After execution completes, actual Bifrost counter delta is one. | Existing production browser/BFF/server journey with repository Postgres. |
| REQ-011, S04c, FIND-TASK-003-13 | Change range through the page. Each completed range execution adds one actual read. Edit/move/resize/add panels locally without saving; actual delta is zero. | Same focused journey and existing probe; no mock substitution. |
| REQ-030, FIND-TASK-003-15 | Inspect the authored closed analytics request/response types against their existing wire owners. Required grant subject/level cannot be omitted by the declaration; closed envelopes and members no longer become Any. | Source parity review plus existing Python lint/type checks. No fixture framework or runtime model is required. |

Use the existing environment-owning runner for the Dashboard journey. The
recorded focused command is:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'a dashboard reads every panel'
```

Reuse the existing ts:build, ts:build:testing and build:server artifacts when
their inputs are unchanged; obtain canonical runner setup from mise.toml and
the identity UI harness. Confirm the actual selected test and record its
result. A setup error is not a runtime pass. Run mise run py:lints and
mise run py:typecheck for the stub changes, applicable UI checks/formatting,
and git diff --check. Record exact final selectors and candidate-bound results
in the original task's evidence. No broad journey suite is required here.

Do not reopen the settled population union, accepted mock differences,
rejected cost-total finding, or supersession-proof scope. Do not add server
machinery, durable state, dependencies, generic fixtures or historical RED
requirements. All other validated closures remain preserved.
