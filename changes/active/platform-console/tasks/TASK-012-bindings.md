---
id: TASK-012
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [REG-1, WF-1, WF-2, ADM-1, STORE-1, STORE-2, AC-3, AC-4, AC-5]
depends_on: [TASK-004]
---

# Promote and run versioned bindings

Keep the existing declaration, grant and dispatch readers and writers compatible in one cutover. Extend `EffectiveSpecs`, the grant compiler, `VerificationControl::get_binding` and both creation and consumption of dispatch snapshots in the same cutover. Keep the scheduler and group poller. Own the STORE-1 destination configuration, reference and connection-scope persistence needed by registration. 016 uses that same owner for public management.

**[Focused proof](README.md#focused-checks)** — Library checks in `wyrd-spec` for inventory and grant algebra. Focus `server_registry/pg_card_declaration_route`, `server_platform/pg_principal_roles`, `server_verification/pg_verification_runtime` and `pg_verification_groups` on changed behavior. Reuse the existing two-schedule and restart fixtures. For the worker, extend only the retry and refusal cases in [server_verification/pg_operator_delivery](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_operator_delivery.rs#L843). Exercise promotion through migration and serving boot before scheduler startup with the shipped binary. Check the served OpenAPI document and affected generated consumers.

## Acceptance

1. **STORE-2, ADM-1** — At promotion, accept clean and compatible state. Refuse each unsupported kind, activation, reference or grant before takeover. Compare jobs, grants and selected versions before and after. Retain explicit access and authorized history after definition removal.

2. **REG-1, WF-1** — Register two schedules on one Agent. Reopen by UID and read actual cadence and zone, missing from the current status response. Change one in a new version. Compare digests, sibling and prior version. Reject invalid declarations before writes.

3. **REG-1, ADM-1, WF-2** — Switch the ten kinds, inline activation, scoped operations, generated contracts and existing authoring surfaces together. Reject retired forms. Seed reusable destination configuration through its persistence owner. Register the reference and verify that dispatch freezes the resolved non-secret target, template and provenance. Preserve HTTP actions and fan-out.

4. **WF-2, ADM-1** — After a retryable provider failure, change the stored target and template through the same persistence owner. Match the retry receipt to the original dispatch ID, target and rendered message. In the refusal case revoke authority between attempts. Observe the worker refusing that dispatch with no further provider request. Neither case needs 016’s public editor.

5. **WF-1** — Across tick and restart compare executions by exact binding, version and occurrence. Omission stays manual. Only Repository accepts pull requests. Acknowledged activity extends the group deadline and produces one retained result.
