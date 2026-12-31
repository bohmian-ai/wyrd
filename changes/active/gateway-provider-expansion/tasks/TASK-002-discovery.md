---
id: TASK-002
kind: implementation
status: complete
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-003, REQ-005, REQ-009, REQ-010]
depends_on: [TASK-001]
---

# Select and invoke a verified combination

[Phase 2](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

Use TASK-001’s eligibility decision for the first HTTP discovery consumer.
Extend wyrd-spec and GatewayInvocation alongside routes/models.rs. Register
the standard authenticated read in wyrd-server routing and served OpenAPI.
Keep raw-key inference middleware and native lists unchanged. No additional
client wrappers, persistence, live probes or second capability table.

## Acceptance

1. Call GET /v1/gateway/capabilities with a scoped token and no admin role.
   Select the exact advertised Anthropic streamed tool combination and
   complete TASK-001 using its returned address and options. Inspect the
   response against REQ-002 including revision, limits, modalities, combined
   feature support, refusals, unknowns and payer. Distinguish dated estimates
   from charges and unknown prices. No balance, private terms or secrets.
2. Page two distinct grant sets, exercising default 50, maximum 100,
   deployment/model ordering and cursor continuation. Compare exact visible
   sets and audited checks. Hidden and missing exact filters give identical
   empty results. Open deployments invent no inventory. Exercise authorized
   exact native lookup with unknown features. Reject raw keys and malformed
   cursors or filters. Verify native list clients still parse unchanged data.
3. Change a grant between pages and before invocation. Recheck the actual
   request for primary, policy fallback and explicit override. Capture all
   receivers including a healthy target missing a required option. Refuse
   when none qualifies. No denied traffic, downgrade or inferred combination.
4. Measure authenticated page through response with StatementCapture at 1
   and 50 targets including denials. One HTTP request, zero warm SQL, remote
   waves, Bifrost or supplier reads. Concurrent cold and invalidated reads
   share one load per resource with size-independent statements and waves.
   Run large-seed EXPLAIN on affected cold reads for indexed access without
   sort or full scans. Exclude only initial key exchange from page cost.
5. Verify published OpenAPI and gateway guide against actual inputs,
   response and stable errors. Preserve existing stock-client key exchange.
6. Keep Jev discovery limited to existing keyed operations. At integration
   extend test_gateway_jev.py coverage from jev-latest to the required
   jev-1.16.0 for native SystemOne and constrained Chat. Inspect the
   unqualified upstream ID, unchanged answers and refusal of streaming.
   Retain existing alias coverage without duplicating the policy suite.

7. Execution record. Original base `87de7954b3`; `main` at `63ef461d14` is
   merged. Tested code revision `d72028dce4`; later commits change this file only.
   - **Design.** One table in `wyrd-spec` holds the reviewed model facts and
     verified combinations; routing and discovery both read it. Refusals come
     from running the gateway's own request check on one small body per feature
     combination. `Wire::dialects` alone decides which dialects a deployment
     accepts, for calls and discovery, and `GatewayTenantSnapshot::inventory`
     alone lists a tenant's models. The route is mounted in `wyrd-server`
     outside the tenant prefix, behind access-token authentication.
   - **Secrets.** Loading a tenant snapshot no longer opens or queues a managed
     secret. The first call or background reload that uses the snapshot
     prepares its secrets once; `GatewaySnapshots::metadata` serves discovery
     the same snapshot without doing so.
   - **Item 1.** `test_openai_client_finishes_a_streamed_anthropic_tool_turn`
     picks its model by the advertised combination, checks supplier, revision,
     payer, limits, modalities and a refusal, then completes the turn.
     `rates_disclose_dated_estimates_and_withhold_workspace_terms` checks a
     fetched catalog price exactly (components, units, currency, revision,
     fetch time) beside a workspace price and an unknown one.
     `reviewed_and_unreviewed_models_differ_only_by_their_facts`,
     `listed_dialects_are_the_accepted_ones` and
     `verified_combinations_are_never_refused` tie the answer to routing.
   - **Item 2.** `test_two_users_page_only_the_models_they_may_invoke` pages
     two grant sets and refuses raw keys and malformed queries.
     `gateway_capabilities_page_by_fifty_up_to_a_hundred`,
     `gateway_capabilities_disclose_only_invokable_models` and
     `gateway_capabilities_filter_refuse_and_audit` cover page sizes, order,
     cursors, private names and prices, identical empty filters, open
     deployments and the exact audited decisions.
     `gateway_api_keys_remain_rejected_outside_ingress` refuses a raw key that
     ingress already exchanged.
   - **Item 3.** The paging journey revokes the grant between pages, then
     refuses the call. `test_fallback_never_reaches_a_denied_or_incapable_model`
     covers policy fallback. `test_fallback_override_replaces_the_policy_but_not_its_limits`
     moves the same throttled call to the policy's model, then to the
     override's, then to neither when the override names only an incapable and
     a denied model.
   - **Item 4, budget.** Whole HTTP requests are captured at 1 and 50 visible
     models beside as many denied. Warm: no SQL. Eight cold pages: one
     authority read, one snapshot read and no other query, or one more shared
     policy read on a deployment that sells plans. `require_seats` reads
     nothing where none are sold. No request reaches the supplier.
     No cold, warm or invalidated request, nor a background reload, queries
     Bifrost; a real Bifrost read over HTTP shows the same count would see one.
   - **Item 4, invalidation.** `callers_racing_an_invalidation_share_one_load`
     races eight callers with changes heard through the server's own
     listeners: a changed inventory costs the pages nothing and the background
     one load; a revoked grant costs the callers one shared read.
     `a_cold_load_overtaken_by_a_change_is_repeated_once` holds a cold load on
     a table lock while a change commits: at most that load, its successor and
     one background reload.
   - **Item 4, secrets.** `cold_discovery_opens_no_managed_secret` counts a
     remote key service's decrypts: eight cold pages over a granted and a
     denied managed credential add none, and the first call adds one each.
     `gateway_capabilities_leave_managed_secrets_sealed` shows the same with a
     local key.
   - **Item 4, plans.** `gateway_capabilities_cold_load_uses_indexes`: beside
     20,000 rows of another tenant in the credential, deployment and pricing
     tables, and the policy rows of 20,000 other tenants, all six reads were an
     ordinary `Index Scan`: one of each of those tables and three of
     `gateway_policies` (fallback, governance, capture). The test requires an
     indexed read at every table node and allows any index scan type.
     `the_load_reads_only_its_tenant_through_indexes`: beside 40,000 rows of
     other tenants in six of its tables, and 2,000 in the revision table, the
     authority read uses bitmap heap scans fed by an index on those six and an
     `Index Scan` on the revision. Neither sorts or scans a table in full.
   - **Item 5.** `capability_discovery_publishes_its_typed_contract` checks the
     page, the options and every named error code, now including
     `WYRD_AUTH_400_BAD_TOKEN_FORMAT` and `WYRD_AUTH_402_SUBSCRIPTION_UNPAID`.
     The unpaid-workspace journey refuses a member's discovery with that 402
     and still serves an administrator. The gateway guide has "Find a model for
     your request".
   - **Item 6.** The native and Chat Jev journeys run for `jev-latest` and
     `jev-1.16.0`. `test_native_systemone_never_streams` answers a native
     request, then refuses the same one with `stream` before Jev; Chat streaming
     is refused too. `test_jev_discovery_lists_only_keyed_questions` covers
     discovery.
   - **Commands on `d72028dce4`, all exit 0.** Under Postgres
     `wyrd-server-gateway --lib` (116) and `wyrd-testing --test gateway`
     `discovery::` (6); `mise run dev:test -- wyrd-gateway 'all()'` (123);
     `mise run py:setup`; `test_gateway_openai_client.py` (29); Clippy over
     `wyrd-gateway`, `wyrd-server-gateway` and `wyrd-testing` with all features
     and targets; `fmt:check`, `lint:workspace:governance` on `63ef461d14`,
     `py:lints`, `py:typecheck`, `docs:check`;
     `git diff --check origin/main HEAD`.
   - **Commands before the latest merge, all exit 0.** `mise run dev:test -- wyrd-spec
     'test(/^gateway::/)'` (25 passed), `-- wyrd-gateway 'all()'` (122); under
     Postgres `wyrd-server-gateway --lib` (116), `wyrd-sql --lib` authority
     tests (2), and `wyrd-testing --test gateway` without Vault (33, of which
     `native::` 5 and `discovery::` 6) and `test:gateway:vault:inner` (2);
     `mise run test:principals:integration`; the served contract with the
     unpaid-workspace journey (32); `mise run py:setup`;
     `test_gateway_openai_client.py` (23) and `test_gateway_jev.py` (35);
     Clippy over the six affected crates with all features and targets;
     `fmt:check`, `lint:workspace:governance` on `f737621c43`, `check:deps`,
     `codegen:check`, `py:lints`, `py:typecheck`, `docs:check`;
     `git diff --check`. The tested commit adds only a lint attribute to the
     gateway test harness over `f6a9166160`; the `wyrd-testing` Clippy, format,
     governance, gateway and Vault lanes ran again with it, the others on
     `f6a9166160`. They were not repeated on `d72028dce4`.
   - **Falsification.** Loading discovery's snapshot as a call does failed
     `cold_discovery_opens_no_managed_secret`. Ignoring the authorization
     verdict failed the disclosure, filter and size-independence tests before
     this round. Other tests were not mutated.
   - **Baseline.** No base run was made and no failure was attributed to the
     base.
   - **Limits.** Suppliers, the price catalog, the key service and the billing
     authority are local mocks. Model limits come from supplier documentation
     read on 2026-12-31. Jev token limits are reported unknown, and native
     Anthropic Messages lists no verified combination. The guide's Python
     sample was not run.

## Verification

Run server PG capture, invalidation and EXPLAIN checks, Rust gateway HTTP
for raw denials, and the Python OpenAI lane using openai.OpenAI.get
with a scoped token. Run test:principals:integration for served OpenAPI
and verify the guide. Include tests/integration/test_gateway_jev.py for
item 6. Reuse TASK-001 stream edge proof. Later bindings supply their
own discovery evidence on the integrated gateway.

Apply shared file and Clippy caps, open baseline and evidence rules.
