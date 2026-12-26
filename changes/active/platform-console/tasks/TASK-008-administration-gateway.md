---
id: TASK-008
kind: delivery-group
status: superseded
spec: SPEC-platform-console
spec_revision: 6
requirements: [ADM-1, ADM-2, ADM-3, ADM-4, STORE-1, STORE-2, Q-1, VIS-1, AC-5, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: [TASK-007]
---

# Administer access, Gateway and platform operations

> Scope only. [Plan this group as ordered slices](../design/delivery-sequence.md#execution-target-after-approval) before implementation.

Use the 002 catalog and compiler, 005 resource operations, 007 integration state and 003B shell. Own Settings navigation and the separate platform session and routes. Preserve 007 links. Supply the eight existing Settings sources and bounded Gateway summary for 009. The complete Settings landing page belongs to 009.

Follow the [task handoff](../acceptance.md#before-starting-a-task) and
[approved requirements](../spec.md). Use the [study assignments](../design/delivery-sequence.md#study-coverage)
and [command key](../acceptance.md#command-key). Record proof in each journey.

Use `spa/features/{access,members,gateway,platform}/`, shared Account controls and `spa/routes/platform/` with distinct platform identity. Through B and I restore the [008 transfers](../acceptance.md#browser-assertion-transfer), including invitation creation through enrollment and CLI approval, changed grants, replacement and required SSO, platform isolation, both telemetry configurations and Gateway. In `tests/platform-performance.integration.test.ts` verify replica selection and Back reload metrics alone, range changes reload the view and unconfigured status stops further work.

## Acceptance in delivery order

### 1. Assign a scoped role (ADM-1)

Consume the authorized Rust permission catalog in `spa/features/access/`. Distinguish role definition from subject, role and scope assignment. Show contributing and excluded operations. Reject an empty contribution on both client and server. Use B and `pg_principal_roles.rs` for workspace, family, version, connection and destination scopes. Verify one cold catalog read, zero preview or fresh reads and no extra statements. Compare Card-only, execution-only, combined and denied subjects against actual links, downloads, aggregates and SQL. Change a grant and observe affected results invalidate.

### 2. Manage members and credentials (ADM-2)

In `crates/wyrd/wyrd-server-platform/src/principals/routes.rs::create_service_principal` and `crates/wyrd/wyrd-server-platform/src/admin/identity.rs` use the same compiler at atomic creation. In I and `platform_admin_e2e/{company_sso,contacts,stored_secrets}.rs` exercise invitations, selection, suspension, credential-only creation, no implicit family grant and optional scoped role. Invalid assignment leaves no principal or key. Show key once.

Require recent company proof before enforcement, show unlinked users and revoke affected sessions and renewals. Prove blocked provider has no bypass. Replace workspace secrets without echo, check owner-specific integration and retention minimums. Account never reads admin totals, key paging never rediscovers workspaces and expiration never reloads access counts.

### 3. Operate Gateway (ADM-4)

Use the [Gateway projections and budgets](../design/product-reads.md#gateway). Read the four numbers below as HTTP requests, browser waves, Bifrost statements and engine waves. Keep Gateway usage queries in `crates/wyrd/wyrd-server-gateway/src/{service.rs::GatewayAdministration,service/views.rs,usage.rs}`. In B and `crates/wyrd/wyrd-server-gateway/src/pg_administration_tests.rs` refuse a delayed panel, observe siblings first and preserve independent drafts. Assert configuration-only deployment reads and all Gateway table limits, including Overview 6/1/7/2 and model cursor 1/1/3/2. Verify exact costs, unpriced versus refused, ordered fallback, historical prices, UTC-period duplicate prevention and Report only default. Run controlled calls as scoped User and Service account plus role/workspace budgets.

Y at `crates/wyrd/wyrd-server-gateway/src/pg_invocation_tests.rs` (selector `-p wyrd-server-gateway --lib -E 'test(=pg_invocation_tests::console_capture_pressure_preserves_dispatch_and_spend)'`) holds all reservable slots across the provider call. Keep normal and bound dispatch, settlement, restored payload recording and metadata checks. Separately run R at `pg_invocation_tests::console_ordinary_capture_saturation`. Park encoding, fill ordinary slots, wait for each capture decision, verify one loss each for a completed and refused call, unchanged other workspace and resumed recording after drain. Compare dispatch count, captured IDs and settled cost. Retain Y’s policy, budget subject and unpriced controls.

A budget never grants invocation. In `invocation.rs::GatewayInvocation`, `ledger.rs`, `capture.rs` and `recorder.rs` remove the blocking reservation. In `pg_invocation_tests.rs` saturate staging, reconcile attributed drops with successful calls and unchanged covered admission/settlement. Test disabled/metadata mapping, explicit return, directional fields and redaction. Inspect both Bifrost payload and returned content before and after the change.

E at `pg_principal_roles::console_overview_owner_costs` captures the eight existing HTTP owners before composition. The baseline measured 15 statements in total across separate requests. Depth is inferred from the source awaits. The statement/depth pairs follow. Access counts 2/2, invitations 2/2, providers 1/1, login policy 3/3, deployments 2/2, controls 3/3, expiration 1/1 (inherited policy joins the page) and GitHub 1/1. Exercise the single Gateway count and cost summary independently of full panels. Keep the eight measurements for 009.

### 4. Provision safely (ADM-3, STORE-1)

Use `crates/wyrd/wyrd-server-platform/src/platform/{console,identity,provisioning,credentials,recovery,stored_secrets}.rs` and `spa/routes/platform/`. Exercise `TenantProvisioning` in `platform_admin_e2e/{console,signup,setup,methods}.rs` and I. Race key reservation and first-owner attempts, revoke/replace, expire, lose mail and complete manual handoff. Check activation once after acceptance, atomic local admin rollback, preregistered OIDC and protected resources.

Verify idle, absolute and five-minute same-method proof windows, credential revision, cancellation, wrong identity, blocked popup and late callback. Preserve unsent drafts. Deny cross-plane credentials, browser recovery and escalation. Exercise owner-authorized headless maintenance independently.

Retain E’s `platform_admin_e2e::console::platform_console_sessions_end_on_every_replica` proof of session termination across replicas.

### 5. Diagnose the deployment (ADM-3)

R at `wyrd-testing/tests/bifrost/server/platform_telemetry.rs:191,503` inspects real raw trace search and detail bodies before SDK projection. Keep the operational trace ID and refuse tenant text, service names and credentials. Repeat with browser sessions against the separate platform surface.

Through `crates/wyrd/wyrd-server-platform/src/platform/telemetry/mod.rs::platform_telemetry_router` and `spa/features/platform/` check status first, then parallel configured metrics and optional subsystem trace search. Refusal stops dependent work.

Exercise READ-3 directories, replica selection, hidden/overlapping 15-second refresh, unconfigured backend, 16-panel and four-call limits, five samples ordered by first retained server span and exact operational trace. Use customer sentinel data and inspect raw responses as well as the screen. Platform-only authority never reads workspace captures, traces, files, keys or credentials.

## Completion

Members, credentials, Gateway controls and platform operations work under separate authority. Check platform raw responses against workspace sentinels. Supply authenticated platform resource access, Settings navigation, eight measured owners and Gateway totals to 009.
