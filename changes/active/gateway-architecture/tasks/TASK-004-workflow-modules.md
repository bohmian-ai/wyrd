---
id: TASK-004
kind: implementation
status: superseded
spec: SPEC-gateway-architecture
spec_revision: 2
requirements: [REQ-001, REQ-006, REQ-007, REQ-008]
depends_on: []
---

# Separate route registration and preserve test discovery

**Superseded under revision 3.** Follow the [remaining plan](TASK-005-provider-bindings.md).
[TASK-006](TASK-006-protocol-owners.md) owns the adapter split and
[TASK-007](TASK-007-server-workflows.md) owns all three server splits.
The revision 2 charter below is historical.

Move the [four oversized owners](../../../initiatives/gateway-access/gateway-audit.md#files-to-decompose)
by [workflow](../design/notes.md#module-boundaries) within their current
crates and targets. Keep this slice mechanical. Follow the
[shared verification and conflict guidance](TASK-001-direct-dispatch.md#delivery-across-the-packet).
No new test binary, public interface or duplicate fixture suite.

Apply the [file and Clippy limits, fixture rules and baseline checks](TASK-001-direct-dispatch.md#verification-for-all-four-tasks).
Select dev:test for adapter agreement and handler bounds, server gateway
pg_* invocation and administration cases, affected gateway HTTP journeys
and lint:workspace:governance.

## Acceptance

1. **REQ-001/007/008 · Local route comparison.** Separate registration
   in wyrd-server-gateway routes.rs from administration, inference,
   models, media and batch handlers. Keep bounds and tests with their
   owner. Compare method/path registrations and generated public OpenAPI
   operations and schemas before and after. Check affected handler journeys
   for unchanged statuses, errors and payloads. A compiling router can
   still omit an operation or change a schema.
2. **REQ-006/007 · Local selection.** Compare discovered cases and lane
   selection before and after, mapping changed module paths. Split
   wyrd-gateway adapter/tests.rs by protocol or workflow while retaining
   shared agreement coverage. Use the existing pg_invocation_tests/
   directory for invocation workflows and group pg_administration_tests.rs
   by credential, policy/deployment and read workflows. Keep pg_* isolation.
   Run affected agreement, bound and Postgres read assertions including
   gateway_views_and_section_writes_cost_fixed_statements across history
   sizes and the single-statement credential inventory. A renamed
   test that leaves the intended lane fails even if still discoverable.
3. **REQ-007/008 · Local and integrated.** Count physical lines including
   blanks, comments and tests for every resulting Rust file, retained
   originals and renames included. Require at most 2,500 each and workspace
   lint inheritance. The merge-base ratchet can miss an oversized original.
   Credit selected candidate CI for remaining moved cases.
