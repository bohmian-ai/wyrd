# TASK-001 security boundary review

Subject: base `958d367f31700be3a896d9f12a17770afe77a211` → candidate
`005fe6dde788ddd8364d5f294b5cbba0ee59655a`. Source HEAD remained at the
candidate and the reviewed production files had no working-tree differences.
Authority: approved `SPEC-verification-agent-evidence-context` revision 6,
REQ-011/012; current `architecture/wyrd-security-posture.md`, sections
“Outbound credentials and SSRF defense” and “Tenant and data isolation”;
root and SQL AGENTS instructions; spec-driven development, implementation
execution, maintainer style, agent documentation index and TESTING references.
The uncommitted packet and architecture were supplied as governing documents,
not treated as candidate implementation changes.

## Boundary coverage

| Boundary | Source and observed assertions | Assessment |
|---|---|---|
| Tenant registration, startup/runtime identity | `ExternalMcp::registration` uses `ServerPostgres::tenant_conn`; the SQL Card read takes `TenantConn`. Connection cache keys include tenant and Card UID. Startup uses ordinary declaration for the configured tenant. `registrations_stay_inside_their_tenant_and_destination` asserts foreign absence, independent same-name registrations and remote counters. | Source and recorded journey evidence support isolation. |
| Credential storage and tenant selection | `client_identity` reads `list_connections(&mut TenantConn)`, selects active Http/Basic at the discovered token origin, then `OperatorKeys::open` binds envelope context to tenant, connection and secret version. The protected journey proves another tenant acquires no token. | Tenant isolation supported; delivery authority fails as DOM-001. |
| SDK authorization, audience and credentials | Official locked rmcp 3.3.0 `AuthorizationManager`, `OAuthState`, `AuthClient`; exact endpoint is the token request `resource`; credentials stay outside Card configuration and Wyrd caller credentials are not part of outbound client construction. Protected journey checks token/resource and refuses/reacquires after issuance failure. | Ordinary supported flow proven; adversarial metadata and diagnostics cases fail below. |
| Egress and private origins | `Destinations::client_for` applies deployment scheme policy, only lifts internal-range refusal for operator-configured exact origins, and always uses `ScreenedHttp`. That owner resolves with a timeout, rejects any forbidden answer, pins DNS, disables proxies/redirects, and preserves TLS validation. Configuration rejects unknown widening fields. | No defect found in this boundary. Tests cover literal and name denial, exact-origin allowlisting, metadata denial and unknown policy fields. |
| Redirects and bounds | MCP transport uses a no-redirect client. `ScreenedAuthorization` re-screens each GET redirect; POST/no-follow returns the redirect without forwarding credentials; redirect count is bounded. Auth bodies use the existing decoded 1 MiB reader. Transport has 60 s request ceiling and SDK SSE cap; plain JSON has no byte ceiling by the recorded maintainer decision. | Listed source and existing assertions support these mechanisms. JSON memory exposure remains an accepted limit, not a new finding. |
| Cancellation and reusable session | `Abandoned` sends SDK cancellation when a call future is dropped; journey asserts remote release and next call succeeds. Connection cache is tenant/Card scoped and failed exchanges invalidate the selected entry. | Supported by source and recorded journey proof. |
| Protocol fallback | rmcp `service/client.rs:785–831` Auto falls back to `legacy_startup` on legacy discovery response or timeout. `legacy_version: None` retains client info rather than disabling fallback. | No finding from this setting. Older-peer interoperability was traced, not separately executed here. |

The new owner is not yet wired into hosted Agent execution; TASK-002 owns that
consumer. No existing verification/gateway/Bifrost hot path was modified by
this task's outbound connection methods, so no hot-path benchmark was inferred.

## Proposed findings for independent validation

### DOM-001 — INCORRECT: rediscovery can deliver a selected secret to another origin

- **Requirement:** REQ-012 secure credential/token handling; security authority
  resolves credentials under the exact tenant, provider, HTTP origin and auth
  authority immediately before delivery. Network screening is not credential
  authority.
- **Location:** `crates/wyrd/wyrd-server/src/mcp/external.rs:436–458`, particularly
  the transition to `OAuthState::authenticate_client_credentials` after selecting
  the client identity at lines 443–446; adapter request delivery at lines 133–140.
- **Starting conditions and trigger:** a tenant has a legitimate Http/Basic
  OAuth client connection for an authorization-server token origin. A registered
  external MCP supplies protected-resource metadata. During Wyrd's initial
  `resolve_metadata`, it names the legitimate authorization server. Before the
  SDK's second resolution it changes its `authorization_servers` entry to an
  attacker-controlled HTTPS server with valid issuer metadata and client-secret
  grant support. Both endpoints can be public and pass deployment egress policy.
