---
id: TASK-003
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-12, REQ-16, REQ-17]
depends_on: [TASK-002]
---

# Select jobs from changed inputs and their consumers

Use TASK-002's actual aggregate owners. Follow [selection order and examples](../../../initiatives/test-gate-runtime/research/monorepo.md#routing-after-the-crate-split) through `.github/scripts/detect-changes.sh`, `select-ci.py` (`select`, `Workspace.closure`, `ci_jobs`) and `.github/workflows/lints-test.yml`. Separate test targets and fixtures from shipped inputs before traversal. Keep normal and build edges transitive and direct dev consumers test-only. Preserve the reason for each decision in the existing summary. Avoid a second crate list.

## Acceptance

1. **Contributor edits a test or its fixture (REQ-16).** Derive expected consumers from target declarations, includes, scripts and environment flags independently of the selector. A lone `wyrd-testing/tests/server_registry/pg_analytics.rs` edit must execute its real server target without SDK platform or image builds. Exercise `server_platform/identity_ui_e2e.rs` through both board suites and the container, including provider and core settings. Exercise startup-image inputs through both distributions. A CLI dev edge alone cannot select images. Verify environment and case execution even when multiple commands select the same name.
2. **Contributor changes a split library (REQ-17).** Compare real Cargo consumers and lane contents for the 13 server and five Bifrost split crates with selector plans. Outbox production code must reach affected downstream checks and both images. Keep focused Bifrost verification for a self-contained test. Add missing consumers before accepting the shortcut. Check moved transport smoke modules through the Bifrost filters and storage through the emulator matrix. Empty or wrong-target selections fail even if the job succeeds.
3. **Contributor combines edits or moves a file (REQ-12).** Feed both paths of renames through change detection. Verify the union against independently expected jobs and real commands. Exercise global inputs, mixed Bifrost and other Rust, unknown ownership and ambiguous or deleted paths that require full selection. A focused match cannot hide another input. Preserve platform checks and release behavior.

Extend the existing detection tests under `.github/scripts/tests/` and run `mise run check:ci-selection`. Check the generated commands against `mise run test:identity:ui`, `mise run test:board:ui`, `mise run test:storage:matrix`, `mise run verify:bifrost` and actual image and server job reports for the corresponding inputs. Update [CI guidance](../../../../TESTING.md#what-ci-selects).
