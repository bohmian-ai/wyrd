```yaml
---
id: TASK-001-R1
kind: remediation
status: ready
spec: SPEC-platform-console
spec_revision: 4
original_task: TASK-001
review: task-001-01
repository: /Users/stevenforrester/Documents/GitHub/wyrd
branch: spike/platform-console
inventory_commit: 72a548213f7b9a7476c654f0959038dda77a04fe
original_base: 8b9714377d452a0429e68c11a2522d76be153441
reviewed_candidate: 4c3a7b885eedbb900c90d784e05ee2c71451c944
requirements:
  - RT-1
  - RT-2
  - RT-3
  - STORE-2
  - DATA-1
  - READ-1
  - READ-2
  - READ-3
  - PERF-1
  - PERF-2
  - AC-1
  - AC-P
  - AC-I
findings:
  - FIND-001-1
  - FIND-001-2
  - FIND-001-3
  - FIND-001-4
  - FIND-001-5
  - FIND-001-6
  - FIND-001-7
  - FIND-001-8
  - FIND-001-9
  - FIND-001-10
  - FIND-001-11
---
```

# Close the transport cutover and ingress verification gaps

A caller must be able to select a workspace, authenticate, append and query through either supported HTTPS deployment, and recover from renewable credential failures without reaching the wrong workspace or introducing unnecessary synchronous dependencies.

Complete the bounded corrections below against the reviewed candidate. Preserve the original TASK-001 acceptance evidence wherever its implementation, dependencies and observations remain valid.

## Inputs

Read the original task, its revision 4 specification, `acceptance.md`, the governing architecture and `review/task-001-01/verdict.md`.

Use `4c3a7b885eedbb900c90d784e05ee2c71451c944` as the remediation baseline. Retain the original cumulative range and the independent pre-cutover inventory.

Follow `$wyrd-implement` for this complete remediation task. Keep the reviewed commit immutable.

## 1. Close remaining raw Rust SDK callers

**Finding:** FIND-001-1  
**Requirements:** RT-2, STORE-2, AC-1.

The Rust SDK integration fixtures use raw HTTP in places where the SDK journey needs direct response inspection. These calls bypass the tenant-aware shared transport.

Inspect the following owners and their sibling raw requests.

| File under `sdks/wyrd-sdk-rust/tests/integration/` | Starting location |
|---|---|
| `action_timeline.rs` | 470–498 |
| `verify_in_real_time.rs` | 309–338, 632, 1470, 1645, 2445 |
| `support/mod.rs` | 350–371 |
| `verifier_orchestration.rs` | 50–72 |
| `rum.rs` | 86–112, 1698 |
| `gateway_jev.rs` | 901, 1902 |
| `scheduled_drift_alerts_operator.rs` | 500 |
| `verifier_building_blocks.rs` | 3232 |
| `signed_in_development.rs` | 79 |

Use the existing fixture’s selected tenant when constructing raw product requests. Reuse an existing fixture URL owner where available. Preserve raw requests where they are necessary to inspect protocol status, headers or response bodies.

For signed-in development, use the supported access-token header and establish a successful fresh-token control before asserting expiry.

Preserve deliberately retired paths, external protocols, public health requests, fixed GitHub callbacks and negative tenant controls.

### Closure observations

- A valid tenant can list the expected Bifrost tables and reach the intended timeline operation.
- Another tenant remains unable to read the timeline.
- Direct verification successfully reaches the mounted handler and retains the expected trace attribution.
- Binding, execution, enqueue, RUM and affected sibling requests reach their intended handlers.
- A fresh credential succeeds at the same operation where the expired credential is refused.
- No compatibility route is introduced.

Run focused affected `wyrd-ai --test integration` journeys, including:

```text
action_timeline::another_tenant_cannot_read_the_timeline
verify_in_real_time::judge_call_without_a_run_joins_the_callers_trace_attributed_to_the_card
```

Use the repository-managed PostgreSQL lifecycle and journey profile. Confirm exact selectors and required fixture setup from source. Record the remaining affected journey names and results.

## 2. Apply private caching at the protected response boundary

**Finding:** FIND-001-2  
**Requirements:** RT-1, READ-2.

`wyrd-server/src/http/router.rs` currently applies private response handling inside selected router groups. This leaves private platform responses and early protected edge replies uncovered.

Reuse the existing private-response policy at the boundary that observes those responses. Preserve existing explicit stronger cache instructions, status codes, response bodies and public routes.

Do not duplicate cache policy in individual platform handlers.

### Closure observations

Extend the existing private response journey or the closest platform journey to establish all of the following.

