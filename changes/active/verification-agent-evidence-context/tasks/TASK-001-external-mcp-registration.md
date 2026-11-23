---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 6
requirements: [REQ-011, REQ-012]
depends_on: []
---

# Register an external MCP at startup or runtime

An operator supplies a Card through server.toml, or a user declares that Mcp Card
through the registry. The registered external server becomes discoverable and
callable without restarting Wyrd, using standard MCP authorization.

## Flow and owners

Read [the spec](../spec.md#select-internal-and-external-tool-catalogs) and
[standard MCP mechanics](../design/remaining-mechanics.md#external-mcp-use-the-standard).
Extend ordinary Card declaration/resolution and server configuration with one
external connection owner. McpSpec currently describes metadata, not an executable
endpoint. Replace its redundant server_name/tool_refs shape with the approved
HTTP/url connection contract and project the change through the SDKs, generated
contracts, CLI/Card authoring, docs and fixtures that consume it.

The existing public MCP server in wyrd-server/src/mcp/mod.rs owns clients calling
Wyrd. wyrd-mcp/src/client.rs decorates rmcp with WyrdClient credentials for that
journey; it must not authorize arbitrary external integrations. Reuse official
rmcp transport/authorization and the existing secure credential/network owners for
outbound connections, keeping integration and Wyrd caller credentials distinct.
Verify the installed SDK capability and adapt its supported standard flow; do not
invent an auth protocol. No custom credential-binding/header schema, remote tool
Cards, stdio spawning, MLflow connector or raw API mapping.

Inputs are the spec's Mcp Card and server.toml registrations, ordinary registry
permissions and operator private-origin policy. Output is a tenant-bound exact
registration and reusable standard connection/discovered catalog, consumed by
TASK-002. Startup and runtime use the same resolver; runtime cannot widen egress.
The owning security exception is in architecture/wyrd-security-posture.md.

## Acceptance scenarios, in implementation order

Add assertion locations, exact focused commands, observed RED/GREEN and limitations
to these entries during implementation; no runtime results are recorded yet.

1. **Runtime registration reaches a real server** (REQ-011). Starting with a
   controlled independent, unprotected Streamable HTTP server and a tenant client,
   declare the checked-in Mcp Card through the public SDK/registry and discover/call
   its tool through the registered connection. The returned schema/result must
   originate at that server without restart or manually copied tool definitions.
   Tier 1 SDK → WyrdTestServer/Postgres → remote fixture → client; currently missing
   endpoint/resolver behavior should fail first. A direct rmcp-only fixture is not
   sufficient proof of registration.

   - **Evidence.** Assertions: `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/external.rs`,
     `external::pg_tests::a_runtime_registration_reaches_the_remote_server`
     (public `Cards::declare_from_path` of `fixtures/cards/external_mcp/mlflow.yaml`
     → `WyrdTestServer`/Postgres → independent rmcp Streamable HTTP fixture →
     catalog, schema, structured result and the fixture's own call counter).
     Contract proof: `crates/wyrd-spec/src/card/mcp.rs` `card::mcp::tests`.
     Command (C1): `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc
     "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-mcp --test mcp
     -P journey --run-ignored=all -E
     'test(=external::pg_tests::a_runtime_registration_reaches_the_remote_server)'"`.
     RED: declaration succeeded, then `UpstreamFailure { message: "external MCP
     connections are not available" }` from the unconnected owner. GREEN: 1 passed.
     Contract RED/GREEN: `mise exec -- cargo nextest run --locked -p wyrd-spec --lib
     -E 'test(/card::mcp::tests::/)'` failed with `missing field 'server_name'`,
     then passed. Owner: `crates/wyrd/wyrd-server/src/mcp/external.rs`
     `ExternalMcp` in `AppState`, on the existing `wyrd_auth_oidc::ScreenedHttp`
     and rmcp's reqwest Streamable HTTP client; no existing owner made outbound
     MCP connections (`wyrd-mcp/src/client.rs` carries Wyrd credentials).
     Limitations: the spec defines no public discover/call surface before TASK-002's
     Agent binding, so the journey drives the registered connection through the
     booted server's `AppState` owner; the checked-in Card's endpoint is rewritten
     to the fixture's ephemeral port before declaration. Behavioral status: PASS.
2. **Startup and identity use the same contract** (REQ-011). Bootstrap the same
   Card via server.toml in a deployment-shaped server; discovery yields the same
   exact identity/content as runtime declaration. Repeat identical declaration:
   no duplicate; changed content at that identity conflicts; a new version uses
   ordinary registry rules. Exercise public Rust/Python/TypeScript Card declaration
   and MCP/HTTP registry projections; CLI consumes the same document. Tier 1 and
   configuration integration tests; no separate startup catalog is permitted.

   - **Evidence.** Assertions: `external.rs`
     `external::pg_tests::a_startup_registration_is_the_card_a_runtime_declaration_makes`
     (`[[mcp.registrations]]` on a booted `WyrdTestServer`: the startup Card is
     read back through the Rust SDK with the document's spec, an identical
     runtime declaration is `IdempotentNoop`, the registered connection lists
     the remote tool, changed content at 1.0.0 is refused with
     `WYRD_REGISTRY_409_SPEC_DRIFT`, 1.1.0 is `Declared`, HTTP list shows two
     versions and the MCP `cards.get` tool returns the same spec).
     Configuration: `crates/wyrd/wyrd-server/src/config.rs`
     `config::tests::mcp_section_parses_registrations_and_private_origins`
     (approved TOML parses; credential or unknown fields, non-HTTPS and
     path-bearing origins are refused). CLI:
     `crates/wyrd/wyrd-cli/src/card.rs`
     `card::tests::check_accepts_the_checked_in_external_mcp_card`. SDK
     declaration of the new Mcp shape: `definitions_register_all_kinds` in the
     Rust (`wyrd-ai` `authoring::pg_tests`), Python
     (`tests/integration/cards/test_authoring_journey.py`) and TypeScript
     (`tests/integration/authoring.test.ts`) journeys.
     Commands: C1 with this test name (C2);
     `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E
     'test(=config::tests::mcp_section_parses_registrations_and_private_origins)'`;
     `mise exec -- cargo nextest run --locked -p wyrd-cli --lib -E
     'test(=card::tests::check_accepts_the_checked_in_external_mcp_card)'`;
     the `test:rust-sdk:journey` command scoped to `-E 'test(/authoring::/)'`;
     the `py:test:integration` wrapper scoped to `-k
     test_definitions_register_all_kinds`; the `ts:test:integration` wrapper
     scoped to `vitest run tests/integration/authoring.test.ts -t
     definitions_register_all_kinds`.
     RED (C2): `RegistryCardNotFound { message: "no stable Mcp/mlflow matching
     *" }`; the configuration was accepted and nothing declared it. GREEN: C2
     1 passed; config test 1 passed; CLI test 1 passed (existing loader
     behavior, no RED); all three `definitions_register_all_kinds` passed.
     Owner: `boot/mod.rs` `register_mcp_cards` calls the ordinary
     `declare_card` as the tenant SYSTEM principal; no startup catalog exists.
     Diagnoses. (a) Symptom: C2 boot failed "the tenant has no active
     administrator". Evidence: `wyrd-testing` creates a tenant admin only in
     `tenant_admin_key`; `provision_system_principal` runs for every tenant.
     Cause: the first draft attributed the declaration to a principal a tenant
     need not have. Fix site: `register_mcp_cards` uses `system_principal_id`.
     (b) Symptom: C2 asserted `Deduplicated`, got `IdempotentNoop`. Evidence:
     `cards/service.rs` returns `IdempotentNoop` for an existing pinned row with
     an equal spec hash; `Deduplicated` is the unpinned-version resolution.
     Cause: the test named the wrong ordinary outcome. Fix site: the assertion.
     Limitations: `authoring::local_artifacts_reuse_and_keep_versions` and
     `authoring::multi_component_service_verifies_each_subject` (Rust) and
     `test_local_artifacts_and_declaration_parity` (Python) fail in this
     worktree with `WYRD_AGENT_422_STRUCTURED_INVALID` on
     `/$defs/Citation`; they exercise Agent verdict output, not Mcp, and no
     file in this task's diff mentions `Citation`. Behavioral status: PASS.
3. **Standard protected-server flow** (REQ-012). Register a controlled protected
   MCP with standard authorization discovery/client identification or registration
   and token acquisition/refresh as applicable. Through the registered connection,
   a permitted call succeeds and rejection/refresh failure remains explicit.
   Assert the fixture receives the resource/audience-correct integration token,
   never a Wyrd caller token; secrets stay outside Card/model/log projections.
   Tier 2 protocol/credential integration plus Tier 1 registered-call proof.
   Unprotected registration from scenario 1 must continue working.

   - **Evidence.** Decision (maintainer, in session): client-credentials
     grant; the client id and secret are the username and password of the
     tenant's active Operator connection (`Http`, `Basic`) whose origin is
     the authorization server's token-endpoint origin. No new schema or route.
     Refresh "as applicable": this grant issues no refresh token, so a failed
     exchange drops the session and the next use acquires a new token.
     Assertions: `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/external.rs`
     `external::pg_tests::a_protected_server_is_reached_with_its_own_integration_token`
     over the `Protected` fixture (authorization server and guarded MCP server
     on separate origins): without a client identity the use fails with
     `UpstreamFailure` and no `Authorization` value was presented; after the
     tenant creates the connection through the SDK the call succeeds, every
     presented value is `Bearer integration-token-1`, none contains the Wyrd
     API key, and the token request's `resource` is the MCP endpoint; the
     registered Card holds neither secret nor token; with the token revoked
     and issuance refused, two uses fail with `UpstreamFailure` whose text
     holds neither secret nor token; when issuance resumes the next use
     presents `integration-token-2`; a second tenant registering the same
     server gets an error and no token is issued for it.
     `crates/wyrd/wyrd-server/src/mcp/external.rs`
     `mcp::external::tests::authorization_redirects_stay_inside_destination_policy`
     (Tier 2; see scenario 4).
     Commands: C1 with this test name (C3); C5. Logs: C3 with
     `WYRD_LOG=debug RUST_LOG=trace` and `--no-capture` passed and its 1756
     output lines contain no client id, client secret or issued token.
     RED (C3): `UpstreamFailure { message: "external MCP server did not
     complete the handshake: ... Auth required, when send discover request" }`
     at the first call after the connection existed. GREEN: C3 1 passed; all
     four `external::pg_tests` passed, so unprotected registration (C1) still
     works; C5 4 passed.
     Reuse: SDK `AuthorizationManager`, `OAuthState` and `AuthClient` own
     discovery, the grant and the bearer; `OperatorKeys::open` and
     `list_connections` own the sealed identity; `ScreenedHttp` owns
     screening. New code is only the `OAuthHttpClient` adapter the SDK asks
     for when network policy is custom.
     TDD: the redirect-following adapter was written with the scenario code
     before its Tier 2 test; that test has no RED (process violation).
     Limitations: an authorization-code or private-key-JWT client is not
     supported. A tenant with two matching connections at one origin uses the
     first by name. The model projection is not built in this task; no secret
     enters `McpSpec`, tool arguments or results by construction.
     Behavioral status: PASS.
4. **Network and tenant boundaries** (REQ-011–012; security authority). With two
   tenants and startup/runtime registrations, foreign registration/credentials are
   inaccessible. Production non-HTTPS or disallowed destinations, metadata/link-local
   and unsafe resolutions are refused before connection. An explicitly operator-
   allowed private origin works under address screening/pinning; runtime authors
   cannot allow it themselves. Transport redirects remain disabled while standard
   authorization redirects receive destination validation. Cancellation and bounded
   responses release resources. Tier 2 controlled DNS/HTTP tests plus Tier 1 tenant
   calls; denied requests must not reach the remote fixture or reveal secrets.

   - **Evidence.** Assertions: `external.rs`
     `external::pg_tests::registrations_stay_inside_their_tenant_and_destination`
     (startup registration in one tenant, runtime registration of the same
     name in a second: a tenant without the Card gets `RegistryCardNotFound`
     and the remote call counters show each tenant reaches only its own
     server; a 307 from the endpoint fails with `UpstreamFailure` and the
     redirect target counts zero requests; an abandoned call is released at
     the remote server and the connection serves the next call).
     `crates/wyrd/wyrd-server/src/mcp/external.rs`
     `mcp::external::tests::production_refuses_cleartext_and_internal_destinations`
     and `::only_an_operator_allowlisted_private_origin_is_reachable`
     (production policy refuses `http`, private, loopback, link-local and
     metadata addresses; only the exact allowlisted HTTPS origin is built,
     other hosts and ports stay refused, and an allowlisted metadata address
     is still refused). A Card cannot widen policy: `McpSpec` has no network
     field and refuses unknown fields (`card::mcp::tests`); the allowlist is
     read only from `[mcp.network]`.
     Commands: C1 with this test name (C4);
     `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E
     'test(/mcp::external::tests::/)'` (C5).
     RED: C5 `assertion failed: allowed(&destinations,
     "https://10.0.0.5/mcp")` with the allowlist unread; C4 "the remote server
     was told to let the call go" after 10 s. Tenant isolation and redirect
     refusal already held from scenario 1's owner (no RED). GREEN: C5 2
     passed; C4 1 passed; `mise run check:tenant-isolation` and
     `mise run check:deps` passed.
     Diagnosis. Symptom: C5's production test refused
     `https://203.0.113.5/mcp`. Evidence: the screen treats documentation
     ranges as internal. Cause: the test used a non-public address as its
     public example. Fix site: the test address.
     Response bound. Decision (maintainer, in session): keep the SDK bounds,
     the 60 s whole-request ceiling plus the 16 MiB SSE event limit; a plain
     JSON response stays without a byte limit. Authorization responses are
     read through `read_bounded_body`.
     Authorization redirects:
     `::authorization_redirects_stay_inside_destination_policy` (C5, 4
     passed; written after its code, no RED): a discovery `GET` follows a
     redirect to an allowed destination; a hop to the metadata address fails;
     a `POST` and a no-follow request return the redirect and the target
     counts no further request; a redirect loop ends after six requests;
     production refuses the first destination before any request.
     Foreign credentials: scenario 3's journey (C3) shows a second tenant
     cannot use the first tenant's client identity; the read runs under the
     tenant's row-level security and the secret opens only under that
     tenant's key context.
     Name resolution: `::a_name_is_screened_by_its_resolved_addresses` (C5,
     3 passed; existing `ScreenedHttp` behavior, no RED) refuses a name
     resolving to loopback in production, allows it only at the allowlisted
     origin and refuses an unresolvable name. Behavioral status: PASS.

## Verification owners and runners

Use existing registry/WyrdTestServer journeys, wyrd-mcp protocol fixtures and secure
outbound-client tests; keep pure normalization negative tests credential-free.
Existing relevant lanes: `mise run test:wyrd`, `mise run test:bifrost:journey:mcp`,
`mise run py:test:integration`, `mise run ts:test:integration` and
`mise run test:rust-sdk:journey`, scoped to the new assertion owners during work.
No new test names/selectors are assumed; record them before RED. Run
`mise run fmt`, `mise run lints`, `mise run check:deps`,
`mise run check:tenant-isolation`, `mise run codegen:check`, plus Python
format/lints/typecheck and TypeScript typecheck/N-API check for changed projections.

## Remediation TASK-001-R1 evidence

Commits `704cebdd0` (boundaries, helper rustdoc) and the following fixture
commit on `change/verdict-response-mapping`. Commands run sequentially.

- **R1.1 Authority remains bound (FIND-TASK-001-1): PASS.** Assertions:
  `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/external.rs`
  `external::pg_tests::a_changed_authorization_server_never_receives_the_client_identity`.
  The `Protected` fixture names a second, internally valid authorization
  server once the first one's metadata has been read. The first use succeeds
  with `integration-token-1` from the selected authority and the second
  authority received no token request; after revocation, reconnecting
  discovers only the second authority, two uses fail with `UpstreamFailure`,
  the second authority still received nothing and only one token was issued.
  Command: C1 with this test name. RED (before production change):
  `UpstreamFailure { "external MCP authorization failed: Client credentials
  error: Token exchange failed: Server returned error response:
  invalid_client" }` at the first use, the answer of the second authority's
  token endpoint to the delivered identity. GREEN: 1 passed; all five
  `external::pg_tests` passed (ordinary protected flow included); C5 4 passed.
  Fix: `ExternalMcp::authorization` resolves metadata once and runs the SDK's
  own `set_metadata`, `validate_client_credentials_metadata`,
  `configure_client_credentials` and `exchange_client_credentials` on it,
  replacing `OAuthState::authenticate_client_credentials`, which rediscovers.
  No custom credential field, protocol fork or policy change.
- **R1.2 Provider rejection cannot disclose secrets (FIND-TASK-001-2): PASS.**
  The `Protected` token refusal now carries an `error_description` repeating
  the submitted secret and an `integration-token-N` marker. Assertions: the
  existing refusal loop of
  `external::pg_tests::a_protected_server_is_reached_with_its_own_integration_token`
  (`UpstreamFailure`, text holds neither marker). RED:
  `assertion failed: !shown.contains(CLIENT_SECRET) &&
  !shown.contains("integration-token")`. GREEN: 1 passed. Logs: both tests
  with `WYRD_LOG=debug RUST_LOG=trace --no-capture` passed; the 2846 output
  lines contain no client id, client secret or token marker. Fix:
  authorization failures name the failed step (discovery, unusable token
  endpoint, no token issued) and drop the SDK/provider text; nothing logs it.
  Limit: the stable code is asserted as the `UpstreamFailure` variant.
- **R1.3 Selected authoring proof (FIND-TASK-001-3): PASS.**
  Diagnosis (fresh read-only diagnostician, before any fixture edit).
  Symptom: Rust `authoring.rs:867` and `:567`, Python
  `test_authoring_journey.py:971`: `sharing-policy-satisfied` Inconclusive.
  Evidence: `WYRD_AGENT_422_STRUCTURED_INVALID ... /$defs/Citation/
  additionalProperties, /$defs/Citation/required`. Cause: since `695295a06`
  a `verdict` check with a workspace and `fs.read` had to cite only
  `{"reference"}` values its evidence tools issued; the scripted judges wrote
  `{slot, locator}`, and no reference exists for `report`, a prompt input.
  Fix site: the citation contract, not the fixture alone.
  **Maintainer decision in this session** (overrides the remediation's "no
  new product behavior" line; owner text updated in
  `architecture/wyrd-design.md`): a judge cites a source bound into its own
  prompt directly, a citation may carry a `quote` highlight the server
  validates, citations not accepted are sent back to the judge in one message
  within its turn limit, and `citations_required: true` is inconclusive when
  any supplied citation is not accepted. The existing report and policy
  citation assertions stay and now also assert the stored quote.
  Reuse: the Skald loop's schema-repair turn (new `review_output` callback
  beside the existing callbacks), the engine's citation classification
  (`citation_reasons`, shared by the engine and the reviewer), the host's
  `TenantEvidence::validate`, and `wyrd-loader` extraction units
  (`quoted`); no second validator or loop.
  Assertions and results:
  - Contract: `wyrd-spec` `a_citation_carries_its_quoted_highlight`,
    `a_reference_schema_also_cites_the_prompt_sources`,
    `a_reference_schema_cites_only_issued_references`,
    `whole_source_citation_omits_its_locator`; `wyrd-loader`
    `quoted_counts_exact_occurrences_at_the_location`. Pass.
  - Correction turn: `wyrd-skald-agent` `structured_output`
    `a_reviewed_answer_is_corrected_inside_the_budget`,
    `an_exhausted_review_returns_the_last_valid_answer` (RED observed, then
    13/13); `vala-verify`
    `check_agent_corrects_invalid_citations_in_one_message` (RED observed;
    one message lists every rejected citation by position and repeats no
    reference, quote or evidence text); `vala-verify` 127/127.
  - Journeys (C: the review's Rust command, `wyrd-ai`, `-P journey`):
    `test(/^authoring::/)` 7/7, including
    `authoring::multi_component_service_verifies_each_subject` (report
    citation `{slot: report, json_pointer: /text, quote: "Synthetic"}` and
    the policy `attachment_` lines citation) and
    `authoring::local_artifacts_reuse_and_keep_versions`,
    `authoring::pg_tests::definitions_register_all_kinds`;
    `verifier_building_blocks::` 31/31; `verify_in_real_time`,
    `support_desk`, `verifier_orchestration`, artifact, uploaded, hosted,
    deferred and gateway groups 120/122 before the last fixture fix, whose two
    tests are in the 31/31. `wyrd-mcp --test mcp` 56/56 (external journeys
    included). `wyrd-server --test integration`
    `pg_hosted_artifacts|pg_hosted_files|pg_github_delivery` 37/37;
    `wyrd-rust-examples --test finance_release` 1/1.
  - Python (`py:test:integration` body scoped to files):
    `cards/test_authoring_journey.py` (includes
    `test_multi_component_service_verifies_each_subject`,
    `test_local_artifacts_and_declaration_parity`, the declaration test),
    `test_verifier_building_blocks.py` 45/45, `test_support_desk.py`,
    `test_verify_in_real_time.py`, `test_verifier_orchestration.py`: pass.
    `test_required_citation_needs_every_reference_accepted` asserts the new
    required rule and that the optional form keeps the verdict;
    `test_citing_judge_is_asked_for_optional_whole_or_precise_references`
    asserts the correction turns are sent and the schema requires `quote`.
  - TypeScript (`ts:test:integration` body scoped to files):
    `authoring.test.ts` and `verifier-building-blocks.test.ts` 40/40;
    `support-desk`, `verify-in-real-time`, `verifier-orchestration` pass.
  Correction at journey tier: the sharing-policy judge on all three
  surfaces first quotes words the report lacks and corrects it when the
  citation is sent back; Rust `authoring::` 7/7, Python
  `cards/test_authoring_journey.py` 6/6 and TypeScript `authoring.test.ts`
  5/5 assert three judge calls and the recorded quote.
  Limits: a judge that never corrects spends its whole
  turn budget. A `pull_request` citation is not corrected in the loop. A
  prompt whose `response_format` is a handwritten schema keeps its own
  citation shape and cannot quote unless it declares `quote`. Out of this
  lane and not investigated further at the maintainer's direction: Rust
  `verification_capacity::` (3, hosted memory waiters never appear) and the
  saved-login/identity tests that need the identity service (8).
- **R1.4 Fixture panic contracts (FIND-TASK-001-4): PASS.** `# Panics`
  sections on `tests::production`, `tests::allowed` and `tests::endpoint` in
  `crates/wyrd/wyrd-server/src/mcp/external.rs`; source review.
- **Checks.** `mise run fmt`, `lints`, `py:format`, `py:lints`,
  `py:typecheck`, `ts:format`, `ts:lints`, `ts:typecheck`,
  `ts:napi:check`, `codegen:check` (TypeScript wire types regenerated for
  `Citation.quote`), `docs:check`, `check:deps`, `check:tenant-isolation`
  and `git diff --check` passed. Commits: `704cebdd0`, `216e1fabb`,
  `fb71c6fa8`, `ec86b7d27`, `f2b65fa90`, `9bd8dea89` and the journey correction commit after it. TDD: R1.1, R1.2, the
  Skald review turn and the Vala correction message were test-first (RED
  above). VIOLATED for the `quote` field and schema, loader `quoted`, host
  quote validation and the engine's required rule, written with their tests;
  the original redirect-handling violation stands.
