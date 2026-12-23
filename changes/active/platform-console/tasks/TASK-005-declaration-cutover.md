---
id: TASK-005
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 5
requirements: [REG-1, WF-1, WF-2, ADM-1, STORE-1, STORE-2, AC-3, AC-4, AC-5, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: [TASK-004]
---

# Register supported Cards and dispatch from their bindings

Use existing declarations, 002’s explicit authorization and 004’s retained result reads. Treat the [kind catalog](../../../../architecture/wyrd-design.md#kind-catalog), [binding decisions](../design/notes.md#binding-configuration--design-decision) and STORE-1/2 as one coordinated change. Own the declaration, scheduler, destination and dispatch backend, all projections and the promotion check. Use real HTTP and provider fixtures. No dependency on the new Registry or notification screens.

Follow the [task handoff](../acceptance.md#before-starting-a-task) and
[approved requirements](../spec.md). Use the [study assignments](../design/delivery-sequence.md#study-coverage)
and [command key](../acceptance.md#command-key). Record proof in each journey.

Update declarations, bindings and delivery variants in the Rust owners and generator inventory together. Regenerate both selected TypeScript audiences, update existing SPA consumers through `spa/generated/contracts.ts` and prove removed variants cannot be authored while permitted historical evidence remains readable. Keep one Card inventory.

## Acceptance in delivery order

Run `pg_principal_roles::console_delivery_permissions` together with
`pg_principal_roles::console_permission_catalog` at cutover. Require all six
destination and connection operations and no Trigger or Operator operations.

### 1. Publish only supported declarations (REG-1, STORE-1/2)

In `crates/wyrd-spec/src/{envelope.rs,card/,graph/composition.rs,refs/}` align registrability, declaration, schema and reference traversal. C3, `src/lib.rs:94`, checks canonical round trips, schema and sorted registrable inventory. RED shows 15, including Policy and Source. Preserve valid nested policy and source behavior and the nonregistrable External discriminator. Keep activation on the binding and permission audit with its existing owner. Follow declarations through `crates/shared/wyrd-loader`, `wyrd-client/src/cards/handle.rs`, `crates/wyrd/wyrd-server-registry/src/cards/{routes,resolve,service}.rs` and `wyrd-sql/src/queries/cards`. Run R (`server_registry`) at `pg_card_declaration_route::{console_schedule_belongs_to_binding,console_retired_declarations,console_supported_declarations}`. Open each accepted UID and verify its kind, name and version. Check retired submissions separately so a successful activation cannot conceal an accepted obsolete kind.

In `pg_card_declaration_route.rs` and `pg_openapi_contract.rs` drive all ten real declarations and reject retired, dangling and incompatible submissions before writes. Verify CLI, three SDKs, MCP discovery, schemas, generated outputs and examples agree. Exercise promotion on clean and populated installations with an active schedule, binding and retired grants. A refusal preserves previous selection, jobs, versions and grants. Repeat with supported declarations, explicit access and historical records. Query authorized audit and retained results after definition removal. Never convert old grants. Update existing declaration callers, including UI authoring and fixtures, in this cutover.

### 2. Configure independent bindings (WF-1, STORE-1/2)

C4, `crates/wyrd-spec/src/card/verifier/mod.rs:1198`, accepts explicit-only and inline schedule then currently accepts the retired Trigger reference. Change `VerificationBinding`, `card/trigger.rs`, composition, digest and all declaration projections. Run E (`server_registry`) at `pg_card_declaration_route::console_schedule_belongs_to_binding`. In `pg_card_declaration_route.rs` and `pg_verification_groups.rs` follow the two Verifiers on the same version. R checks each stored cron, zone and distinct digest. Preserve both identities when following scheduled occurrences across restart.

Edit one on a new version and compare digests, sibling and prior version. Exercise `crates/wyrd/wyrd-server-verification/src/{scheduler.rs,groups.rs}` with schedule windows, time zone, acknowledged evidence quiet period, omission, wrong target and incompatible Verifier. Check actual execution counts. Validate `VerificationControl::get_binding` and returned defaults and overrides, including many bindings. Block dangling references and incompatible release before state changes.

### 3. Authorize and resolve destinations (WF-1/2, ADM-1)

Extend `crates/wyrd/wyrd-server-platform/src/operators/{service.rs::OperatorConnectionControl,routes.rs}`, `crates/wyrd/wyrd-server-auth/src/operators.rs` and the existing catalog and assignment compiler. Replace retired Trigger and Operator operations with ADM-1’s explicit destination and connection operations in the same change as the encodings. Preserve independent permission audit. Exercise the workspace creation grant, individual scopes, connection use on attachment, invocation without credential disclosure and refusal of in-use removal in `pg_operator_connection_routes.rs`. Test draft and saved sends over HTTP, including incompatible target, origin policy, disablement, rate excess, unknown receipt and absence of verification or automatic resend. Ensure the public schemas and retained HTTP action agree.

### 4. Recover a partial delivery (WF-2, STORE-1)

R (`server_verification`) at `pg_operator_delivery::next_attempt_on_another_replica_uses_the_rotated_credential` records one successful webhook alongside Slack returning 503, then 200 after rotation on another replica. Keep both dispatch IDs, one webhook receipt, the original channel and rendered text, and the current token on retry. A separate destination edit must exercise the mutable destination owner through its real update operation. At dispatch creation freeze the selected non-secret target and resolved template per destination in existing coordination. In `crates/wyrd/wyrd-server-verification/src/operators.rs::OperatorWorker::{attempt,resolve}` reauthorize and obtain credentials at attempt time. In `pg_operator_delivery.rs` succeed on one sibling, fail another, edit the destination, rotate credentials and retry. Assert original target/template and dispatch ID, new credential and exactly one eligible retry.

X covers scheduler restart, debounce, provider fan-out, cross-replica secret rotation, revocation and PagerDuty deduplication. The GitHub delivery cases compare the check, comment, selected output and cleanup read. Retain these through the destination transition.

Repeat after revocation, disablement and unknown receipt. Compare provider receipts against retained Bifrost outcomes. Check READ-3 directory batch, history cursor, selected detail, provenance and sibling denials. Exclude provider bodies and secrets from responses and logs. Keep audit separate.

## Completion

Promote the ten supported kinds with valid explicit access. Prove incompatible promotion leaves active jobs, versions and grants untouched. Follow a scheduled execution and a retried delivery to retained outcomes. Supply exact references, binding defaults, test sends and delivery reads to 006 and 007.
