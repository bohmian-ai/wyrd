# TASK-003B domain review

## Subject and scope

Candidate `a7d3a037f7e3893780252ef540bffa29de831d0e`; destination
`9b31998b280ab1b28b57bde6c34aaec8dd0cb48f`; pinned source
`05fc05138a0a72d59a2fd9b96fae5e6e4ad6f285`; merge
`d85a22b8d34a6e0dd0faaa5647f67895a0811422`. HEAD matched the candidate
through inspection. Reviewed the destination delta, source delta and relevant
`--remerge-diff` hunks. This is the direct integration contract in TASK-003B,
particularly acceptance entries 2 and 4; no separate specification, historical
RED or benchmarks are required.

Assigned boundary: permission relocation, Card scopes and external ToolId;
boot/Cards/hosted callers; external MCP credentials through OperatorSecrets/KMS;
tenant and outbound boundaries, revocation and failure containment; the Operator
role fixture repair. Unchanged upstream features were traced where they meet
this integration, not reopened as a new feature review.

Authority read: repository AGENTS.md (no nested AGENTS.md found in these owner
trees), `changes/spec-driven-development.md`, `agent_docs/maintainer-style.md`,
TESTING.md; `architecture/wyrd-security-posture.md` Request principal,
Permission model, outbound destination policy, Tenant and data isolation and
Stored secrets; `architecture/wyrd-design.md` Mcp. CodeGraph was consulted before
source searches; direct reads filled source not returned by its capped results.

## Boundary coverage

| Assigned claim | Implementation and assertions checked | Assessment |
|---|---|---|
| Pure permission owner retains both upstream Card scopes and destination external-tool identity | `wyrd-spec/src/auth/permission.rs:400,568,957` retains operation/scope validation, general Card scope for Verifier invocation, and `tool_invoke(impl Into<ToolId>)`; `permission_scope.rs:273,578` compares exact tool identity and tests different Card UIDs, tool names, built-ins, All and wire round trips. Runtime `permission.rs:10,63,233` re-exports the contracts and retains grant-plus-every-ceiling checks, including an empty ceiling and a broad ceiling that cannot grant authority. | Source PASS; task records 35 spec and 2 runtime tests passing. |
| Boot registration keeps the ordinary Card declaration and new principal contract | `boot/mod.rs:2192` resolves the configured tenant and its SYSTEM principal through tenant SQL, commits that read, builds only Cards/Write/All authority, and uses ordinary `declare_card`. Remerge preserves this destination workflow while removing the retired principal constructor argument. `mcp/external.rs` journey `a_startup_registration_is_the_card_a_runtime_declaration_makes` reads the boot-declared Card through the SDK, asserts identical runtime declaration is IdempotentNoop, changed content conflicts, new version is declared, exactly two versions exist, and MCP read agrees. | Source/assertions PASS; included in the recorded external MCP 6/6 selection. |
| Card-scope changes survive hosted Agent/Prompt resolution and tool invocation | `hosted/blocks.rs:91,281,415` carries CardPermissionScope to TenantRegistry; `hosted/registry.rs:66` authorizes the executing Verifier before exact Agent/Prompt reads. Direct execution constructs the scope from the resolved target (`components/verification/service.rs:604`). Both-parent/remerge inspection shows Cards keeps upstream scope authorization and destination transform validation; blocks keeps both CardPermissionScope and McpSelection. `hosted/tools.rs:383,497` audits exact built-in/external invocation before dispatch. | Source PASS; task records hosted tools and real Agent-source journeys. |
| Exact external tool permission and source revocation prevent requests/content | `mcp/verification.rs:3031` journeys assert exact and All grants each produce a remote call; absent/wrong-tool grants produce zero extra calls, zero returned bytes and no remote text/image content. A later Mcp version refuses the old exact grant, and retained audit rows contain both allowed and denied decisions. `:3211` deletes the bound Card between two calls and asserts only one remote call, no bytes for the second, the original binding identity, and only one remote result in model messages. Replacement/rebinding journeys are also in the recorded source selector. The implementation re-reads the tenant registration before using a cached connection (`server/src/mcp/external.rs:376,415`). | Source/assertions PASS; recorded Agent-source/discovery selection 8/8. |
| Credential migration uses the common KMS without holding the tenant transaction during provider IO | ExternalMcp now receives `verification.operator_secrets().clone()` at `boot/mod.rs:1420`. `external.rs:539` lists only the tenant's connections, commits, selects an active Basic connection at the discovered exact issuer origin, then calls `OperatorSecrets::open`. `operators/secrets.rs:88,168` binds tenant, purpose, connection id, provider/name and secret version to the shared facade. That owner is byte-identical to pinned source. `WyrdTestServer` generates a file KMS key, calls production `build_kms` and starts production AppState; no old sealing-keyring bypass remains. | Source PASS; protected MCP journey exercises a real SDK credential write followed by this new opening path. |
| Protected external calls use integration credentials and remain tenant-isolated | `external.rs` journey `a_protected_server_is_reached_with_its_own_integration_token` creates the Basic credential through OperatorConnections, calls the independent MCP fixture, checks the presented bearer token, excludes the Wyrd machine key, asserts exact resource audience, excludes secret/token material from Cards and errors, and proves a second tenant cannot issue a token using the first tenant's identity. The changed-authorization-server test asserts the second endpoint receives no client secret. | Source/assertions PASS; both in recorded external MCP selection. |
| Startup and request failures retain their own containment boundary | `boot/mod.rs:1476` retains registration, then keyless stored-secret refusal. `refuse_unopenable_secrets` only inspects storage when KMS is absent; it does not decrypt all credentials or contact all MCP servers. With configured KMS, an external credential-open failure becomes the bounded upstream refusal at `external.rs:565`; it does not alter process readiness. Failed exchanges evict only the matching tenant/Card cached connection. The protected journey refuses token issuance twice, checks redaction, then resumes successfully with a fresh token. Existing `kms_boot_pg_tests::keyless_boot_refuses_only_when_ciphertext_is_stored` asserts secret-free acceptance and stored Operator/human-secret refusal. | Source PASS; recorded protected journey proves request recovery. The keyless test's execution is not separately claimed here. |
| Outbound and startup/runtime tenant policy survives integration | Destination logic is unchanged against the destination checkpoint. `registrations_stay_inside_their_tenant_and_destination` uses boot registration for one tenant and runtime registration of the same name for another, asserts cross-tenant not-found, isolated server counters, and zero redirect-target hits. Unit assertions in the external owner cover HTTPS, DNS address screening, exact private-origin allowance, metadata denial, and authorization redirect screening. | Source/assertions PASS; recorded external MCP journey selection covers the real server/remote boundary. |
| Renewal fixture repair preserves the denial and lifecycle assertions | Only the raw role operation drops `scope` at `pg_operator_connection_routes.rs:314`; `auth/access.rs:22` makes Operation a strict resource/action pair, while bindings own scope. The test still asserts operators:write denial and audit, foreign-tenant not-found, concurrent disable fencing, disabled status preserved by renewal, unchanged secret version, KMS outage refusal and no envelope write. No authorization or lifecycle assertion was weakened. | Source/assertions PASS; task records the focused connection-routes rerun passing after the fix. |

