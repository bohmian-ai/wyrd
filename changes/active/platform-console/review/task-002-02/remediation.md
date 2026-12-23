# TASK-002-R2 — Complete identity and retained-review verification

**Specification** `SPEC-platform-console`, approved revision 4  
**Original task** `TASK-002-identity-authorization.md`  
**Reviewed candidate** `92d9acaf031e2db2a39e36ebe942f07ae7740c1d`  
**Prior candidate** `17b3878242e137cf5628823d9818f59cf2b90eb0`  
**Original base** `ea2c9e59e543215bdd439eefbac02ab0ec836495`  
**Findings** FIND-002-1, FIND-002-3, FIND-002-5, FIND-002-6

## Outcome

Demonstrate successful official-image human authentication, preservation of both original sessions after ambiguous requests, exact retained-review membership during delayed recording and completion of the required repository gates.

Preserve the accepted origin, cookie-forwarding and catalog corrections.

## 1. Prove session survival through the production host

**Finding** FIND-002-3  
**Requirements** RT-4, READ-2, AC-1

**Owner** `crates/wyrd/wyrd-server/wyrd-ui/app/lib/server/production-host.integration.test.ts:333–337,348`

The positive protected reads currently follow redirects, allowing a login page to satisfy a successful status assertion.

Use manual redirect handling for each positive protected read.

Require all four observations.

1. The first original session directly returns authenticated workspace content after the ambiguous requests.
2. The second original session independently returns authenticated workspace content.
3. The selected session directly succeeds alongside the unrelated workspace cookie.
4. After ordinary logout of the first session, the second session directly succeeds.

Preserve the ambiguous protected access, logout and password-change refusals, original-password success, replacement-password refusal and selected-session revocation checks.

Reuse the existing built-host journey and its two independently issued sessions.

## 2. Verify exact retained-review membership

**Finding** FIND-002-5  
**Requirements** DATA-1, PERF-2, AC-P

**Owner** `crates/wyrd/wyrd-server/tests/integration/pg_github_pull_requests.rs::retained_review_warm_query_and_delayed_recording`

Use the original accepted review response as the independent expected result.

Collect every returned generation and execution ID across the complete SDK stream. Compare the ordered rows with the expected generation and sorted accepted execution IDs.

Reuse the existing `accepted` and `sorted` helpers.

Apply the comparison to the cold, warm and stalled-recording executions.

For the delayed query, compare the captured SQL sequence with the exact authentication baseline. Require exactly one submission and complete the result assertions before `held.release()`.

Preserve the positive cold lookup, populated result, connected warm control, sibling-family, table-only and Card-only cases.

No production Oracle or recording changes are assigned.

## 3. Complete official startup execution

**Finding** FIND-002-1  
**Requirements** RT-4, RT-6, AC-1

Run the existing official image lanes on Linux against the corrected source.

```bash
mise run test:server:startup:dev
mise run test:server:startup:prod
```

The existing CI image job is an acceptable execution owner.

Record the tested source revision, Linux runner, immutable image ID, source revision label and both exit statuses.

Confirm the startup output establishes:

- Successful human password authentication and authenticated navigation.
- Refusal of both retired browser-key entry points without issuing a session.
- Successful migration refusal and retry.
- Human login after the production-profile restart.
- Successful SDK persistence verification and all four production phases.

Do not weaken the existing Linux build restriction or Origin enforcement.

## 4. Focused verification

**Findings** FIND-002-3, FIND-002-5, FIND-002-6

Build the production UI and required dependencies using the prior remediation §6.A recipe when needed.

Run the corrected production-host journey.

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -c '
set -e
mise run db:migrate:all:inner
WYRD_UI_INTEGRATION=1 \
  pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run \
  app/lib/server/production-host.integration.test.ts
'
```

Run the corrected retained-review journey and existing transport control.

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -c '
set -e
mise run db:migrate:all:inner
cargo nextest run --locked -p wyrd-server --test integration \
  --run-ignored=all -E "
  test(=pg_github_pull_requests::retained_review_warm_query_and_delayed_recording) |
  test(=pg_principal_roles::console_transport_controls)"
'
```

Expected selections are one production-host test and two Rust integration tests.

Run the affected gates sequentially.

```bash
mise run ui:check
mise run fmt:check
mise run lints
mise exec -- git diff --check
```

The complete `lints` task is required. Preserve its workspace all-feature, all-target and server-binary checks.

## 5. Evidence and carry-forward

**Finding** FIND-002-6

Append the corrected evidence to TASK-002.

Record:

- Tested source revision and predecessor.
- Exact focused commands and environment.
- Discovered and executed counts, outcomes and relevant runner qualifications.
- Direct authenticated responses for both original sessions and the unrelated-cookie control.
- Expected and observed retained generation and execution membership.
- Authentication baseline, warm and delayed SQL observations and submission counts.
- Recording completion order.
- Linux image provenance and startup results.
- Current workspace lint outcome.

Recover revision-linked evidence for previously successful executions where available. Rerun only affected cases or cases whose required execution cannot be established.

The existing Experiment, catalog, identity, CLI, Python and TypeScript evidence may carry forward where its source, dependencies and execution provenance remain valid.

## 6. Boundaries and completion

No additional product capability, migration, benchmark, production instrumentation, session architecture change, SPA replacement or permission vocabulary change is assigned.

FIND-002-2 and FIND-002-4 remain closed unless subsequent changes affect their verified behavior.

Submit the corrected immutable candidate for independent remediation review against `92d9acaf031e2db2a39e36ebe942f07ae7740c1d`, retaining the original cumulative range.

Completion requires credible closure of the four remaining stable findings.
