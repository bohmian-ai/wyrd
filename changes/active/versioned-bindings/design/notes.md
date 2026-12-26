# Versioned bindings and scheduling

Status: exploring

A developer can register two Verifiers on an Agent, reopen the exact
version and change one schedule in a new version. The sibling declaration
and prior version stay intact. Each eligible occurrence still produces
one execution with the expected inputs and a retained result.

## What changes

- **Declarations.** Reduce the [15 registrable kinds](../../../../crates/wyrd-spec/src/envelope.rs#L548)
  to the [approved ten](../../../../architecture/wyrd-design.md#kind-catalog).
  Retire standalone Trigger, Operator and Audit Cards. Keep Policy and Source
  nested and External nonregistrable. Accept only inline `runs_on` on a
  binding. Omission means explicit execution only. Update existing schemas,
  clients, CLI, MCP, authoring, examples and docs together.
- **Permissions.** Use scoped `cards:write` for activation. Replace retired
  operations with the [destination and connection grants](../../platform-console/spec.md#administration).
  Preserve explicit grants and independent Card, execution and audit access.
- **Dispatch.** Replace [Card lookup on retry](../../../../crates/wyrd/wyrd-server-verification/src/operators.rs#L260)
  with the non-secret target, template and provenance frozen at dispatch
  creation. Retain HTTP actions, fan-out, current permission checks and
  credential lookup per attempt. The [next change](../../../initiatives/platform-console/roadmap.md)
  owns destination management, test sends and history.

## What stays

Keep the [scheduler](../../../../crates/wyrd/wyrd-server-verification/src/scheduler.rs#L456),
queue and group poller. Preserve [activation rules](../../../../architecture/wyrd-design.md#binding-activation)
for active owners, frozen windows, skipped occurrences, group quiet periods
and Repository pull requests. Scheduling needs regression coverage here.

The exact Card carries the authored schedule. [Binding status](../../../../crates/wyrd-spec/src/verification.rs#L218)
reports readiness and next run but omits cron and zone. Preserve the
[required cadence read](../../../../architecture/wyrd-design.md#L2482) on that existing
operation. Keep digest checks in the registry. Avoid a status request per row.

## What proves the change

1. Extend the [two-schedule registration case](../../../../crates/wyrd/wyrd-testing/tests/server_registry/pg_card_declaration_route.rs#L8953)
   to reopen both versions by UID after one edit. Verify the changed digest,
   unchanged sibling and original schedules. Reuse existing declaration
   refusals and [permission checks](../../../../crates/wyrd/wyrd-testing/tests/server_platform/pg_principal_roles.rs#L2779).
2. Reuse the [restart test](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L3411).
   Compare executions by owner version, binding and due time. A total alone
   can hide a duplicate and a missed sibling. Retain [group handoff](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_groups.rs#L874)
   and [SDK result](../../../../sdks/wyrd-sdk-rust/tests/integration/observe_a_run.rs#L232) coverage.
3. At the [release boundary](../../platform-console/spec.md#persistence-and-read-limits),
   accept clean and compatible installs. Refuse incompatible active bindings,
   references or grants before mutation. Verify existing jobs and permissions
   survive refusal and authorized history survives definition removal.

Check registration and promotion first. Switch incompatible writers and
readers together so every merge can serve existing work. Apply the
[approved checks](../../platform-console/spec.md#evidence) to affected surfaces
and confirm integration on `main` before dependent rollout.