## Findings and evidence limits

No proposed blocking implementation defect or evidence-gap finding within this
assigned integration boundary. The changes reuse the shared permission and
stored-secret owners and preserve the destination's external-MCP behavior. In
particular, moving failure detection into a process-wide remote-MCP/KMS startup
probe would not be a justified correction to the reviewed per-call path.

Execution evidence available to this reviewer is the candidate-bound task
acceptance record, checked against actual selectors and assertion bodies. I did
not independently execute Cargo, Postgres or external-provider lanes, per the
orchestrator's constraint. The task records external MCP 6/6, Agent-source and
discovery 8/8, permission 35/35 and runtime 2/2; combined hosted/KMS/Operator
selection 41/44 followed by the repaired connection-routes rerun. The remaining
two Slack/PagerDuty live delivery smoke tests need live credentials and are not
the independent MCP authorization fixture or the migrated credential-open proof.

The keyless-boot source test and remote-KMS substitution/maintenance coverage are
existing source evidence, not newly executed domain-review results. The protected
MCP test proves the new facade wiring with file KMS, not every remote backend in
that particular journey. No requirement in this bounded integration requires
each unchanged backend to be repeated through MCP. Provider/token outage recovery
is executable in the protected journey; a KMS outage at this particular external
open site is supported by the shared owner and straight error propagation, not
claimed as a separately executed MCP outage scenario.

TDD and benchmarks are explicitly waived for this task. No source or task edits,
Git mutation, builds or tests were performed by this reviewer. Overall verdict
and independent finding validation remain with the orchestrator.
