---
id: TASK-006
kind: delivery-group
status: superseded
spec: SPEC-platform-console
spec_revision: 6
requirements: [REG-2, REG-3, WF-1, Q-1, VIS-1, AC-3, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: [TASK-005D]
---

# Inspect exact Card versions and compare Runs

> Scope only. [Plan this group as ordered slices](../design/delivery-sequence.md#execution-target-after-approval) before implementation.

Take 005’s ten-kind inventory and versioned bindings into 003B’s shell. Use 004’s authorized charts and evidence navigation. Follow the [Service chart](../design/product-reads.md#service-charts) and [Experiment](../design/product-reads.md#experiments) tables. Use existing SDK registrations and recorded Runs, without requiring GitHub setup.

Follow the [task handoff](../acceptance.md#before-starting-a-task) and
[approved requirements](../spec.md). Use the [study assignments](../design/delivery-sequence.md#study-coverage)
and [command key](../acceptance.md#command-key). Record proof in each journey.

Restore the [006 transfers](../acceptance.md#browser-assertion-transfer) with 004’s evidence navigation and dashboard options plus existing file contracts. Use 003B’s SDK seeds and shared Vitest launcher via `pg_experiment_ui_e2e::experiment_ui_journey` for all four cases in `tests/experiment.integration.test.ts` at the bound Rust origin. Until those browser cases return, `pg_experiment_ui_e2e::experiment_ui_journey` in `server_platform` is a direct server proof only. Use B for linked Card and Service entry.

## Acceptance in delivery order

### 1. Inspect a version (REG-2)

Use `list_cards`, `card_inventory_for`, `get_card_spec_by_ref` and `card_file` with `spa/features/{cards,service}/` and their generated domain options. In B and the declaration journey seed two versions with different UIDs, many bindings, shared and denied files. Compare identity and metadata on direct entry, version change, references and Back.

X exercises semver ordering, tenant-safe delete, unresolved target rollback, preview bytes, authorization before use and single metadata resolution.

Inspect each assigned body against actual declarations, including highlighted source, variables, relationships and capabilities. Check exact Service chart pins and starter fallback using 004’s dashboard execution. Assert bounded visible-only batches, one lookup per pin family and no second Card hydration. Deny a linked artifact directly and via the UI.

### 2. Inspect the selected binding (REG-2, WF-1)

Use the approved Card identity row and tabs, keeping version and UID in navigation. Open a version with many Verifiers. Select each binding and compare its Verifier, activation, template and destination defaults or overrides with 005’s returned binding. Changing versions cannot carry the old selection into a sibling. Check linked definitions and files with and without their own grants. Use the recorded Repository identity for navigation. Review history and connection setup belong to 007.

### 3. Compare Runs (REG-3)

Extend `crates/wyrd/wyrd-server-registry/src/experiments/{service.rs::Tracking,history.rs,routes.rs}` and `spa/features/experiments/`. Drive `pg_experiment_tracking.rs` and `pg_experiment_ui_e2e.rs` from recorded Runs with repeated metrics, parameters, plots, hardware and outputs. Compare provisional, absent and measured-zero values. Prove Run and Experiment authorization before aggregation, exact pinned comparison order and independent failed sections. Check the Experiments table row by row, including comparison plus initial curves at two requests/two waves/seven Bifrost statements, and one lineage selection per up to 20 Model UIDs.

Page only missing curves. Replace a table with a file at one path. Resolve newest sequence and ordinal before kind, reject the obsolete UID before preview and check both table access and Run restriction. Distinguish a registered empty table. Check one batched metadata resolution and no per-file fetch. Preserve the selection on return.

Retain E’s `pg_experiment_tracking::recorded_reads_survive_a_missing_coordination_row` proof of results after coordination cleanup.

Retain E’s `pg_experiment_tracking::run_files_list_current_completed_outputs_in_path_order` ordered path checks. Wait separately for terminal status and the current four output paths with the replacement UID. A recording flag cannot prove visibility. R’s `pg_experiment_tracking::console_zero_is_not_missing` distinguishes recorded zero from an absent series. Preserve the remaining authorization and paging assertions.

## Completion

The same pinned version and Run selection survive navigation and Back. Measurements and authorized files agree with the independent seeds. Supply working Repository detail, Verifier selection and exact version links to 007.
