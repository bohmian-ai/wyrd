---
id: TASK-014
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [REG-3, REG-2, Q-1, AC-3]
depends_on: [TASK-013]
---

# Compare recorded Runs and current outputs

Enter from 013’s exact Experiment. Extend `Tracking` and its history reads. Reuse file authorization, the SDK-seeded workspace and shared browser launcher. Keep Run authorization ahead of aggregation.

**[Focused proof](README.md#focused-checks)** — Focus `server_registry/pg_experiment_tracking`. Restore Chromium in `server_platform/pg_experiment_ui_e2e` using only its case from the [Experiment selection](../acceptance.md#experiment-browser-selection). Retain coordination-cleanup and current-path checks. Apply [Experiment limits](../design/product-reads.md#experiments).

## Acceptance

1. **REG-3** — Select Runs in a known order. Compare repeated metrics, parameters, plots and hardware across tabs and refresh. Distinguish provisional, missing and measured zero. Preserve selection across failed sections, navigation and late replies.

2. **REG-3** — Measure initial comparison plus curves at two requests, two browser waves and seven Bifrost statements. Page only missing curves. Batch lineage by up to 20 Model UIDs.

3. **REG-3** — Replace a table with a file at one path. Resolve latest sequence and ordinal before kind. Reject the stale UID. Check empty tables, isolated HTML, exact download bytes, denied Run and table access and foreign tenant refusal. Observe actual output visibility after coordination cleanup.
