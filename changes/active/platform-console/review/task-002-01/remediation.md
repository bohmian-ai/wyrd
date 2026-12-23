# TASK-002-R1 — Restore human authentication journeys and complete measurement proof

| Field | Value |
|---|---|
| Specification | `SPEC-platform-console`, approved revision 4 |
| Original task | `changes/active/platform-console/tasks/TASK-002-identity-authorization.md` |
| Reviewed base | `ea2c9e59e543215bdd439eefbac02ab0ec836495` |
| Reviewed candidate | `17b3878242e137cf5628823d9818f59cf2b90eb0` |
| Findings | FIND-002-1 through FIND-002-6 |
| Required result | Working human authentication across the affected hosts and credible execution evidence for the existing authorization and performance contracts |

Keep the reviewed candidate immutable. Deliver the correction as one bounded remediation candidate.

## 1. Align public origins

**Findings:** FIND-002-1, FIND-002-2  
**Requirements:** RT-4, RT-6, AC-1

### Correction boundary

- `scripts/server/startup-common.sh`
- `scripts/server/test-startup-prod.sh`
- `wyrd-ui/app/lib/server/production-host.integration.test.ts`
- `tests/integration/pg_experiment_ui_e2e.rs`
- Existing test-server fixture configuration where necessary.

Choose the browser-facing origin before starting Rust. Supply the same value through the existing public URL configuration mechanism.

For startup, establish the published loopback address before container creation and pass `WYRD_PUBLIC_URL` to the serving process. Preserve the official image, existing database setup, nginx routing, restart and migration checks.

Exercise the human-login assertion after production-profile startup as well.

For the production-host journey, arrange the fixture lifecycle so Rust and the BFF share the predetermined origin.

For Experiment, use the existing builder configuration before `.start_bound()`.

Do not change `require_same_origin`, introduce a test-only Origin exception, trust forwarded headers as authority or restore browser API-key login.

### Closure

- Both startup lanes establish a password session, reach authenticated workspace content and refuse both retired browser-key entry points without issuing a session.
- Production-host reaches the existing Card, Bifrost, file preview, download and refusal assertions.
- Experiment signs in through the real password form and reaches its existing downstream assertions.

## 2. Preserve workspace cookie multiplicity

**Finding:** FIND-002-3  
**Requirements:** RT-4, READ-2, AC-1

### Correction boundary

Use the existing UI request cookie owner and browser-session forwarding owner.

- `wyrd-ui/app/server/cookies.ts`
- `wyrd-ui/app/lib/server/auth/browser-sessions.ts`
- Existing cookie interface and affected tests where required.

Preserve duplicate incoming values until Rust can apply the existing workspace selector. Cover session lookup, logout, password change and switching through their shared request handling.

Keep response cookie updates, clearing, enumeration, unrelated-workspace selection and single-cookie behavior intact. Preserve the distinction between an authentication refusal and an unavailable upstream.

### Closure

Extend the existing built production-host journey with two independently live sessions for the same workspace.

Observe:

- Ambiguous protected access is refused.
- Ambiguous logout does not revoke either session.
- Ambiguous password change does not change the credential.
- Each original session remains independently usable.
- A valid selected workspace continues to work alongside an unrelated workspace cookie.
- Ordinary logout still revokes only its selected session.

Retain the direct Rust selection and CLI-login assertions.

## 3. Establish catalog probe sensitivity

**Finding:** FIND-002-4  
**Requirements:** READ-1, READ-3, AC-P

### Correction boundary

Extend `permission_catalog()` in `tests/integration/pg_principal_roles.rs`.

Reuse `wyrd_testing::StatementCapture` and the existing real HTTP and Oracle operations.

Before the measured catalog request:

1. Observe a known SQL statement using the selected request instrumentation.
2. Observe a real Gate submission using that instrumentation.
3. Assert the expected observations.
4. Drain both captures.

Demonstrate that omitted work and additional work are distinguishable by the measurement.

Preserve the existing authenticated miss comparison, measured principal, one and fifty bindings, `no-store`, exact grants comparison, cold route resolution and warm follow-up.

### Closure

For both bearer and cookie catalog reads at both cardinalities, record:

| Observation | Required outcome |
|---|---|
| Known SQL control | Observed |
| Known Oracle control | Observed |
| Catalog HTTP requests | 1 per measured operation |
| Product SQL | 0 |
| Product Bifrost submissions | 0 |
| Authentication | Accounted for separately |
| Returned catalog | Expected operations and metadata |
| Grants before and after | Identical |

Do not add production instrumentation or a new measurement framework solely to close this finding.

## 4. Complete Oracle performance evidence

**Finding:** FIND-002-5  
**Requirements:** DATA-1, PERF-2, AC-P

### Correction boundary

Reuse the existing measurement owner in `pg_principal_roles.rs::console_transport_controls` and the populated fixture in `pg_github_pull_requests.rs::retained_reads_resolve_current_and_history_membership`.

Extend the affected journey or reuse its existing setup in a focused case. Preserve the actual SDK and Oracle execution boundary.

### Closure

