---
id: TASK-006-R2
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
original_task: TASK-006
remediates: [FIND-TASK-006-10]
---

# Preserve concurrent Performance source reads

A platform administrator opening a section must not wait for trace search to finish before healthy metrics can start loading. Restore concurrent source reads while keeping automatic refresh limited to metrics.

Subject: base 1472212fb521b9ac645996e34f8772d2721c8af9; prior candidate d5bb1b09e8b74f15b00c51a439487c638a3e88ea; reviewed candidate 27c03e72c44d4c2c993ef80c79be7dc8352d5adf. Original task: changes/active/wyrd-ui-refresh/tasks/TASK-006-platform-performance.md. Approved spec revision 4, REQ-024, original S04b/S05a, and implementation-plan.md maintainer hard rule 2 govern. Full validated diagnosis: findings-validation.md, FIND-TASK-006-10.

## Correction boundary

Reuse the existing Performance SvelteKit layout/page load and session API owners. Currently the layout awaits traces/search, and the page awaits that layout before starting metrics/query. This replaces the prior concurrent reads with a serial dependency, adding up to the trace deadline before metrics even start. The existing query-count test asserts that only one read is active and therefore does not prevent the regression.

After status authorizes a configured non-Overview section, start the one metrics batch and one trace search independently without waiting for the other source's completion. Retain the status-first denial/unconfigured decisions, current platform checks, request cancellation, one metrics authorization/audit, per-panel failure rendering and all backend bounds. Keep timer and visible-again metric invalidation from repeating trace search. Update the original task's query audit/evidence to describe the resulting actual load scheduling and the Memory panel count of eight.

No new persistence, coordination protocol, generic refresh framework, public endpoint, benchmark or broader telemetry feature is authorized. Do not change the closed prior findings or the rejected FIND-TASK-006-5.

## Observable closure

- In the existing ui-pages.test.ts load owner, hold the trace response pending for a configured non-Overview section. Assert that the metrics batch starts before the trace response is released; complete both and assert the resulting metrics and trace data. This is the narrow deterministic consumer seam for FIND-TASK-006-10, S04b/S05a and the concurrency rule.
- Preserve exact per-section request counts: one status, one deduplicated metrics batch and at most one trace search on explicit full loads; eight Memory panel reads. Source failures retain the other source's answer.
- Preserve the existing refresh regression: after two automatic refreshes, three metric batches and one trace search; an explicit section/range action performs one search. Hidden views remain paused, and obsolete/disconnected reads retain request signals.
- Run the exact affected Vitest selectors through mise and record their actual results in TASK-006. Inspect the existing ui:check task and run mise run ui:check for the UI edit. Reuse the focused connected Performance browser journey and capture proof where unchanged; rerun its existing exact selector if the correction changes its navigation/refresh path. No Rust, Postgres or full journey aggregate is required solely for a load-scheduling correction unless affected inputs demand it.

Return correction and focused evidence for independent remediation review. Do not merge, commit or push under this record.