1. An authenticated operator reads the actual tenant directory successfully and receives `Cache-Control: no-store`.
2. A refused platform request retains its expected problem response and receives `no-store`.
3. An early protected refusal receives `no-store` without reaching a product handler.
4. Existing inventory, analytical and download response behavior remains intact.
5. Public resources retain their intended cache policy.

Retain `pg_router_smoke::console_private_responses` and `pg_router_smoke::console_resource_miss`.

## 3. Enforce explicit workspace selection during native ingest

**Finding:** FIND-001-3  
**Requirements:** RT-2, READ-2, AC-1.

A bearer for tenant A combined with an explicit selection of B can currently reach native append using a previously resolved `TableConfig` from A. This bypasses HTTP describe and its route check.

Start with `wyrd-client/src/config.rs`, `client.rs`, `bifrost/facade.rs`, `bifrost/table.rs`, `bifrost/grpc.rs` and the existing server gRPC authentication and admission owners.

Carry the explicit selection through the existing native admission path where needed. Compare it with verified authority before accepting data. The selection cannot grant or widen authority.

Keep tenant validation shared at the existing authority owner. Preserve native service names, known-selector zero discovery, existing audience checks and append durability.

Do not resolve this by forcing an HTTP describe for every append, decoding JWTs in the client or rejecting valid explicit bearer selections.

### Closure observations

Use a real server, repository PostgreSQL and a table configuration resolved before constructing the conflicting client.

| Credential | Selected tenant | Expected observation |
|---|---|---|
| A | A | Append acknowledged and exact submitted rows returned |
| A | B | Refused before data acceptance, with no submitted rows retained |
| A | No explicit selector | Existing supported native behavior preserved |

Use the same resolved table configuration for matching and conflicting cases. Establish that the test does not obtain its refusal from an intermediate HTTP describe.

Observe the native path directly. Confirm no discovery request for an explicit selector and no alternate endpoint probe.

Recheck ordinary HTTP tenant mismatch behavior.

## 4. Keep machine token, route and recovery together

**Finding:** FIND-001-4  
**Requirements:** RT-2, AC-1, agreed SDK tenant discovery and the existing machine credential recovery contract.

The machine disk cache currently drops the verified tenant route, and discovery can return a terminal 401 before the existing reactive machine exchange runs.

Use `wyrd-client/src/auth.rs`, `credentials_file.rs` and the existing transport recovery owner.

Persist the verified route with the cached machine token and expiry through the existing atomic credential update. Reuse it only for the same issuing origin and credential.

When an existing incomplete entry lacks a route, preserve the ability to recover through the supported identity and machine exchange paths.

A refused renewable machine credential may perform one coordinated reactive re-exchange. Publish the replacement token and verified route together. A rejected replacement must fail without issuing the product operation.

Preserve the existing in-flight sharing and retry rules. Discard stale results following identity or origin replacement. A bare nonrenewable bearer cannot trigger machine exchange.

Do not introduce a parallel routing cache, new credential authority or machine refresh tokens.

### Closure observations

Extend `disk_cache_writes_token_beside_its_api_key` and the existing transport recovery tests where appropriate.

1. Exchange a machine key, persist the grant, reopen a fresh client and observe the scoped product operation as its first request. No discovery occurs.
2. Change the credential or issuing origin. The previous route is not inherited.
3. Restore an incomplete prior cache entry containing a locally fresh bearer refused by the server. With the underlying key still valid, concurrent callers cause one successful re-exchange and receive the intended product result.
4. Refuse the replacement exchange. No product operation runs, and the failure is observable.
5. A bare bearer receiving a 401 does not attempt machine exchange.
6. A discovery failure unrelated to credential refusal does not trigger an unnecessary exchange.
7. Existing human saved-login renewal, typed tenant validation and failed-discovery sharing remain green.

## 5. Remove unrelated cold directory waits

**Finding:** FIND-001-5  
**Requirements:** PERF-2, DATA-1, AC-P.

The shared authorization owner currently resolves a route after a cold tenant grant load for callers that have no tenant route to validate.

Retain route state with `wyrd-auth/src/authority.rs::AuthorityCache` and reuse the existing coalescing mechanism. Separate obtaining authorization from requiring its route binding.

Resolve the route for actual consumers, including scoped HTTP, explicit native selection where necessary, tenant grants and renewals, and local URL issuers.

Retain the operator-only directory capability. Preserve the existing single-statement grant load, verified tenant authority, precommit redemption ordering and warm memory lookup.

Unselected provider gateway calls and native ingest must not wait on a directory query merely because the tenant authority was cold.

Do not introduce a migration, duplicated credential cache or additional warm dependency.

