# TASK-002-R3 — Identify the tested remediation source

**Specification** `SPEC-platform-console`, approved revision 4  
**Original task** `TASK-002-identity-authorization.md`  
**Original base** `ea2c9e59e543215bdd439eefbac02ab0ec836495`  
**Prior candidate** `92d9acaf031e2db2a39e36ebe942f07ae7740c1d`  
**Reviewed candidate** `9618fc5c52efa3a4d562ca3ad5df49553838f012`  
**Finding** FIND-002-6

## Outcome

Allow an independent reviewer to identify which immutable source produced the recorded passing executions.

## Correction boundary

Update only the execution evidence in `changes/active/platform-console/tasks/TASK-002-identity-authorization.md`, currently lines 198–207.

TASK-002-R2 §5 explicitly requires the tested source revision and predecessor. The predecessor is recorded. The corrected tested revision remains unspecified.

Recover the tested-source identity for the existing executions.

1. Production-host integration test, 1/1 in 12.05s.
2. Retained-review and transport integration tests, 2/2 in 6.021s.
3. Formatting, full workspace lints, UI checks and whitespace checks, recorded exit 0 in 10m29s.

If the execution records establish that all three used the source committed as `9618fc5c52efa3a4d562ca3ad5df49553838f012`, record that fact once for the shared evidence. Identify any differences if executions used distinct source revisions.

Do not invent provenance. Rerun only executions whose tested source cannot otherwise be established, using the existing TASK-002-R2 §4 commands.

## Closure criteria

- The task explicitly identifies the corrected tested revision or equivalent immutable source identity.
- The identity covers the recorded focused test executions and mandatory gates.
- The predecessor, commands, environment, outcomes and qualifications remain available.
- The reviewed test and production source remain unchanged.
- The maintainer-approved Linux CI deferral remains documented.

## Non-goals

No additional production changes, test redesign, permission changes, benchmarks, migrations, image execution on Darwin or repetition of already attributable successful executions.

FIND-002-1 through FIND-002-5 require no further local correction.
