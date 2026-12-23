---
id: TASK-002-R2
kind: remediation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
requirements: [REQ-001, REQ-005, REQ-030]
parent_task: TASK-002
remediates: [FIND-TASK-002-3, FIND-TASK-002-4]
---

# Complete visible Service descriptions and trend identity

An engineer opening Overview must see the available description of each listed exact Service and distinguish its trend series using the approved marker and dash conventions. Complete these two remaining portions of the r1 remediation at their existing owners.

Original task: `changes/active/wyrd-ui-refresh/tasks/TASK-002-observe.md`.
Approved contract: SPEC-wyrd-ui-refresh revision 4.
Original review base: `7a875f1fb6175e4e5a22abfa48f640a7895b157f`.
Prior candidate: `59e35a34bc2f88e560a353f49bd48d4a43dc16e4`.
Reviewed candidate: `c7cdcc3b736893402069b4e5d5ef276c9de4fc17`.
Diagnoses, exact locations and authority: `findings-validation.md` in this directory.

## Remaining correction boundary

1. **FIND-TASK-002-3 — descriptions for visible exact identities.** The name-filtered `cards.list` in `loadObserveOverview` removes unrelated Service families, but still retrieves only the oldest 200 versions across the listed names. With more than 200 versions of one visible Service, its current version's available description is lost. The shared cap can also let one listed family's historical versions displace another listed family's description. REQ-001/REQ-005 and the Service-description ruling contain no version-history exemption. Reuse the authorized registry summary/filter mechanism to resolve the listed exact identities in bounded work, preserving same-row `CardSummary.description`. Do not replace the cap with an unbounded history sweep or hydrate each displayed row. Use the existing exact identity metadata filter where supported; any necessary contract change must follow its authority rather than being invented in the UI. Keep the five telemetry reads concurrent, and update the actual registry read/count assertion and task evidence for the corrected bounded flow.

2. **FIND-TASK-002-4 — fifth trend style.** Counts, durations, ages, dates and the Error rate legend are corrected. The trend styling still cycles four marker/dash pairs, so a fifth environment repeats the first circle/solid pair instead of the mock's cross/`1 3` pair. Complete the fifth pair in the shared Chart's existing trend styling and marker mechanism. Preserve all non-trend defaults, SQL, saved definitions and chart interactions. This is a small presentation correction, not a chart framework or palette redesign.

## Observable closure

| Scenario | Finding / existing requirement | Narrowest credible proof |
| --- | --- | --- |
| Register more than 200 versions of one Service; only its later described exact version reports telemetry. Overview resolves that version's description, without scanning its whole history. Include a second visible described family to establish that one family's history cannot consume the other's lookup capacity. | FIND-TASK-002-3; REQ-001/005, description ruling, REQ-030 projection preservation | Extend the existing real registry-plus-Overview loader seam in `src/lib/ui-library.integration.test.ts`; assert the exact descriptions and bounded read requests. Retain the existing component assertion that consumes the descriptions into the version line. |
| Render five populated trend series. The fifth plot and legend use cross/`1 3`, while the first four retain their approved pairs. Non-trend Chart consumers retain their prior marker/dash behavior. | FIND-TASK-002-4; REQ-001/005, approved mock and standing mock rule | Extend the existing component assertions in `src/lib/ui-pages.test.ts`; compare production and mock at matching desktop/narrow widths in light and dark. Reuse existing Chart interaction and overflow proof where unchanged. |

Use the existing runners: `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t '<confirmed selector>'`; and `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-library.integration.test.ts -t '<confirmed selector>'`. Record actual selectors, assertions and results in the original task evidence. Use the existing production browser capture runner for the visual comparison. Run `mise run ui:check` and applicable formatting/lints; codegen/SDK checks apply only if their inputs change. No broad journey suite, benchmark, historical RED reconstruction or new recovery harness is requested.

Preserve the closed exact-percentile, selected-activity, retry and behavioral-test-name fixes; tenant/source authorization; section isolation; pruning and query counts; URL context; and the saved-dashboard copy flow. No new durable state, migrations, coordination protocol, whole-catalog pagination, unrelated refactoring or product requirement is authorized.
