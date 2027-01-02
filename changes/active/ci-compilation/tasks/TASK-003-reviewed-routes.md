---
id: TASK-003
kind: implementation
status: proposed
spec: SPEC-ci-compilation
spec_revision: 2
requirements: [REQ-002, REQ-006]
depends_on: [TASK-002]
---

# Preserve specialized test and fixture consumers

Use 002's nested lint wiring and 001's target associations for the remaining reviewed test and fixture
inputs. Keep each required environment while removing accidental package
expansion. Keep production traversal with 002.

## Ownership and limits

[Explicit routes](../../../../.github/scripts/select-ci.py), their
[workflow consumers](../../../../.github/workflows/lints-test.yml) and
[mise lanes](../../../../mise.toml) own this switch. Reuse their feature,
filter, service and image configuration. A target with no family package
list must still receive its own lint selection where required.

Keep verify:bifrost as the complete capability gate. Its check dependency
can reintroduce workspace Clippy. Apply the shared scoped lint selection
there without dropping standalone coverage. Retain conservative fallbacks.
No changes to product tests, service lifetimes or image publication.

## Acceptance

1. **Local routes · REQ-002/006.** Extend existing selection evidence
   through test:wyrd or specialist commands for each remaining rule.
   Compare target roots and consumers with manifests and fixture uses.
   Cover the GitHub guide's CLI and server targets, pre-tenant transport
   and identity provider fixtures. Check the union on combined inputs and
   renames. Include an outbox edit plus a Scribe test. Require both the
   production consumers and specialized test coverage under the existing
   selection rules, with no duplicate capability lint. A narrower route
   must never erase another required environment.
   Reuse existing unknown, deleted, mixed Bifrost and global fallback cases.
2. **Bifrost · REQ-002.** For self-contained Scribe and moved transport
   inputs inspect verify:bifrost execution against the owning Scribe and
   transport filters in test:bifrost:journey:scribe and
   test:bifrost:integration:server. Preserve the Scribe physical-object
   qualification exclusion and the isolated configured-origin ignored
   case. Preserve ordinary and ignored obligations with no duplicate
   test:bifrost:gate. That shard runs ignored cases only and cannot prove
   ordinary coverage. Credit matching CI executions. Where wiring changes,
   exercise the affected real lane with its Postgres and worker setup.
3. **Storage and images · REQ-002/006.** For storage_e2e verify the
   storage-emulator feature and real test:storage:matrix results with
   storage:up and cleanup. For startup_image_journey retain both image
   families and test:server:startup development and production checks.
   Use selected CI for platform images. Missing a required emulator or
   substituting the default registry executable must be visible.
4. **Identity · REQ-002.** For identity_ui_e2e compare server_platform
   selection, test:identity:ui, test:board:ui and image-bound
   test:identity:ui:container with actual case records including both
   board modes. Shared provider inputs retain test:identity:journey too.
   Use selected CI or equivalent real lane results for changed wiring.
   005 owns preparation counts. Repeat no unchanged journey solely to
   prove selector behavior.

Apply the [shared charter](README.md#shared-charter) and [design](../design/notes.md).
Rust file and Clippy caps apply only to Rust edits. No product changes.
