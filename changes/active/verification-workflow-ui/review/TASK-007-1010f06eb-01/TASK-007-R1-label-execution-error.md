---
id: TASK-007-R1
kind: remediation
status: complete
spec: SPEC-verification-workflow-ui
spec_revision: 8
requirements: [REQ-009, AC-009]
parent_task: TASK-007
remediates: []
---

# Identify execution errors beside GitHub delivery

Review: **PASS** at `d74c51184` on 2026-11-25. See the [accepted verdict](../TASK-007-R1-d74c51184-01/verdict.md).

## Outcome and authority

A reader opens a cancelled PR member and sees GitHub delivery pending. The red cancellation message must clearly identify itself as the execution's error, so it cannot read as a failed delivery.

The maintainer explicitly approved the review's recommended AC-009 disposition: accept the delivery fact, existing reason/anchor wording, pending state and no delivery column; require an “Execution error” label/grouping; leave TASK-002/005 differences with their owners. This is a maintainer-directed presentation correction under REQ-009/AC-009, not an independently discovered finding. There are no retained stable finding IDs.

Original task: `changes/active/verification-workflow-ui/tasks/TASK-007-delivery-status.md`. Reviewed base: `5eb3241d60e230637f3d8686a505cc2ffcb1b785`. Reviewed candidate: `1010f06eb123cf1f7ff13459c17200461f58bfc4`. Approved revision 8 is preserved in the packet; revision 9 retains this assignment. See [verdict](verdict.md), [behavior report](task-review-behavior.md) and [independent validation](findings-validation.md).

## Existing owner and smallest correction

Use the existing `packages/ui/src/lib/components/VerificationExecution.svelte` execution-error presentation, which renders `status.error` after the facts grid (candidate lines 382–384). Label/group that existing message explicitly as “Execution error” and preserve its text and existing status/delivery values. The shared component serves the conventional page and other supported hosts; do not duplicate the correction in host routes.

The evidence is the cancelled member's production capture `repositories-execution-pinned-delivery-light-390.png`, where pending delivery is followed directly by an unlabeled red `pull_request_superseded` execution message. Its sibling dark/desktop captures and approved mock source are described in the original task and review context.

Do not alter backend state, provider behavior, delivery reasons, the accepted pending presentation, the member table, headers, identity formatting or unrelated working-tree hunks. No wire/schema, endpoint, read operation, retry mechanism or dependency change is needed.

## Closure scenarios and evidence

| Scenario | Mapping | Required proof |
|---|---|---|
| A cancelled PR member has a recorded execution error and pending delivery. | REQ-009 / AC-009 | Extend the existing focused delivery component case in `ui-library.test.ts` to assert that the execution error is explicitly labeled/grouped while delivery remains pending and never queued. Preserve the message and distinct verdict/delivery assertions. **Evidence — PASS.** `ui-library.test.ts` cancelled case in "a pull request execution shows its recorded GitHub delivery…" (`open(…, { status: 'cancelled', error: { code: 'pull_request_superseded', … } })`): `getByRole('note', { name: 'Execution error' })` contains the visible label and the unchanged `code: message`; delivery stays `pending`, never `queued`, and does not contain the error code; status stays `cancelled`. Earlier delivered/failed/skipped/pending/verdict assertions unchanged. RED before the component change: `TestingLibraryElementError: Unable to find an accessible element with the role "note" and name "Execution error"`. GREEN after: 1 passed. Command (after `pnpm --filter wyrd-ai-ui build`): `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-library.test.ts -t "a pull request execution shows its recorded GitHub delivery"`. Change: `VerificationExecution.svelte:383` — the existing `.failure` note gains `aria-label="Execution error"` and a leading `<strong>Execution error</strong>`; text, class and placement unchanged. `aria-label` rather than an id so two executions on one host page cannot collide. |
| The same cancelled member is opened in the production browser. | AC-009 | Reuse the existing pinned-history browser journey and capture its execution page at 1440px and 390px, light and dark. Inspect that the label clearly attributes the message to execution, with no horizontal overflow. Compare only this correction; retain the maintainer's approval of other TASK-007 differences. **Evidence — PASS.** `ui-pages.integration.test.ts` `showsRecorded` now also asserts `getByRole('note', { name: 'Execution error' })` contains "Execution error" on every member visit (reload, copied link, Back, touch). Added after the component fix, so GREEN on first run; the component RED above is the test-first evidence. Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && env WYRD_UI_INTEGRATION=1 WYRD_UI_CAPTURE_DIR=<dir> pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.integration.test.ts -t 'a pinned earlier review set member keeps'"` → 1 passed, 28 skipped; the capture helper's no-horizontal-scroll assertion passed at both widths and modes. Inspected `repositories-execution-pinned-delivery-{light,dark}-{1440,390}.png`: at 390 the bold red "✕ Execution error" begins its own line below "GITHUB DELIVERY ○ pending"; at 1440 it sits under the facts row. Nothing else changed. Limitation: as in the original run, the working tree held other tasks' unrelated unstaged hunks during this run. |

`mise run ui:check`: 121 tests passed; svelte-check 0 errors, 0 warnings. `git diff --check` clean. Non-goals held: no backend, wire, delivery-reason, pending, member-table, header or identity change. TDD: PASS for this remediation.

Use the existing test owners and fixtures. Run the focused component selector with the shared UI package built, then `mise run ui:check`. Reuse the original task's managed-Postgres/browser runner with selector `a pinned earlier review set member keeps` and capture directory; do not run the full journey suite merely to prove the label. Record exact commands, outcomes, captures and any execution limitation in this task. Preserve prior TDD history; a new focused assertion can establish the missing label before this correction without inventing historical RED for earlier work.

Implementation and the verification above are complete; independent task review remains, at the maintainer's request. Return the bounded result to the caller; do not initiate another review without a maintainer request. Do not commit or push unless asked.