- Run the existing transport control.
- Establish a positive cold or invalidated catalog lookup.
- Establish a populated authorized retained-review result.
- Preserve the sibling-family, table-only and Card-only controls.
- Observe the connected warm query with authentication accounted for separately.
- Assert zero additional warm catalog statements and the expected submission count.
- Delay recording using the existing recording test mechanism and establish that the caller receives the correct result before recording resumes.
- Record the wait inventory and measured results.

No production change is required unless the observation exposes an actual defect. No benchmark is assigned.

## 5. Complete identity and SDK execution evidence

**Finding:** FIND-002-6  
**Requirements:** RT-6, AC-1

Run the existing invitation, production identity, onboarding and Rust SDK GitHub journeys. Record the actual selectors, tested revision and discovered counts.

Retain existing password lifecycle, contact revision, reset, headless exchange, CLI recovery and grant enforcement coverage.

The existing Python and TypeScript results may carry forward when their fixture dependencies remain unchanged. Rerun affected consumers if the shared fixture changes.

## 6. Focused verification commands

Run from the repository root against the corrected candidate.

### A. Build affected test dependencies

```bash
mise run build:server
mise run ts:build
mise run ts:build:testing
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui install --frozen-lockfile
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui build
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec playwright install --only-shell chromium
```

### B. Server identity, catalog, grants and Oracle

Covers FIND-002-3 through FIND-002-6.

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -e
mise run db:migrate:all:inner
cargo nextest run --locked -p wyrd-server --test integration \
  --run-ignored=all -E "
  test(=pg_browser_sessions::local_signup_is_tenant_bound_and_rate_limited) |
  test(=pg_browser_sessions::browser_session_authority_is_tenant_bound_and_revocable) |
  test(=pg_browser_sessions::browser_session_requests_enforce_origin_and_bearer_precedence) |
  test(=pg_browser_sessions::browser_session_cookie_selection_on_shared_catalog_and_two_workspaces) |
  test(=pg_browser_sessions::persisted_api_key_browser_session_is_rejected) |
  test(=pg_browser_sessions::cli_login_propagates_unavailable_browser_session_store) |
  test(=pg_browser_sessions::console_service_key_is_headless_only) |
  test(=pg_principal_roles::console_permission_catalog) |
  test(=pg_principal_roles::console_transport_controls) |
  test(=pg_principal_roles::console_card_execution_split_and_revocation) |
  test(=pg_github_pull_requests::retained_reads_resolve_current_and_history_membership)"
'
```

Expected existing selection: **11 tests**. If additional regression cases are introduced, run their exact selectors and record them alongside these results.

### C. Rust SDK GitHub consumer

Covers FIND-002-6.

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -e
mise run db:migrate:all:inner
cargo nextest run --locked -p wyrd-ai --test integration \
  --run-ignored=all \
  -E "test(=github_connection::pg_tests::connections_associate_only_after_github_confirms_them)"
'
```

Expected existing selection: **1 test**.

### D. Production-host authentication and duplicate cookies

Covers FIND-002-2 and FIND-002-3.

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -e
mise run db:migrate:all:inner
WYRD_UI_INTEGRATION=1 \
  pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run \
  app/lib/server/production-host.integration.test.ts
'
```

Run the complete file, including the added duplicate-cookie observations. Confirm that authenticated content and downstream refusal assertions execute.

### E. Experiment browser consumer

Covers FIND-002-2.

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -e
mise run db:migrate:all:inner
WYRD_UI_INTEGRATION=1 \
  cargo nextest run --locked -p wyrd-server --test integration \
  --run-ignored=all --no-capture \
  -E "test(=pg_experiment_ui_e2e::experiment_ui_journey)"
'
```

Expected Rust selection: **1 journey**. Record the actual browser case results inside that journey.

### F. Production identity and onboarding

Covers FIND-002-3 and FIND-002-6.

```bash
mise run test:identity:ui
```

`mise.toml:912–932` owns the PostgreSQL, provider, build and browser lifecycle. Confirm execution of:

- `identity_ui_e2e::production_ui_bff_journey`
- `identity_ui_e2e::onboarding_ui_journey`
- `identity_ui_e2e::usage_ui_journey`

Retain the real provider and replica boundaries. Do not substitute a unit test, mocked provider-only check or package compilation.

### G. Official image startup

Covers FIND-002-1. **Linux host required.**

```bash
mise run test:server:startup:dev
mise run test:server:startup:prod
```

Record both exit statuses, tested commit and official image provenance. Confirm the production-profile human-login phase actually executes.

### H. Affected repository gates

```bash
mise run ui:check
mise run fmt:check
mise run lints
mise exec -- git diff --check
```

Run the applicable SDK gates if the correction changes shared testing bindings or their generated projections.

## 7. Evidence and submission

Append the remediation evidence to the owning task record. Include:

- Corrected candidate SHA and reviewed predecessor SHA.
- Exact commands and environment, including the Linux startup host.
- Discovered test counts, executed counts and final results.
- Catalog positive controls and measurements at both cardinalities.
- Oracle cold and warm measurements, submitted query counts, actual returned results and delayed-recording observation.
- Any carried-forward evidence and why its dependencies remain unchanged.

Submit the corrected candidate for independent remediation review against `17b3878242e137cf5628823d9818f59cf2b90eb0`, with the cumulative original range available.

Do not expand this remediation into SPA replacement, delivery vocabulary changes, migrations, benchmarks or unrelated refactoring.
