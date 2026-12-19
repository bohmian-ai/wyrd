---
id: TASK-001
kind: implementation
status: ready
spec: SPEC-platform-console
spec_revision: 4
requirements: [RT-1, RT-2, RT-3, STORE-2, AC-1, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: []
---

# Connect to one Rust server

Begin with the existing API server, shared client, tenant directory and supported headless callers. Deliver [runtime and deployment](../design/ui-architecture.md#agreed-production-runtime) through the transport and HTTP serving boundary. The first acceptance path is a real SDK connecting with one URL. Browser application boot belongs to 003 and final image replacement to 011.

Follow the [task handoff](../acceptance.md#before-starting-a-task) and
[approved requirements](../spec.md). Use the [study assignments](../design/delivery-sequence.md#study-coverage)
and [command key](../acceptance.md#command-key). Record proof in each journey.

## Implementation path

1. **Bind routing to verified identity.** Extend the tenant response in
   `wyrd-spec/src/auth/token.rs` with the wire field `tenant` matching
   `BrowserSessionView.tenant`. The existing `TokenResponse` also serves
   `components/platform/routes.rs`. Use `Option<TenantSlug>` omitted when
   absent, require it for tenant grants and renewals and omit it for
   platform responses. Test both shapes. Trace `wyrd-auth/src/issuance.rs` through
   `into_response`, `into_exchange_response` and `components/auth/routes.rs`.
   Preserve platform token shapes and audiences. Resolve the slug from the
   verified tenant ID using `WyrdPostgres::tenant_directory_entry`. Keep that
   binding with the existing tenant authority in `wyrd-auth/src/authority.rs`,
   using its existing invalidation and shared cold load. Preserve the
   single-statement tenant grant load and operator-only directory access.
   Reuse an already resolved binding on renewal. Never read platform tables
   through a tenant connection. Never grant access
   from a cached name. No per-product directory query, JWT decoding in clients,
   separate routing cache, SQL migration or extra warm verification wait.
   Measure cold authentication work separately. Before dispatch compare the
   validated path key with the verified tenant binding, including downloads.
   Missing or conflicting authority fails closed before product work.
2. **Resolve the client route once.** Use a bearer-only `GET /auth/tenant`
   returning only `{ "tenant": "<slug>" }` with no-store. Register beside
   `/auth/token` outside the product mount. Verify both human and Service
   tokens within their existing audience, including restricted Bifrost
   callers. This operation grants no broader API access. Use the existing
   directory read once beyond authentication. Require the exact field in the
   grant, refresh and discovery tests instead of scanning arbitrary values.
   Machine credentials re-exchange and never receive a CLI refresh token.
   Extend the existing shared credential resolution in `wyrd-client/src/auth.rs`
   and `saved_login.rs`. Publish token and route together, reuse
   `SavedLogin.tenant_key`, share pending discovery across clones, discard
   failed work and prevent late completion from overwriting a new identity.
   Discovery itself must bypass product URL construction.
3. **Switch the complete HTTP surface.** In `http/router.rs` nest tenant
   and Bifrost product groups under the scoped mount, retaining their distinct
   authentication layers. Update `browser_session_paths` and served OpenAPI
   from the same registration. Check path extractors after adding a parent
   parameter, including composite IDs. Keep webhook, OTLP, inference, MCP,
   platform, health and auth routes outside. Preserve the protected miss.
   In `HttpTransport` share construction across JSON, Arrow, raw, download,
   stream and replay calls. Never rewrite signed external URLs, gRPC service
   names or protocol paths. Update the current browser host's
   `app/lib/server/{auth/browser-sessions,http,upstream}.ts` and direct
   URLs, fixtures and examples. Keep existing human and headless flows
   usable. Task 002 owns multi-cookie selection and key retirement.
4. **Serve the transports.** Follow [deployment modes](../design/ui-architecture.md#agreed-tls-deployment-options)
   and [origin rules](../design/ui-architecture.md#agreed-public-browser-origin).
   In `WyrdServer::bind` and `BoundServer::run` retain local 8080/50051 and
   private gateway upstreams. Native TLS uses the HTTP bind for the single
   public listener. Use `WYRD_PUBLIC_URL` for origin only, never to infer bind addresses or
   TLS termination. Use `WYRD_SERVER_BIND` for the listener and a separate
   `WYRD_SERVER_TLS_DIR` containing `tls.crt` and `tls.key` for native TLS.
   Load mounted PEM chain and key together at startup,
   fail startup on invalid configuration and keep peer credentials separate.
   Negotiate h2 and HTTP/1.1, route native HTTP/2 gRPC by content type to
   the existing Tonic service, all ordinary HTTP to Axum. Preserve target
   selection, connection info, backpressure, cancellation and shared drain.
   Do not expose a second plaintext listener in native mode. Check the
   authenticated gateway uplink at deployment, including the loopback-only
   exception. Use one validated public origin for callbacks, metadata,
   redirects and mutation checks even while the old UI is a caller.

## Acceptance in delivery order

### 1. Connect from one URL (RT-2/3)

Start at `crates/shared/wyrd-client/src/{config.rs,transport/config.rs,global_config.rs}`, `ClientConfig::from_environment` and `grpc_endpoint_for`. Use `crates/wyrd-spec/src/auth/token.rs::TokenResponse` on issue and refresh, then `transport/{credential,http,grpc}.rs`. Carry the resolved slug through transport construction. Known slug costs zero discovery. Race two requests with only a human or service bearer and observe one authenticated lookup, one directory statement and no Oracle work. Change origin or credentials, try conflicting slug and check the next destination. Exercise constructor, saved, environment and derived precedence with no probe. Use C1 in `config.rs`, including `grpc_endpoint_derives_from_server_url_unless_overridden`.

A custom HTTPS port currently becomes 50051. C1 checks HTTPS with and without a trailing slash. Keep both assertions, local defaults and override order. In R use the same human and Service tokens at the selected, conflicting and retired directory paths. A 404 everywhere must fail the selected subject check. In `http/{router,openapi}.rs` move the tenant product mount as a unit, inventory all callers in `mcp`, CLI, SDKs, examples and docs. Compare served paths, old-route refusal and real SDK append/query on local HTTP and HTTPS. Keep bootstrap, platform, OTLP and provider protocols separate. Exercise both retained MCP tools and discovery.

Retain E’s `pg_openapi_contract.rs:234` proof of served route inventory.

Exercise the actual shared client through the public listener. In `pg_principal_roles::console_tenant_directory_cutover` the fixture already knows the slug. Preserve that route control but start discovery with the token alone. Capture first destinations and responses for both audiences and failed discovery. No guessed slug or fallback. Use a scoped Oracle submission observation here and reuse it in 002 and 004. Count submissions before execution, including cancelled attempts. Confirm a known analytical request registers, then demonstrate missing and extra submissions fail the comparison. Separate authentication from StatementCapture for the single directory statement, one extra HTTP wave and zero submissions at 1 and 50 populated records. Verify the seeded indexed lookup with EXPLAIN. Known slugs add zero discovery work.

Keep the revised Python and TypeScript expectations. Clear fixture overrides
before derivation. For all three SDKs compare appended and returned rows over
local HTTP and trusted HTTPS. Isolate HTTPS cases or observe individual
requests. Confirm successful token exchange before measuring gRPC. Exercise
a distinct explicit endpoint, then refuse it and assert no alternate dial.

Check the typed machine grant and human renewal, then reopen a saved human login
in a fresh client. Each known workspace must reach the correct product
operation on its first request without discovery.

Run `console_bearer_discovery` with human and Service credentials at
1 and 50 directory entries. Observe one shared discovery for three concurrent
reads. Compare the three successful inventory requests with the warm
authenticated miss. Every warm route check adds **zero SQL** and zero
Bifrost submissions. Run `console_directory_controls` independently at
both sizes. It checks one grouped Card count and one recent Card page on
the current mount. Adding a directory statement or removing handler events
must fail the comparison. Only the scoped client journeys prove the cutover.

For PERF-2 reuse `pg_verification_routes::direct_execution_judges_inline_without_enqueueing`
and the query in `pg_principal_roles::console_transport_controls`. After
warming the same target and table with the listener connected, capture the
next scoped request through completion. Keep the verdict and returned row
assertions. Measure authentication separately, include route selection and
exclude fixture setup and post-response audit readback. Require zero added
routing statements, zero PostgreSQL statements in warm direct execution
and zero catalog statements in warm Oracle. Confirm the query submitted
once. The inventory control alone cannot prove these limits.

### 2. Cut over tenant callers together (RT-2)

Mount tenant product routes under `/v1/tenants/{tenantKey}` in `http/router.rs::build_router`. Update the existing UI server callers as well as all headless consumers in the same change. Compare the generated inventory with live requests for permitted, denied and mismatched tenants. Keep bootstrap, platform and external protocols outside that prefix. The access catalog introduced in 002 uses the exact ADM-1 path. Require grant and refresh to return the resolved slug. Check constructor, file, environment, then derivation. HTTPS preserves authority, removes path, query and fragment and defaults to 443. HTTP uses 50051. No alternate-port retry or compatibility mount.

Compare method and path pairs against the pre-cutover inventory from
`72a548213`, applying only the approved mount change. Dropping an operation
from both the served document and router must fail. Keep the scoped
OpenAPI and startup checks. Check the actual served inventory and exercise the mounted operation with the right and wrong tenant. Prove retired requests cannot reach the product handler. The unscoped API miss alone cannot prove this.

### 3. Reach the correct handler through ingress (RT-1/3)

Follow `app/server.rs` into `app/serve.rs`, `config.rs`, HTTP middleware and `grpc/`. Exercise the real listeners with the existing `pg_grpc_smoke.rs` and `pg_grpc_ingest_smoke.rs` fixtures. A loopback peer RPC alone cannot prove public ingress. Apply `WYRD_PUBLIC_URL` with the local default, exact Origin and trusted ingress rules. Exercise direct TLS after certificate rotation and restart, gateway HTTP/2, authenticated encrypted upstream and the sole same-host loopback exception. Preserve peer mTLS. Check redirect destinations, spoofed forwarding, interrupted streams, disconnect and graceful shutdown through real requests.

In `pg_router_smoke.rs` exercise resource misses, protected APIs, callbacks, downloads and streams. Preserve their actual status, body and cache policy without an HTML fallback. Use a valid request on each path as a control. Asset success and anonymous HTML require the real Vite build in 003. Observe a public stream deliver before completion. Disconnect and verify
owner cleanup against a fully drained control. Synthetic streams and database
listener shutdown cannot prove this. Check trusted and untrusted upstreams
and deployed off-host encryption separately. Document installation and client precedence.

## Completion

Local and HTTPS clients append and query with the resolved workspace, explicit overrides work, and retired routes fail. Hand the mounted server, tenant-aware clients and ingress policy to 002. No browser page or future artifact is required to prove transport.

## Acceptance baseline · review 03

The following two reviews are historical. Use the latest affected selectors
during implementation. C1 now combines the Rust derivation cases. The peer
mTLS selector passed in [review 04](../review/acceptance-04/verdict.md).

The starting tree is `6e50646c57e3845404eabefc0ffb3446842bf19c`. The eight-file test delta ends at `71fd2b580344314423e2317fdd16ed31834a6d32`. Its binary diff SHA-256 is `5410b262edaea01eee60b03a792dc2348bc3959c5178cbee6ea44ed5c1c6bc5d`. These are test-first results against unchanged product code. No implementation is released.

| Journey | Assertions and observed result |
| --- | --- |
| Resolve the server address | [C1](../acceptance.md#command-key) ran five Rust cases. Three passed. Both HTTPS cases, Python `test_client.py:43,61` and TypeScript `wyrd-client.test.ts:34` caught port 50051. These checks inspect resolved addresses. |
| Discover the workspace | In server integration `pg_principal_roles.rs:2171,2319,2350`, concurrent, exchanged and invalid credentials reached the old inventory path. The SQL count, second directory size and plan assertions are downstream of that failure. At 2268 the control observed 0 submissions, 1 drained query over an empty results table, 2 dropped responses and 0 after reset. |
| Use the mounted route | At `pg_principal_roles.rs:2039` human and service requests returned 404 on the intended mount and 200 on the retired one. At `pg_openapi_contract.rs:292` the served document lacked tenant Cards. Startup script line 106 passed Bash syntax checking only. |
| Sign in and renew | With Keycloak and Dex, `identity_e2e.rs:2302` found no slug in the grant after successful renewal. The separate revocation journey stopped at the first scoped Card write with 404. |
| Reach the public listener | In `pg_router_smoke.rs:2663` forwarded host changed the issuer. At 2535 the missing chunk returned 401 instead of 404. Neither result proves the deployed TLS paths. |

From the repository root run C1 and the following focused selections. The Python extension was rebuilt with `mise run py:setup`.

```bash
(cd sdks/wyrd-sdk-python && mise exec -- .venv/bin/python -m pytest tests/unit/client/test_client.py -k 'grpc_url or wyrd_server_url' -q)
(cd sdks/wyrd-sdk-ts/wyrd && mise exec -- ../node_modules/.bin/vitest run tests/unit/wyrd-client.test.ts -t 'grpc endpoint')
mise exec -- bash -n scripts/server/test-startup-prod.sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all --no-fail-fast -E "test(=pg_principal_roles::console_bearer_discovery) | test(=pg_principal_roles::console_tenant_directory_cutover) | test(=pg_openapi_contract::the_served_document_describes_the_composed_surface) | test(=pg_principal_roles::console_transport_controls) | test(=pg_principal_roles::console_machine_grant) | test(=pg_principal_roles::console_rejects_undiscoverable_bearer) | test(=pg_router_smoke::console_public_origin) | test(=pg_router_smoke::console_resource_miss)"'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && scripts/identity/with-identity-providers.sh -- env WYRD_KEYCLOAK_ISSUER=http://localhost:8180/realms/wyrd-test WYRD_DEX_ISSUER=http://localhost:5556 cargo nextest run --locked -p wyrd-server --test integration --run-ignored=only -E "test(=identity_e2e::console_grant_and_refresh_workspace) | test(=identity_e2e::revoking_a_human_kills_the_session_refresh_authority)"'
```

## Acceptance correction · review 04

Start tree `c7eb4709c16d37b21534832db5cba1af296076b8` includes review 03. Test tree `5b12b79df66567bb3e5007720e6536ff386f3342` has binary delta SHA-256 `05ef405de5fc269cfcb93ec6436ef32972620c704a73f79e82ed431be66c782e`. Of the twelve files, the only edit under a runtime source directory is inside the existing Rust config test module.

### 1. Address and discovery evidence

- `scripts/server/test-sdk-transport.py` isolates each client process and its config home. The fixture supplies a real server, API key and observed TCP listeners. Python compares 73, TypeScript `tests/integration/transport.mjs` compares 91, and Rust reuses `startup_image_journey::kind_seed` for 1 through 4. Local HTTP passed all nine cases. Each client used 50051, then the distinct override, then failed against the refused override with no attempts on the other observed listener. The negative subprocess must fail and the designated listener must have observed activity.
- `pg_principal_roles.rs` tests the known selector, an invalid credential, a credential replacement with a different randomly named workspace, separate origins, and concurrent reads blocked on a real identity response. Current clients either reject the known key or issue an unscoped inventory call first. The grant fixture returns no workspace through the typed token response (`identity_e2e.rs:2317`). The ability to route an actual grant and renewal remains unverified.
- The two independent measurement controls passed. `console_directory_controls` rejected absent work and a second unrelated SQL statement at both sizes. Its 5,000-row seeded plan matched the indexed tenant UUID. `console_transport_controls` measured 0, 1, 2, 0 submissions. The client's own lookup budget and plan remain unreached. Do not substitute these controls for the client measurement.

### 2. Route evidence

The server selection below ran 22 tests. Five passed, including the two controls, peer authorization, trusted client address admission and served unauthenticated security. Seventeen failed. OpenAPI and matched route checks found the missing mounts. Authenticated old Cards and principals still succeed. Tenant analytics, scoped inventory, private query and real input download returned 404. Refusals lacked no-store. The three failing browser-session tests out of eleven include a captured unscoped Cards URL. The CLI Card lifecycle, MCP discovery and MCP enqueue with both execution and Bifrost readback passed. MCP upload completion returned 404 on the new path.

At candidate review inspect the served contract alongside the generated error catalog and the documentation in `docs/src/content/docs/{api/errors.md,reference/mcp-tools.md,operate/add-people.mdx}`. Check named operations against the actual served paths and remove old URL guidance at source. Run `mise run codegen:check`, `mise run docs:check` and `mise run check:examples` on the candidate. Those gates alone cannot detect a URL shown in prose. No generated files were refreshed in acceptance authoring.

### 3. Deployment evidence

Configured-origin recovery returned 403 for the configured origin and 200 with a cookie for the spoofed one. Keycloak and Dex ran four cases. Device login reached the typed grant assertion, revocation stopped at the scoped write, and browser callback journeys caught missing private cache protection. Cancellation, stalled connection shutdown and shared shutdown with outstanding acknowledgements all passed in the server journey binary.

The HTTPS variant uses OpenSSL and Caddy (tested with 2.11.4 on PATH) bound to loopback. It negotiated h2, confirmed the real health body directly and via a trusted encrypted upstream, and observed 502 via the untrusted upstream. The SDKs failed at HTTPS token exchange before a gRPC attempt. No successful HTTPS write, off-host plaintext policy enforcement or native certificate replacement has been demonstrated. Never disable certificate verification to pass the case. Against an isolated native deployment with its trusted public `WYRD_SERVER_URL` and fixture `WYRD_API_KEY`, run the same Python script with `before <temporary-leaf-path>`, rotate the externally managed certificate and restart, then run `after <temporary-leaf-path>`. The script compares peer certificates and runs all three SDK processes without gRPC overrides. An unchanged certificate must fail. Native serving is absent from the starting source.

### Focused reproduction

Run the commands separately. A red selection must not prevent the remaining controls from running. The Python and Node clients require the repository's test builds. The HTTPS selection needs Caddy and OpenSSL on PATH. The gateway selection checks TLS health only. Complete the HTTPS SDK cases in journey 1.

```bash
mise exec -- cargo nextest run --locked -p wyrd-client --lib -E 'test(=config::tests::tenant_selector_is_refused_beside_a_self_naming_credential)'
(cd sdks/wyrd-sdk-python && mise exec -- .venv/bin/python -m pytest tests/unit/client/test_client.py -k 'tenant or explicit_workspace' -q)
(cd crates/wyrd/wyrd-server/wyrd-ui && mise exec -- node_modules/.bin/vitest run app/lib/server/auth/browser-sessions.test.ts)
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && sdks/wyrd-sdk-python/.venv/bin/python scripts/server/test-sdk-transport.py'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && sdks/wyrd-sdk-python/.venv/bin/python scripts/server/test-sdk-transport.py gateway'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all --no-fail-fast -E "test(=pg_principal_roles::console_bearer_discovery) | \
    test(=pg_principal_roles::console_tenant_directory_cutover) | \
    test(=pg_openapi_contract::the_served_document_describes_the_composed_surface) | \
    test(=pg_principal_roles::console_transport_controls) | \
    test(=pg_principal_roles::console_directory_controls) | \
    test(=pg_principal_roles::console_known_workspace) | \
    test(=pg_principal_roles::console_changed_workspace) | \
    test(=pg_openapi_contract::console_live_route_inventory) | \
    test(=platform_admin_e2e::signup::admission_keys_the_trusted_source) | \
    test(=pg_openapi_contract::every_authenticated_path_declares_the_one_wyrd_scheme) | \
    test(=pg_openapi_contract::unauthenticated_requests_match_each_operation_declared_security) | \
    test(=pg_analytics::reopening_resolves_the_query_an_asset_runs_in_one_read) | \
    test(=pg_analytics::home_points_each_user_at_an_ordinary_dashboard_of_their_own) | \
    test(=pg_analytics::revision_and_reference_pages_hold_exactly_what_the_viewer_reads) | \
    test(=pg_analytics::saved_assets_persist_as_pinned_immutable_revisions) | \
    test(=pg_principal_roles::console_machine_grant) | \
    test(=pg_principal_roles::console_rejects_undiscoverable_bearer) | \
    test(=pg_router_smoke::console_public_origin) | \
    test(=pg_router_smoke::console_private_responses) | \
    test(=pg_verification_routes::input_file_downloads_enforce_parent_authority_and_return_exact_bytes) | \
    test(=pg_grpc_ingest_smoke::scribe_tail_listing_trusts_the_peer_and_scopes_to_the_table) | \
    test(=pg_router_smoke::console_resource_miss)"'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && WYRD_PUBLIC_URL=https://console.example.test:8443 cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all --no-fail-fast -E "test(=pg_router_smoke::console_configured_origin)"'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && scripts/identity/with-identity-providers.sh -- env WYRD_PUBLIC_URL=http://test-tenant-1.wyrd.test WYRD_KEYCLOAK_ISSUER=http://localhost:8180/realms/wyrd-test WYRD_DEX_ISSUER=http://localhost:5556 cargo nextest run --locked -p wyrd-server --test integration --test-threads=1 --no-fail-fast --run-ignored=only -E "test(=identity_e2e::console_grant_and_refresh_workspace) | \
    test(=identity_e2e::tenant_callback_refusal_journey) | \
    test(=identity_e2e::tenant_human_login_journey) | \
    test(=identity_e2e::revoking_a_human_kills_the_session_refresh_authority)"'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all --no-fail-fast --test-threads=1 -E "test(=verification_runtime::shared_shutdown_drains_producers_workers_and_acknowledgements)"'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-cli --test cli --run-ignored=all -E "test(=card_lifecycle::pg_tests::card_lifecycle_cli_journey)"'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all --no-fail-fast -E "test(=discovery::pg_tests::agent_discovers_and_reads_every_operation_on_demand) | \
    test(=verification::pg_tests::an_agent_enqueues_a_verifier_and_reads_its_result) | \
    test(=verification::pg_tests::stored_evidence_readback_uses_canonical_records)"'
```

## Implementation evidence · Rust core (parts 1–3)

Uncommitted working tree on `spike/platform-console`. Scope: `wyrd-spec`, `wyrd-auth`, `wyrd-client`, `wyrd-server` (excluding `app/{server,serve}.rs` and `wyrd-ui/`), `wyrd-storage`, `wyrd-cli`, `wyrd-mcp`, `wyrd-testing` and their tests. No migration.

**Identity.** Tenant grants and renewals return `TokenResponse.tenant`. Platform responses omit it. Device redemption and refresh rotation resolve the route before they commit, so a directory failure consumes neither the device code nor the refresh token. The client reads `tenant` through a typed oauth2 `ExtraTokenFields`. A saved login and its renewal require that `tenant` matches the login's own tenant, and refuse a missing or different one with `tenant_mismatch` before anything is persisted. The tenant's slug is resolved once through `tenant_directory_entry` and bound to its `AuthorityCache` entry. That entry is never replaced, so a warm request reads nothing. `GET /auth/tenant` is bearer-only and no-store. It maps a token that is not an issued Wyrd token to 401.

**Routing.**
- The tenant and Bifrost groups are nested under `/v1/tenants/{tenantKey}` and keep their own auth layers.
- `require_tenant_route` sits inside each group's auth layer and compares the undecoded key in the request path with the bound route. On a mismatch it fails closed with 404 `tenant_mismatch`. The key comes from the raw path rather than decoded path parameters, so an undecodable sibling id still reaches its handler's documented refusal.
- `browser_session_paths` and the OpenAPI document come from the same registration.
- `/v1` and `/auth` responses default to `no-store`.
- MCP authentication is a route layer, so unmatched non-`/v1` paths are plain 404 misses.
- Server-minted local upload, download and execution-content URLs carry the mount. Minting refuses with an internal error when the route is unbound.

**Client.**
- gRPC endpoint precedence: constructor, then `[client].grpc_url`, then `WYRD_GRPC_URL`, then derivation.
- The route source is resolved once, in this order:
  1. the selected tenant (a selector beside an API key is refused);
  2. the browser cookie label;
  3. the token exchange's `tenant`;
  4. one `/auth/tenant` discovery. Concurrent callers share it, including its failure, and a failure is then discarded so the next call retries.
- `HttpTransport` scopes only tenant product paths and never rewrites signed or absolute URLs. The fixed GitHub App setup, OAuth callback and webhook stay unscoped, with or without a query string.
- Every HTTP client (`build_http_client`, `TokenExchange::new`) merges the PEM roots in `SSL_CERT_FILE` into the platform verifier through `apply_env_root_certificates`, as gRPC's native roots do. A private CA is trusted identically on macOS and Linux. An unreadable or certificate-free file fails closed with `WYRD_CLIENT_503_TRANSPORT_DOWN`. The CLI's local readiness probe polls loopback `http://` only and is unchanged.

**PERF-2.** Waits added or moved:
- the route check is a memory read once the authority is warm;
- the first request after startup triggers one directory read, coalesced per tenant, on the existing authority-load path;
- local URL minting is memory only.

Cold accounting:
- The one cold wait is the `tenant_directory_entry` read at `authority.rs:793–795`. It runs only inside the first authority load for a tenant, which `route_loads` single-flights. Every later request reads the bound route from memory, so the warm wait is zero.
- `GET /auth/tenant` makes its one spec'd directory read beyond authentication. Only clients without a slug from the token exchange or a saved login call it.

Two tests measure the warm path. Each runs on a bound server with its listeners connected, warms until a request issues no statement, and then captures the next request through completion:
- `direct_execution_judges_inline_without_enqueueing` captures no routing statement and no PostgreSQL statement during execution.
- `console_transport_controls` measures authentication on its own through the authenticated miss. The measured query repeats only that prefix, then issues no routing or catalog statement and submits exactly once.

No hot-path write was added.

**Contract changes to review.**
- CLI exit code for a bearer against an unreachable server is now 69 (`WYRD_CLIENT_503_TRANSPORT_DOWN`, from discovery), matching API-key callers. Before, it was 1. The test `card_lifecycle.rs` was updated.
- GitHub App setup and the OAuth callback stay at the fixed `/v1/integrations/github/{setup,callback}`. A single App registration carries one Setup URL and callback and cannot name a tenant key. Both keep tenant authentication and the browser-bound transaction. The four connection-management operations are scoped, and the webhook stays unscoped and authenticated by its signature.
- `wyrd-spec` error remediation text now names `/v1/tenants/{tenantKey}/…`. The generated error catalog and docs need regeneration.

**Commands** (repository root, Postgres through `scripts/postgres/with-test-postgres.sh`):

| Command | Result |
| --- | --- |
| `cargo nextest run -p wyrd-client --lib -E 'test(/^config::tests::/) \| test(=transport::http::tests::only_tenant_product_paths_are_scoped)'` | 17/17 |
| `cargo nextest run -p wyrd-spec --lib -E 'test(/tenant_grants_name_their_route_key_and_platform_tokens_omit_it/)'` | 1/1 |
| `cargo nextest run -p wyrd-client -E 'not test(/pg_/)'` | 359/359 |
| Server selection above (18 named) plus all `pg_openapi_contract::*`, `console_resource_miss`, `console_private_responses`, `unknown_v1_path_without_token_returns_401_via_layer`, `signup::admission_keys_the_trusted_source`, `scribe_tail_listing_trusts_the_peer_and_scopes_to_the_table` | 48/48 |
| `-E "test(/^platform_admin_e2e/)"` | 114/115 (`tenant_policy::startup_refresh_…`: no caller of `UsageService::measure`; owned by `wyrd-ui-refresh`) |
| `wyrd-cli --test cli -E "test(=card_lifecycle::pg_tests::card_lifecycle_cli_journey)"` and the CLI journeys fixed here | 9/10 (`init_first_run_is_client_ready`: UI cannot load the unbuilt `wyrd-ai-darwin-arm64` addon) |
| `wyrd-mcp --test mcp -P journey`, the three named journeys | 3/3 |
| Review fixes: `wyrd-client -E 'not test(/pg_/)'` (typed `tenant` renewal and device-grant tests, shared failed discovery) | 364/364 |
| Review fixes: `wyrd-auth -E 'test(/cli_logins::/)'` (directory failure consumes no device code) | 5/5 |
| Review fixes: all `pg_openapi_contract::*` (including `the_served_inventory_is_the_pre_mount_inventory_under_the_tenant_mount` against `pre_tenant_mount_operations.txt`, 286 operations served at `72a548213`), `pg_github_connection::*`, `pg_github_pull_requests::*`, `direct_execution_judges_inline_without_enqueueing`, `console_transport_controls`, `console_bearer_discovery` | 65/66 (`retained_reads_resolve_current_and_history_membership`, below) |
| Re-check fixes: `wyrd-client --lib -E 'test(=transport::http::tests::only_tenant_product_paths_are_scoped)'` | 1/1 |
| Re-check fixes: `wyrd-server --test integration -E 'test(=pg_principal_roles::console_refresh_resolves_its_route_before_rotating) \| test(=pg_principal_roles::console_transport_controls)'` (a refresh refused at its route lookup leaves the same token to rotate once; authentication accounted separately) and `wyrd-auth -E 'test(=cli_logins::pg_tests::an_approved_device_code_issues_exactly_once)'` | 3/3 |
| Review fixes: `wyrd-cli --test cli -E 'test(/card_lifecycle::/) \| test(/login/)'` | 25/25 |
| `mise run fmt:check`; `cargo clippy --locked -p wyrd-spec -p wyrd-client -p wyrd-auth -p wyrd-server -p wyrd-cli -p wyrd-mcp -p wyrd-storage -p wyrd-testing -p wyrd-sql --all-targets -- -D warnings` | clean |

**Not caused by routing, still red in the full runs.**
- Later-task acceptance tests:
  - `console_permission_catalog`, `console_delivery_permissions` (no `/access/permissions`);
  - `console_overview_owner_costs` (its own unscoped `/v1/{path}` probes);
  - `console_deep_link`, `console_retired_declarations`, `console_service_key_is_headless_only`, `user_keys_preserve_owner_scope…`, `console_capture_pressure_…`;
  - `wyrd-spec` `console_*`.
- Verifier spec drift:
  - `citation_precision`, `abstention`, `policy_source` decode errors in the server and `wyrd-spec` tests and fixtures.
- MCP catalog drift:
  - `verification.execute`, `usage.read` and `analytics.list` are absent from `discovery::DIRECT`.
  - The server instructions no longer mention `tools/list` (`mcp_proxy_discovers_and_reads_with_shared_auth`).
- Other packets:
  - `card_read_statements_do_not_grow_with_referencing_cards` (14 statements against a budget of 6);
  - `local_publication_downloads_redeem_under_verifier_read`;
  - `retained_reads_resolve_current_and_history_membership`;
  - `hosted_authority_grant_and_external_source_revocation`;
  - the Vortex panic in `explicit_storage_delete_removes_only_standalone_files`;
  - `an_mcp_tool_source_rebinds_on_a_later_attempt` (hosted attempt 2 stalls after connecting to the external MCP).
- Environment:
  - UI container and BFF journeys;
  - `WYRD_LIVE_*` smokes;
  - `startup_image_journey` (lane state dir).

## Implementation evidence · callers and serving (part 4)

Committed callers at `28bbf0b25` and `469572541`, serving at `65d3d7d45`, and the uncommitted Astra 6.3 corrections on `spike/platform-console`. No migration.

**Public origin (RT-3).**
- `WYRD_PUBLIC_URL` defaults to `http://localhost:8080`. Startup validates it: an `http` or `https` origin with no credentials, path, query or fragment. It sets the origin only and never a bind or TLS.
- Callbacks, issuer and metadata, redirects and the exact browser `Origin` check read the one `ServerAuth.public_origin`. Forwarded headers never move it. Trusted ingress only resolves client addresses.

**Plaintext policy.** Without `WYRD_SERVER_TLS_DIR`, `WYRD_SERVER_BIND` and `WYRD_GRPC_BIND` must be loopback whatever the profile or origin. Wildcard, IPv6 wildcard and private-network binds fail startup with "would serve plaintext beyond this host". Bind collisions are still reported first. The official images and harnesses already bind loopback.

**Native TLS (RT-1).**
- `tls.crt` and `tls.key` load once at startup, and a missing, malformed or mismatched pair fails startup.
- The HTTP bind is the one public listener, offering `h2` and `http/1.1` through ALPN. HTTP/2 requests with a gRPC content type reach tonic with its windows, frame size and request span; everything else reaches axum.
- No plaintext or second listener is opened, and peer mTLS keeps its own listener and CA.
- A gRPC call stalled past its `grpc-timeout` is dropped and answered `DEADLINE_EXCEEDED`. Tonic's plaintext listener answers `CANCELLED`.
- The listener owns its connections in a `JoinSet`. When the shared drain deadline drops it, still-open connections are aborted.
- The harness readiness probe verifies the fixture CA for the leaf's DNS name, with no disabled verification.

**Streaming (PERF-2).** `public_stream_disconnect_releases_its_query`: a real public query stream delivers its first chunk while parked with one active query. Dropping the response releases the Oracle query and its reserved memory, matching a fully drained control.

**Commands** (repository root, Postgres through `scripts/postgres/with-test-postgres.sh`):

| Command | Result |
| --- | --- |
| `cargo nextest run -p wyrd-server --lib -E 'test(/auth::browser/) \| test(/config::tests::/) \| test(/app::tls::tests::/)'`, including `grpc_deadline_ends_a_stalled_call`, `drain_deadline_aborts_stalled_connections`, `grpc_timeout_reads_the_declared_deadline` and `plaintext_binds_loopback_only` | 102/102. Each new TLS test failed against a mutant that ignored the deadline or detached its connections. |
| `wyrd-testing --test server -P journey --run-ignored=all --test-threads=1 -E "test(/native_tls::/) \| test(=verification_runtime::shared_shutdown_drains_producers_workers_and_acknowledgements)"` | 3/3 |
| `wyrd-server --test integration`: `console_public_origin`, `console_resource_miss`, `console_private_responses`, `admission_keys_the_trusted_source`, `the_served_document_describes_the_composed_surface`, `public_stream_disconnect_releases_its_query` (at `65d3d7d45`) | 6/6 |
| `WYRD_PUBLIC_URL=https://console.example.test:8443 … -E "test(=pg_router_smoke::console_configured_origin)"` (at `65d3d7d45`) | 1/1 |
| `WYRD_PUBLIC_URL=http://test-tenant-1.wyrd.test`, Keycloak and Dex: `-E "test(/^identity_e2e::/)" --test-threads=1`, `cli_device_login_journey`, `concurrent_saved_renewal` (at `65d3d7d45`) | 35/35, 1/1, 1/1 |
| `wyrd-ai --test integration -E "test(=query_bifrost::subject_actor_rows_and_reserved_columns)"` (scoped `/v1/tenants/{slug}/bifrost/tables`) | 1/1 |
| Worker 3 surfaces on this tree: `mise run codegen:check`, `docs:check` (52 pages a11y), `check:examples`; UI `browser-sessions.test.ts`; Python `tests/unit/client/test_client.py`; TS `tests/unit/wyrd-client.test.ts` | pass; 11/11; 7/7; 5/5 |
| `mise run fmt:check`; `cargo clippy --locked -p wyrd-server -p wyrd-testing -p wyrd-tonic -p wyrd-ai --all-targets -- -D warnings`; `git diff --check` | clean |

Final SDK transport, native HTTPS and gateway results are under Final verification below.

**Still red in the full runs, not caused by part 4.**
- `wyrd-server --lib`: 852/859. The 7 failures are the verifier spec drift above (`citation_precision` in five `verification::hosted` tests, `abstention` in `abstention_preserves_the_single_drift_report`) and `console_capture_pressure_preserves_dispatch_and_spend` (`GatewayCaptureStagingFull`).
- `tenant_policy::startup_refresh_measures_budget_tenants_and_the_cache_follows_changes`: `8fde8f73e` removed the startup measurement. The hourly `StorageReconciler` first runs an hour after start, while the test expects a measurement within 30 s.
- `retained_reads_resolve_current_and_history_membership`, `console_deep_link`, `console_service_key_is_headless_only` and `user_keys_preserve_owner_scope_and_credential_lifecycle`, as listed above.

## Final verification

Working tree on `spike/platform-console` at `458a53d3d` plus the `SSL_CERT_FILE` fix. SDKs rebuilt with `mise run py:setup` and `mise run ts:build`. Postgres through `scripts/postgres/with-test-postgres.sh`, after `db:migrate:all:inner`.

**Native HTTPS rotation and restart.**
- Setup:
  - An isolated `wyrd-server` ran with `WYRD_SERVER_TLS_DIR`, `WYRD_SERVER_BIND=127.0.0.1:18443` and `WYRD_PUBLIC_URL=https://localhost:18443`, serving a leaf for `localhost` signed by a throwaway CA.
  - `SSL_CERT_FILE` and `NODE_EXTRA_CA_CERTS` named that CA. `WYRD_GRPC_URL` was unset and no verification was disabled.
- Listener checks on each start:
  - `/readyz` answered over HTTPS trusting only that CA.
  - Plaintext HTTP on the TLS port was refused, and 50051 stayed closed.
- Journey:
  1. `wyrd-server setup --server https://localhost:18443` created tenant `acme` through the platform API over HTTPS, trusting the CA via `SSL_CERT_FILE`. This is the call that failed before the fix.
  2. `test-sdk-transport.py before`: h2 ALPN, then Python, TypeScript and Rust each wrote and read back.
  3. A new key and leaf replaced `tls.crt` and `tls.key`, and the server restarted.
  4. `test-sdk-transport.py after`: the served leaf differed from the recorded one, and all three SDKs passed again.
- Temporary certificates and state were removed.

| Command | Result |
| --- | --- |
| `cargo nextest run -p wyrd-client --lib`, including `tenant_selector_is_refused_beside_a_self_naming_credential`, `only_tenant_product_paths_are_scoped` and `ssl_cert_file_roots_load_or_fail_closed` | 326/326 |
| `test-sdk-transport.py` (local HTTP) | exit 0, 9/9: Python, TypeScript and Rust round-trip on derived 50051 and on the distinct override, and fail against the refused override with no other dial |
| `test-sdk-transport.py gateway` (Caddy) | exit 0: h2 ALPN; the loopback route and the verified encrypted upstream return 200; the untrusted upstream returns 502 |
| Native HTTPS `test-sdk-transport.py before` / `after` with `SSL_CERT_FILE` and `NODE_EXTRA_CA_CERTS` | exit 0; leaf changed; 3/3 SDKs before and after |
| `wyrd-server --test integration --run-ignored=all -E "test(/^pg_principal_roles::/) \| test(/^pg_openapi_contract::/) \| test(/^pg_analytics::/) \| test(/^pg_verification_routes::/) \| test(=pg_router_smoke::console_public_origin) \| test(=pg_router_smoke::console_private_responses) \| test(=pg_router_smoke::console_resource_miss) \| test(=pg_router_smoke::public_stream_disconnect_releases_its_query) \| test(=platform_admin_e2e::signup::admission_keys_the_trusted_source) \| test(=pg_grpc_ingest_smoke::scribe_tail_listing_trusts_the_peer_and_scopes_to_the_table)"` | 100/108 measured; the one in-scope failure fixed and re-run 2/2, leaving the 7 below |
| `WYRD_PUBLIC_URL=https://console.example.test:8443 … -E "test(=pg_router_smoke::console_configured_origin)"` | 1/1 |
| Keycloak and Dex, `WYRD_PUBLIC_URL=http://test-tenant-1.wyrd.test`: `identity_e2e::{console_grant_and_refresh_workspace, tenant_callback_refusal_journey, tenant_human_login_journey, revoking_a_human_kills_the_session_refresh_authority}` | 4/4 |
| `wyrd-cli --test cli -E "test(=card_lifecycle::pg_tests::card_lifecycle_cli_journey)"` | 1/1 |
| `wyrd-mcp --test mcp -P journey`, the three named journeys | 3/3 |
| `mise run fmt:check`; `cargo clippy --locked -p wyrd-spec -p wyrd-client -p wyrd-auth -p wyrd-server -p wyrd-cli -p wyrd-mcp -p wyrd-testing -p wyrd-tonic --all-targets -- -D warnings`; `codegen:check`; `docs:check` (52 pages, a11y AA); `check:examples`; `git diff --check` | clean |

The whole-module server run first measured 100/108. `console_refresh_resolves_its_route_before_rotating` depended on an ambient `WYRD_PUBLIC_URL` for its browser `Origin`. It now pins `HUMAN_PUBLIC_ORIGIN` through `with_public_url_for_test` and passes without it, beside `console_transport_controls` (2/2). The remaining seven are the recorded non-TASK-001 failures:
- later-task acceptance `console_permission_catalog`, `console_delivery_permissions` and `console_overview_owner_costs`;
- MCP catalog drift (`verification.execute` absent) in `bifrost_targets_refuse_all_verifier_work`, `direct_target_runs_only_direct_work` and `worker_target_runs_only_queued_work`;
- `local_publication_downloads_redeem_under_verifier_read` from another packet.

## Remediation evidence · TASK-001-R1 Rust core (Worker 1)

Uncommitted working tree on `spike/platform-console` over `4c3a7b885`. Scope: `wyrd-spec`, `wyrd-client`, `wyrd-auth`, `wyrd-server`, `wyrd-testing`. No migration, no `architecture/` edit.

| Finding | Owner changed | Closure test(s) |
|---|---|---|
| FIND-001-2 | `http/router.rs::apply_protected_edge` applies `private_responses` outermost (handler policy kept by `or_insert`) | `pg_router_smoke::console_private_responses` (operator `/platform/tenants` 200 no-store; refused platform request keeps its problem body + no-store; 413 early refusal no-store; inventory/query/download kept; `/healthz`, `/openapi.json` no cache-control) |
| FIND-001-3 | `wyrd-spec::auth::TENANT_ROUTE_HEADER`; `wyrd-client` gRPC sends the selected route; `grpc/mod.rs::require_selected_route` compares it with the bearer's route before Gate | `write_read::native_ingest_checks_the_selected_workspace` (A/A acked, A/B `WYRD_SPEC_404_NOT_FOUND` with zero rows, A/none acked; zero HTTP contacts) |
| FIND-001-4 | `credentials_file.rs` persists `access_origin` + `access_tenant` with the token; `auth.rs::route` re-exchanges once on a discovery 401 for API key / workload / delegated credentials | `auth::tests::{disk_cache_writes_token_beside_its_api_key, refused_restored_token_reexchanges_once, refused_replacement_issues_no_product_request, discovery_outage_does_not_reexchange, refused_bare_bearer_does_not_exchange, concurrent_failed_discovery_is_shared_then_retried}` |
| FIND-001-5 | `AuthorityCache::reload` no longer resolves the route; `/mcp` binds it best-effort (`bind_tenant_route`); native admission runs in `grpc.native.admission` | `pg_principal_roles::console_cold_authority_routes_only_its_consumers` (cold gateway: authority load, 0 directory; 3 concurrent first scoped: 1 directory; warm: auth + handler only, 0 submissions); `write_read::cold_native_ingest_reads_no_directory` (restarted pod: authority load + write path, 0 directory, route unbound); `console_known_workspace` now pins one binding statement then zero; rows 5–7 remain `console_bearer_discovery`, `console_machine_grant`, `console_refresh_resolves_its_route_before_rotating` |
| FIND-001-8 | none | `pg_verification_routes::scoped_callers_finish_while_recording_is_held` (3 s WAL sync hold: control pending after half the hold; verdict and scoped Oracle count return inside it with outbox pending; release settles, result counted, both decisions retained). Warm zero SQL: `direct_execution_judges_inline_without_enqueueing`, `console_transport_controls` |
| FIND-001-9 | none (not a routing fault) | Original fails only at the `definition` actor (`cards:read` on the subject reads the publication: 200, expected 404), the TASK-002 split. `local_publication_downloads_follow_the_tenant_route` runs the same path without that actor: scoped plan URLs, nested file, exact bytes, sibling/other-Card/neither refusals |
| FIND-001-10 | `TransportListener` holds only `/auth/tenant` and reports exact body + no-store | `pg_principal_roles::console_restricted_bifrost_bearer` (one discovery `{"tenant": …}` no-store before the query; count 0; repeat adds none; Cards read refused `WYRD_AUTH_401*` through the transport's one replay, no exchange) |

Mutation check: reverting the private layer, the selected-route check, or restoring bind-on-authorize fails `console_private_responses`, `native_ingest_checks_the_selected_workspace`, `console_cold_authority_routes_only_its_consumers` and `cold_native_ingest_reads_no_directory` respectively; restored afterwards.

**Wait accounting.** Removed: the directory read after a cold authority load, for unscoped gateway, native ingest and every other caller that never names a route. Moved: that one shared, indexed operator read now runs on the first route consumer per process and tenant (scoped HTTP, `/mcp`, native ingest with an explicit selection, grants and renewals), the sanctioned cache-miss statement. No Scribe, object-storage or Vault wait is added.

| Command (all through `scripts/postgres/with-test-postgres.sh` + `db:migrate:all:inner` except the client lib) | Result |
|---|---|
| `cargo nextest run -p wyrd-client --lib` | 330/330 |
| `cargo nextest run -p wyrd-auth --run-ignored=all` | 146/146 |
| `-p wyrd-server --test integration --run-ignored=all -E 'test(/^pg_router_smoke::/) \| test(/^pg_principal_roles::/) \| test(/^pg_verification_routes::/) \| test(/^pg_openapi_contract::/)'` | 120/129 |
| `WYRD_PUBLIC_URL=https://console.example.test:8443 … -E 'test(=pg_router_smoke::console_configured_origin)'` | 1/1 |
| `-p wyrd-testing --test scribe -P journey --run-ignored=all -E 'test(/^write_read::/)'` | 11/11 |
| `-p wyrd-mcp --test mcp -P journey`, the three named journeys + `verification::pg_tests::file_inputs_use_shared_uploads` | 4/4 |
| `mise run fmt:check`; `cargo clippy --locked -p wyrd-spec -p wyrd-client -p wyrd-auth -p wyrd-server -p wyrd-testing --all-targets -- -D warnings`; `git diff --check` | clean |

The 9 server failures are the recorded non-TASK-001 set: `console_permission_catalog`, `console_delivery_permissions` (no `/access/permissions`, TASK-002/005), `console_overview_owner_costs` (later task), `console_deep_link` (SPA), `local_publication_downloads_redeem_under_verifier_read` (TASK-002 split, above), MCP catalog drift (`unknown Wyrd MCP tool: verification.execute`) in `bifrost_targets_refuse_all_verifier_work`, `direct_target_runs_only_direct_work`, `worker_target_runs_only_queued_work`, and `console_configured_origin` without its `WYRD_PUBLIC_URL` wrapper (passes with it).

## Remediation evidence · TASK-001-R1 closure (Worker 2)

Uncommitted working tree on `spike/platform-console` over `2115f444e` (correction range `4c3a7b885..2115f444e` plus this tree). This tree adds two server journeys and fixes one readiness race in the gateway probe; no production code, migration or `architecture/` edit. Postgres through `scripts/postgres/with-test-postgres.sh` after `db:migrate:all:inner`; identity journeys also under `scripts/identity/with-identity-providers.sh` with `WYRD_PUBLIC_URL=http://test-tenant-1.wyrd.test`. SDKs rebuilt with `mise run py:setup` and `mise run ts:build` before their journeys.

| Finding | Changed owner | Exercised consumer and observation | Command · result |
|---|---|---|---|
| FIND-001-1 | `sdks/wyrd-sdk-rust/tests/integration/`: `Deployment::tenant_url`, `binding_status`, `Assistant::verify_over_http`, `enqueue_as`/`enqueue_response`, `verifier_orchestration::http`, `rum::Reader`, and the sibling raw requests (`0cfb4fdfb`); provider mocks (`/v1/chat/completions`) untouched as external protocol | Valid tenant lists tables and reaches the timeline; another tenant refused; direct verify reaches the mounted handler with trace attribution; binding, execution, enqueue, RUM, upload and JEV requests reach their handlers; fresh access token succeeds before the expired one is refused | `wyrd-ai --test integration -P journey --run-ignored=all` with `action_timeline::another_tenant_cannot_read_the_timeline`, `verify_in_real_time::{judge_call_without_a_run_joins_the_callers_trace_attributed_to_the_card, grouped_support_resumes, grouped_coding_uses_declared_sources, unfitted_baseline_is_skipped_on_schedule}`, `durable_verifier_work::queued_acceptance_survives_response_loss`, `verifier_orchestration::conditions_and_collections_preserve_missing_evidence`, `gateway_jev::{jev_registration_refuses_policies_no_local_graph_can_check, jev_all_policy_is_corrected_while_authoring}`, `rum::a_deep_link_reads_its_application_once`, `scheduled_drift_alerts_operator::scheduled_binding_rejects_redundant_inputs`, `verifier_building_blocks::file_inputs_use_shared_uploads` · 12/12. Identity lane `signed_in_development::saved_login_completes_the_workflow_past_token_expiry` · 1/1 |
| FIND-001-2 | see Worker 1 table | `pg_router_smoke::console_private_responses`, `console_resource_miss` | Worker 1 run above |
| FIND-001-3 | see Worker 1 table | `write_read::native_ingest_checks_the_selected_workspace` | Worker 1 run above |
| FIND-001-4 | see Worker 1 table | `auth::tests::*` recovery set | Worker 1 run above |
| FIND-001-5 | see Worker 1 table | `console_cold_authority_routes_only_its_consumers`, `cold_native_ingest_reads_no_directory` | Worker 1 run above |
| FIND-001-6 | `docs/.../operate/add-people.mdx` (four commands use `X-Wyrd-Access-Token: Bearer $TOKEN`, `0cfb4fdfb`); `docs/public/llms-full.txt` regenerated (4 corrected commands, 0 `Authorization: Bearer $TOKEN`). New journey `identity_e2e::published_oidc_admin_commands` | Real listener, token printed by `wyrd auth access-token` from the admin key. First the four commands with only `Authorization: Bearer` → each `401 WYRD_AUTH_401_UNAUTHENTICATED`; then with the documented header: list returns exactly `{"active":null,"candidate":null,"callback_url":"http://test-tenant-1.wyrd.test/auth/callback"}` (nothing staged by the refusals), stage → `Candidate` revision 1, test → authorization URL completed by a real Keycloak sign-in, activate with the key as recovery → `Active` | Identity lane `wyrd-server --test integration --run-ignored=all -E 'test(=identity_e2e::published_oidc_admin_commands)'` · 1/1; `docs:check`, `codegen:check` · pass |
| FIND-001-7 | `scripts/server/test-sdk-transport.py` gateway mode (`0cfb4fdfb`, `0a235befd`); this tree: `native_health` repeats while the sentinel reports NOT_SERVING (fixture readiness settles ~6 s after start; every attempt still asserts h2 200, `application/grpc`, no status in initial headers, `grpc-status: 0` trailer) and requires SERVING within 30 s. New `pg_router_smoke::gateway_stream_disconnect_releases_its_query`; the direct test's body is now the shared `assert_stream_disconnect_releases` | Gateway: Caddy 2.11.9 public `https://127.0.0.1:18443` (h1/h2, JSON access log) → verified encrypted hop `:18445` (`tls_trust_pool` = test CA, `versions 2`) → loopback h2c gRPC / HTTP to the fixture; `:18446` is the untrusted upstream. Observed: h2 ALPN; loopback and verified upstream 200, untrusted 502; native `Health/Check` grpc-status 0 with terminal trailers; Python, TypeScript and Rust each appended and read back their independent values with `WYRD_SERVER_URL=https://127.0.0.1:18443`, no `WYRD_GRPC_URL`, each adding logged HTTP/2 gRPC requests at the public listener. Streaming (observations 4–6): Caddy at `https://localhost:<port>` with `reverse_proxy <loopback server> { flush_interval -1 }`, client trusting only the gateway certificate; parked query delivers a non-empty first chunk with 1 active query; disconnect releases `(active_queries, reserved_memory_bytes)` equal to the drained control; access log shows both POSTs to `/v1/tenants/<slug>/query` over HTTP/2.0, status 200, non-empty size | `test-sdk-transport.py gateway` · exit 0. `test-sdk-transport.py` (local) · exit 0, 9/9. `wyrd-server --test integration --run-ignored=all -E 'test(=pg_router_smoke::public_stream_disconnect_releases_its_query) \| test(=pg_router_smoke::gateway_stream_disconnect_releases_its_query)'` · 2/2 |
| FIND-001-8 | see Worker 1 table | `scoped_callers_finish_while_recording_is_held` | Worker 1 run above |
| FIND-001-9 | see Worker 1 table | `local_publication_downloads_follow_the_tenant_route` | Worker 1 run above |
| FIND-001-10 | see Worker 1 table | `console_restricted_bifrost_bearer` | Worker 1 run above |
| FIND-001-11 | gates below | — | — |

**Wait accounting.** This tree adds or moves no PostgreSQL, Scribe, object-storage or Vault wait: the changes are tests and a test script. Worker 1's accounting above stands.

**Gates (FIND-001-11).**

| Gate | Result |
|---|---|
| `mise run fmt:check` | pass (after `cargo fmt` of the two new journeys) |
| `mise run lints` (workspace all-features all-targets, then shipped `wyrd-server` at release features) | pass |
| `mise run check:deps` | pass |
| `mise run check:tenant-isolation` | pass |
| `mise run py:format:check`; `py:lints`; `py:typecheck` | pass; pass; pass |
| `mise run ts:format:check`; `ts:lints`; `ts:napi:check` | pass; pass; pass |
| `ts:typecheck` | the four `tsc --noEmit` steps pass. The task's `ts:build:testing` dependency failed with `No space left on device`; the testing addon was not rebuilt, and its committed `native.d.cts` is unchanged |
| `mise run ui:check` | pass, 49 files / 306 tests |
| `mise run codegen:check` | pass |
| `mise run docs:check` | pass, 52 pages, a11y AA |
| `mise run check:examples` | pass |
| `test:examples` | `mise run test:examples` failed at link with `ld: write() failed, errno=28` (disk). Equivalent: `build:server`, then `cargo nextest run --locked -p wyrd-rust-examples -P journey --run-ignored=all --test <t>` for each of the 7 targets, deleting each binary after its run · 10/10 (author_in_code 1, finance_release 4, refund_agent 1, scheduled_check 1, setup_check 1, support_agent 1, track_an_experiment 1) |
| `git diff --check` | clean |

**Limitations.**
- No lane runs the new gateway streaming journey: it is `#[ignore]`d because neither `mise.toml` `[tools]` nor CI provisions Caddy. The same is true of `test-sdk-transport.py gateway`.
- `mise run test:examples` and `mise run ts:typecheck` did not complete as single commands on this host; see the equivalents above.
- The server failures listed in the Worker 1 section are still red.

## Remediation evidence · TASK-001-R2

Uncommitted working tree on `spike/platform-console` over `7514a6e5d`, correcting reviewed candidate `13fb3fb75` (correction range `13fb3fb75..` this tree). No migration, server production code or `architecture/` edit.

| Finding | Changed owner | Observation | Command · result |
|---|---|---|---|
| FIND-001-4 | `wyrd-client/src/credentials_file.rs` `CredentialsFile::cached_api_key_token`: a cached machine bearer is restored only when `access_key_sha256` equals the current key's digest **and** `access_origin` equals the configured origin; a missing attribution is a cache miss, so the current key exchanges through the existing path and the existing atomic writer records token, expiry, digest, origin and route together. An attributed entry without a route still restores its token for discovery and coordinated reactive re-exchange | The routing double now has `Discovery::AcceptsRestored`: `/auth/tenant` resolves the earlier bearer to `legacy` and product routes accept it, and each legacy test first proves that acceptance with a bare-bearer control (`restored_token_is_still_accepted`). The nine cases: 1 `disk_cache_writes_token_beside_its_api_key` (reopened client: only `GET /v1/tenants/acme/cards/inventory`); 2 `legacy_profile_with_replaced_key_never_sends_the_previous_bearer` (`POST /auth/token`, then product on `acme` with B's bearer; rewritten with B's digest, A's token gone); 3 `legacy_profile_never_sends_its_bearer_to_the_configured_origin` (zero requests carry the earlier bearer); 4 `legacy_profile_is_rewritten_with_complete_attribution` (token, digest, origin, tenant written; reopened client sends only the scoped product request); 5 `legacy_profile_failed_replacement_never_falls_back` (401, requests exactly `POST /auth/token`); 6 `refused_restored_token_reexchanges_once` (attributed routeless entry; 3 concurrent callers: one refused discovery, one exchange, three products); 7 `refused_replacement_issues_no_product_request`; 8 `discovery_outage_does_not_reexchange`; 9 `refused_bare_bearer_does_not_exchange`. Retained: `replaced_key_never_inherits_the_cached_grant`, `previous_revision_origin_cache_without_key_digest_reexchanges_on_same_origin`, `concurrent_failed_discovery_is_shared_then_retried`. With the previous reader restored, the four `legacy_profile_*` tests fail 0/4 | `mise exec -- cargo nextest run --locked -p wyrd-client --lib -E 'test(/credentials_file::/) \| test(/auth::tests::/)'` · 37/37 |
| FIND-001-11 | none (verification) | `ts:install` → `ts:build` (public addon, 1m 02s) → `ts:build:testing` (private testing addon, 7m 31s; `sdks/wyrd-sdk-ts/testing/native.d.cts` regenerated, mtime 08:33 vs 03:12 before) → `tsc --noEmit` (SDK), `-p tsconfig.browser.json` (browser), `@wyrd/example-support-desk-app`, `@wyrd/examples` | `mise run ts:typecheck` · exit 0, 536 s, all four checks pass |
| FIND-001-12 | `mise.toml` new `test:ingress:journey` (named for ingress because `test:gateway:journey` already owns the model-provider gateway lane); `TESTING.md` SDK command list and "Family lanes vs. gated journeys"; `pg_router_smoke.rs` ignore reason names the lane | Checks `command -v caddy` first, then `py:setup`, `ts:build`, `ts:build:testing`, `build:server`, and under `scripts/postgres/with-test-postgres.sh` runs `db:migrate:all:inner`, `scripts/server/test-sdk-transport.py gateway`, and the two `pg_router_smoke` stream-disconnect tests with `--run-ignored=all`. Observed: Caddy h1/h2 listeners; loopback and verified encrypted upstream 200, untrusted upstream 502 (`x509 … not trusted`); native gRPC `grpc-status 0` through the gateway; Python, TypeScript and Rust each appended and queried through the gateway (Rust `startup_image_journey::kind_seed` 1/1); `public_stream_disconnect_releases_its_query` and `gateway_stream_disconnect_releases_its_query` both pass. Family lanes and `scripts/run-family-tests.sh` unchanged | `mise run test:ingress:journey` · exit 0, streaming 2/2. Without Caddy: `PATH="$(dirname "$(which mise)"):/usr/bin:/bin" mise run test:ingress:journey` · exit 1 in 0.04 s, `test:ingress:journey requires caddy on PATH` |

**Rebuilt SDK journeys.** After `mise run py:setup` (and the lane's own rebuild): `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && sdks/wyrd-sdk-python/.venv/bin/python scripts/server/test-sdk-transport.py'` · exit 0, 9/9 (each SDK round-trips on 50051 and the distinct override, and fails against the refused override). Gateway three-SDK results are in the FIND-001-12 row.

**Gates.** `mise run fmt:check` · pass; `cargo clippy --locked -p wyrd-client --all-targets -- -D warnings` · pass; `git diff --check` · clean.

**Wait accounting.** No PostgreSQL, Scribe, object-storage or Vault wait is added or moved. The change is in the client's local credential reader; a legacy profile now costs the client one token exchange it would otherwise have skipped, on the existing exchange path.

**Remaining.** The server failures listed in the Worker 1 R1 section are unchanged and outside this remediation.
