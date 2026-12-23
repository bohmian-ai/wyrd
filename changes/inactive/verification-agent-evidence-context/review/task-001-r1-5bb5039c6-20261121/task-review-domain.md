# TASK-001 R1 security closure review

Reviewed original base `958d367f31700be3a896d9f12a17770afe77a211`, prior candidate `005fe6dde788ddd8364d5f294b5cbba0ee59655a`, and immutable candidate `5bb5039c6f36a50b5c0a0f1a33d0885094a3e02a`. The latest diff is `git diff 005fe6dde 5bb5039c6`; unchanged prior evidence is retained where the security dependencies are unchanged. The approved original contract is revision 6 REQ-011/012. Prior findings and correction boundaries are in the preceding review directory. Current authority/input hashes and assignments are in [subject.md](subject.md).

This specialist checks FIND-TASK-001-1 and -2 and the affected token/credential paths. Citation behavior, authoring closure and helper panic documentation belong to the other assigned reviewers. The current uncommitted packet and architecture are supplied authority and were not modified. Root/SQL AGENTS, spec-driven development and execution guidance, TESTING, maintainer style, error guidance, and the owning outbound-security section govern this scope. CodeGraph was used before source inspection; its query did not return the external test source, so the missing exact fixture/assertion bodies were read directly.

## FIND-TASK-001-1: closure supported

`ExternalMcp::authorization` (`wyrd-server/src/mcp/external.rs:428–473`) calls `resolve_metadata` once, chooses the tenant identity for that result's token-endpoint origin, and puts the same metadata into the manager with `set_metadata`. It then calls the official SDK's `validate_client_credentials_metadata`, `configure_client_credentials`, and `exchange_client_credentials`. No later discovery is inserted between selection and delivery.

I checked these operations in locked rmcp 3.3.0 `transport/auth.rs`: `set_metadata` at 1409 retains the supplied metadata; `configure_client_credentials` at 3005 uses its `token_endpoint` to configure the token client; `exchange_client_credentials` at 3069 uses that configured client, the Card scopes, and required resource parameter. These are the same SDK steps the former convenience method performed after its redundant discovery (`authenticate_client_credentials` at 3928 onward). Wyrd has removed the extra discovery rather than reimplementing the protocol. The constructor does not perform hidden discovery.

The changed-authority fixture (`wyrd-mcp/tests/bifrost/mcp/external.rs:190–350`) advertises the first authorization server until its metadata is read, then advertises a second internally valid server at a different origin. Its second token endpoint records every token request. The registered-call journey `external::pg_tests::a_changed_authorization_server_never_receives_the_client_identity` at 928 declares through the public Cards SDK against a booted server/Postgres, stores the tenant connection through the SDK, and calls the real registered owner. It asserts the first authority issues the integration token and the second receives zero token requests. After revocation, reconnecting has no identity for the newly advertised authority, fails explicitly twice, still sends nothing there, and issues no additional token.

This proves the selected identity remains with the metadata that selected it; it does not silently authorize an identity for another origin. Existing tenant connection storage/query/envelope context and screened destination/POST redirect rules are unchanged. No new credential schema, network exception or SQL capability was introduced.

## FIND-TASK-001-2: closure supported

All initial discovery, token-endpoint parsing, grant validation, client configuration and token-exchange errors in `authorization` now become static step descriptions. Raw SDK/provider messages are discarded before reaching `upstream`. The mapping returns the existing `UpstreamFailure` error and does not log the discarded source. Secret-open failures likewise use the existing static message. Thus the original standard OAuth `error_description` reflection path no longer reaches Wyrd's public error through the initial grant.

The existing `Protected::token` fixture now includes the submitted client secret and an `integration-token-N` marker in a standard `invalid_client` refusal (`external.rs:357–384`). The registered protected-call journey's refusal loop (`:864–884`) checks explicit `UpstreamFailure` and checks the rendered error contains neither marker. It then proves issuance/session recovery and foreign-tenant denial. The assertion therefore exercises the specific adversarial response the prior fixture omitted.

The approved supported client-credentials flow has no refresh token; its expired/revoked session is discarded and the next use reacquires. This remediation does not add another grant, token store, or refresh protocol. Resource, scopes, typed protocol results, credential storage, caller-token separation, destination screening and cancellation remain with their existing owners. No new material defect was found in the changed security boundary.

## Execution evidence and limits

The original task's R1.1/R1.2 records supply expected RED, focused GREEN and a 2,846-line tracing check with no client ID/secret/token marker. The reported full MCP 56/56 includes the external journeys. These are implementation records, not fresh execution claimed by this specialist.

Fresh focused execution against the immutable candidate: both exact journeys **PASS**, one selected test each, through this sequential command:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && WYRD_LOG=debug RUST_LOG=trace cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(=external::pg_tests::a_changed_authorization_server_never_receives_the_client_identity)' --no-capture && WYRD_LOG=debug RUST_LOG=trace cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(=external::pg_tests::a_protected_server_is_reached_with_its_own_integration_token)' --no-capture"
```

Repository Postgres migration/idempotence proof passed first. The changed-authority journey passed in 1.508 s (run `1aa43fc1-edb5-4399-92b1-4ac4d142ebd0`) and the protected-token journey in 2.035 s (run `3d8d536a-0956-4ad8-bf8b-77be1102bdbd`); the command exited 0. Captured tracing had 2,830 lines. A marker-count check read the fixture constants without printing their values and found zero client-ID, client-secret or `integration-token` occurrences. The local scratch log is `/tmp/task-001-r1-security-review.log`; this report records the observation rather than treating the temporary log as a durable review artifact. No overlapping Cargo command ran during this specialist's lease.

The original authorization-redirect TDD violation and the separately disclosed citation TDD violations remain process history; closure of these security defects does not erase them. No source, architecture, task, generated output, commit or deployment was changed by this review. Broader unchanged security areas, live third-party services, and unsupported grant types were not requalified.