### Closure observations

Use `StatementCapture` and independently identifiable SQL controls with fresh authority state.

| Operation | Required observation |
|---|---|
| Cold gateway bearer call without a tenant route | Existing authorization work remains visible. Zero route-directory statements |
| Cold native ingest without explicit selection | Existing authorization and append coordination remain visible. Zero route-directory statements |
| Concurrent first scoped product requests | Required binding resolves through shared work |
| Subsequent warm scoped requests | Zero routing SQL |
| Bare-token discovery | One directory statement beyond separately measured authentication, zero Oracle submissions |
| Cold grant or renewal requiring a route | Route resolved before single-use state commits |
| Directory lookup failure | Route-dependent operation fails closed without consuming the relevant credential |

Retain the existing one-row and fifty-row controls, indexed EXPLAIN observation, warm direct verification and warm Oracle result assertions.

Record every moved or added PostgreSQL, Scribe, object-storage and Vault wait with its approved basis.

## 6. Correct the published OIDC administrator workflow

**Finding:** FIND-001-6  
**Requirements:** RT-2 and the original documentation assignment.

Correct the four cookie-free commands in `docs/src/content/docs/operate/add-people.mdx` currently using `Authorization: Bearer $TOKEN`.

Use the existing supported product header.

```bash
-H "X-Wyrd-Access-Token: Bearer $TOKEN"
```

Regenerate affected documentation projections through their owning generators. Do not hand-edit `docs/public/llms-full.txt`.

Preserve server-side authentication behavior.

### Closure observations

Using the CLI-issued token and the published commands against a real configured tenant:

- Retrieve the expected callback URL.
- Stage the candidate configuration.
- Complete the documented test and activation operations.
- Preserve refusal when only the unsupported header is supplied.
- Confirm the regenerated machine-readable documentation carries the corrected commands.

Run the applicable documentation and code-generation checks.

## 7. Prove the gateway application transport

**Finding:** FIND-001-7  
**Requirements:** RT-3, AC-1, agreed gateway deployment and streaming guarantees.

Extend `scripts/server/test-sdk-transport.py` or reuse an equivalent real gateway fixture.

The existing gateway test establishes ALPN and health-level upstream trust. Keep those controls. Add an actual authenticated application journey through the public gateway.

Configure the fixture so the SDK uses the public HTTPS URL and credentials without an endpoint override that bypasses the gateway.

Use a gateway upstream capable of forwarding native gRPC to the real server. Preserve authenticated encrypted backend transport for the networked case and the existing loopback-only exception.

### Closure observations

1. Verify public h2 negotiation.
2. Complete actual authenticated SDK append through the gateway and compare the returned rows with independent submitted values.
3. Observe successful native gRPC completion and terminal trailers through the proxy.
4. Park a real query after progressive delivery begins. Observe the first chunk before completion.
5. Disconnect the public client and observe release of the backend query and its reserved memory.
6. Compare release with a fully drained control.
7. Retain the trusted encrypted upstream success, untrusted upstream refusal and same-host loopback controls.

Reuse the direct stream observation from `pg_router_smoke::public_stream_disconnect_releases_its_query` where the fixture permits.

Record the gateway configuration, selected public destination, actual operations and results.

Production changes are required only if the new proof exposes a defect.

## 8. Prove caller success while recording remains delayed

**Finding:** FIND-001-8  
**Requirements:** PERF-2, DATA-1 and AC-P.

The existing warm-path and WAL-breaker evidence remains valid for its measured properties. Add or identify equivalent focused proof that recording delivery cannot hold the caller open.

Use the existing Scribe staging and test controls. Inspect `wyrd-testing/tests/bifrost/server/query.rs` around line 774 and the current direct verification and Oracle journeys before introducing additional machinery.

### Closure observations

- Establish a positive control showing the intended recording delivery is held.
- Complete scoped direct verification and obtain the expected verdict before releasing recording.
- Complete the applicable scoped Oracle operation and observe its correct result while the corresponding recording work remains pending.
- Release delivery and verify expected eventual settlement or retained evidence.
- Preserve existing append acknowledgement, authorization, admission and durability requirements.
- Retain zero warm execution SQL and zero warm Oracle catalog SQL.

A recording operation that failed immediately, or a readback performed only after caller completion, cannot independently establish the pending-delivery requirement.

Equivalent proof must preserve the affected request boundary and observable ordering.

## 9. Establish current publication download behavior

**Finding:** FIND-001-9  
**Requirements:** RT-1, RT-2 and READ-2.

Run the existing focused journey:

```text
pg_verification_routes::local_publication_downloads_redeem_under_verifier_read
```