- **Expected:** the identity selected for the legitimate token origin is never
  submitted to another origin. Changed authorization metadata must be refused
  or resolved again before selecting the correct identity.
- **Actual/source proof:** Wyrd extracts the first token endpoint origin and
  opens its tenant identity, but passes only the raw client ID/secret to
  `authenticate_client_credentials`. Locked rmcp 3.3.0
  `src/transport/auth.rs:3945–3956` calls `resolve_metadata()` again, overwrites
  `manager.metadata`, configures the client from that metadata, then exchanges
  the already selected credentials. Its `resolve_metadata` at 1516–1536 performs
  discovery again, not a pinned-metadata read; protected-resource discovery at
  2525–2611 permits the resource to name its authorization server. Wyrd's adapter
  checks destination policy but has no binding to the selected credential origin.
  The code itself acknowledges this rediscovery at external.rs:449–450.
- **Consequence:** a Card-author-controlled remote resource can extract an
  existing tenant client secret at an unrelated allowed destination. The stated
  limitation that the secret only reaches its own origin does not hold.
- **Smallest correction boundary:** keep the resolved token authority and its
  selected credential bound through the actual SDK exchange at `ExternalMcp`.
  Reuse the SDK's explicit metadata/configuration/exchange operations or enforce
  the selected credential origin on credential-bearing requests; do not invent
  a Card credential field or replace SDK protocol handling.
- **Closure:** a controlled protected fixture changes advertised AS/token
  authority between discovery passes. The foreign endpoint receives no client
  secret, failure is explicit, and ordinary authorization still succeeds.
  Extend the existing registered protected-call journey, with a focused
  integration assertion at the authorization adapter if necessary.
- **Execution:** source-proven path; an exploit was not executed during review.
  Existing protected fixture has stable metadata and does not test this path.

### DOM-002 — VIOLATION: public authorization errors retain provider secret echoes

- **Requirement:** REQ-012 and security authority require client secrets and
  tokens to stay outside diagnostics.
- **Location:** `crates/wyrd/wyrd-server/src/mcp/external.rs:428–429,459–460` and
  `upstream` at 563–566.
- **Starting conditions and trigger:** a valid stored client identity is sent
  to its authorized token endpoint. The endpoint refuses with a standard OAuth
  error containing the submitted secret in `error_description` (for example a
  provider diagnostic that includes submitted request fields).
- **Expected:** Wyrd returns an explicit, useful failure classification without
  reflecting the credential into its public error/diagnostic text.
- **Actual/source proof:** locked rmcp 3.3.0 `auth.rs:3125–3130` includes
  `RequestTokenError` Display in `AuthError::ClientCredentialsError`. Locked
  oauth2 5.0.0 `src/error.rs:90–107,119–120` renders the server's
  `error_description` verbatim. Wyrd's `upstream` embeds that SDK error directly
  into `WyrdError::UpstreamFailure.message`. Thus an echoed client secret is
  returned to the caller. The existing fixture at
  `wyrd-mcp/tests/bifrost/mcp/external.rs:306–311` returns only
  `{"error":"invalid_client"}`; the secret-absence assertions at 811–812 do
  not exercise reflected provider diagnostics.
- **Consequence:** an authorization failure can expose the existing credential
  through Wyrd's error surface even though Card serialization and the happy-path
  debug-log check contain no secret.
- **Smallest correction boundary:** sanitize authorization failure mapping at
  `ExternalMcp` instead of publishing raw SDK/provider text. Preserve explicit
  failure and stable Wyrd error code; do not log the raw discarded response.
- **Closure:** make the controlled token endpoint return an OAuth error whose
  description contains the submitted client secret and an issued-token marker;
  assert returned error/diagnostics contain neither, while the operation fails
  explicitly. Reuse the existing protected-call journey/fixture.
- **Execution:** source-proven propagation; this refusal variant was not
  dynamically reproduced during review.

## Evidence limits and process

Actual test assertions and implementation evidence were inspected. No Cargo
command was run by this specialist because the primary reviewer held the shared
sequential Cargo lease. This report does not claim a fresh runtime result.
Recorded implementation evidence reports four registered Postgres journeys and
four external policy tests passing; primary review owns independent execution
and full acceptance-matrix reconciliation.

Preserve **TDD: VIOLATED** for authorization redirect handling written before its
Tier-2 test. The two proposed findings concern current behavior, not historical
RED repair. No changes, remediation implementation, commits or pushes were made.