Capture the actual failure location and relevant trace. Separate the changed URL construction and successful redemption assertions from the later permission assertions.

Inspect `components/verification/service/inspection.rs:978–990,1250–1276` alongside `pg_verification_routes.rs:3104–3185`.

### Closure observations

- The authorized report plan contains the intended scoped tenant URL.
- The authorized nested directory file uses the intended tenant route.
- Each successful redemption returns the exact independently expected bytes.
- Existing refusal assertions remain intact.
- If the current failure occurs exclusively at the separately assigned permission split, record the focused evidence proving the preceding transport assertions.
- If a routing regression is observed, correct it at the shared URL or redemption owner and rerun the affected journey.

A separate passing focused journey is acceptable when it exercises the same production publication path and preserves those assertions.

Do not change the permission vocabulary or implement TASK-002 or TASK-004 authorization decisions as part of this evidence correction.

## 10. Exercise discovery with a restricted Bifrost bearer

**Finding:** FIND-001-10  
**Requirements:** RT-2 and TASK-001 implementation path §2.

Reuse the delegated credential setup in `wyrd-testing/tests/bifrost/server/query.rs:1373–1433` or an equivalent existing real fixture.

Start a fresh shared client with only the restricted issued bearer. Do not retain the exchange response’s known tenant or provide an explicit scoped URL.

### Closure observations

1. The first operation issues exactly one authenticated `GET /auth/tenant`.
2. The response contains the exact expected `tenant` field and `no-store`.
3. The caller reaches the permitted Bifrost operation and receives the independently expected result.
4. Repeated use does not repeat discovery.
5. A non-Bifrost product operation remains refused.
6. No authority is added by discovery and no token internals are decoded.

Reuse the existing authenticated discovery measurement owner for shared budget properties. Avoid duplicating the complete one-row and fifty-row machinery when the restricted journey exercises the same implementation.

## 11. Complete applicable verification evidence

**Finding:** FIND-001-11  
**Requirements:** `acceptance.md:358`, applicable nested repository instructions and equivalent verification rules.

Supply results for the missing applicable checks on the corrected candidate.

```bash
mise run lints
mise run check:deps
mise run check:tenant-isolation

mise run py:format:check
mise run py:lints
mise run py:typecheck

mise run ts:format:check
mise run ts:lints
mise run ts:typecheck
mise run ts:napi:check

mise run test:examples
```

A documented equivalent is acceptable when it preserves the actual checks and execution boundaries under `changes/implementation-execution.md`.

Selected-crate Clippy alone does not establish the workspace feature and shipped-binary guarantees. Compiling examples alone does not establish their runtime behavior.

Repeat affected previously passing checks after their dependencies or source change.

```bash
mise run fmt:check
mise run ui:check
mise run codegen:check
mise run docs:check
mise run check:examples
mise exec -- git diff --check
```

Rebuild SDK bindings affected by shared client changes before exercising their journeys.

Record exact focused test selectors, environment-owning wrappers, results, tested revision and remaining limitations. Use the existing focused TASK-001 commands for the grant, routing, identity, performance, CLI, MCP and SDK journeys.

Run the narrowest affected journeys. Reserve integrated change-review aggregates for their assigned stage.

No benchmark is requested.

## Preserved behavior and non-goals

Preserve all passing TASK-001 properties whose dependencies remain unchanged, including:

- The fixed pre-cutover inventory and absence of compatibility mounts.
- Typed tenant grants, platform omission and rollback before single-use commitment.
- Endpoint precedence, HTTPS derivation and refusal without alternate-port probing.
- Shared pending discovery, failure discard and identity replacement.
- Existing audience separation and operator-only directory access.
- Native TLS rotation, public origin, peer mTLS and graceful shutdown.
- Existing append durability, warm verification and Oracle guarantees.
- Current browser-host compatibility until its assigned replacement.

Do not add migrations, introduce another durable routing authority, broaden credentials, change protocol service names, implement the future SPA, replace deployment images or redesign the later permission model.

## Completion and handoff

Return one immutable remediation candidate containing the bounded corrections and their evidence.

Record:

- The new candidate commit and its relationship to `4c3a7b885eedbb900c90d784e05ee2c71451c944`.
- Each finding ID with its changed owner, exercised consumer and closure observation.
- Exact focused commands and results.
- Updated wait accounting and applicable gate outcomes.
- Any remaining failure with its observed assertion and authority assignment.

The next independent remediation review must inspect the correction range against `4c3a7b885eedbb900c90d784e05ee2c71451c944`, retaining the complete original cumulative range for context.

Require independent closure of all eleven findings before TASK-001 passes.
