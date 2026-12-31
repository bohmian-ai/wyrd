---
id: TASK-002
kind: implementation
status: review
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

7. Execution record. Base `87de7954b3706`, tested code revision
   `cb41b9e8b0`. Later commits change this file only.
   - **Design.** One table in `wyrd-spec` holds the reviewed model facts and
     verified combinations; routing and discovery both read it. Refusals come
     from running the gateway's own request check on one small body per feature
     combination, so there is no second list. The route is mounted in
     `wyrd-server` outside the tenant prefix, behind access-token
     authentication only.
   - **Item 1.** `test_openai_client_finishes_a_streamed_anthropic_tool_turn`
     now picks its model by the advertised combination, checks supplier,
     revision, payer, price basis, limits, modalities and a refusal, then
     completes the turn. `reviewed_and_unreviewed_models_differ_only_by_their_facts`,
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
     runs policy and override fallback: the throttled primary is the only
     delivery, and the incapable model is refused as the primary.
   - **Item 4.** `capability_pages_read_memory_from_authentication_to_answer`
     captures whole HTTP requests at 1 and 50 visible models beside as many
     denied: no SQL warm or while reloading, the changed inventory afterwards,
     one authority read, one snapshot read and no other query across eight cold
     pages at either size, and no request at the configured supplier.
     `gateway_capabilities_read_memory_at_any_size` requires one shared load
     with identical statements at both sizes.
     `gateway_capabilities_cold_load_uses_indexes` explains that load beside
     20,000 rows of another tenant: index reads only, no sort.
   - **Item 5.** `capability_discovery_publishes_its_typed_contract` and the
     route inventories check the served document. The gateway guide gained
     "Find a model for your request".
   - **Item 6.** The native and Chat Jev journeys run for `jev-latest` and
     `jev-1.16.0`, including refused streaming.
     `test_jev_discovery_lists_only_keyed_questions` covers discovery.
   - **Commands, all exit 0.** `mise run dev:test -- wyrd-spec
     'test(/^gateway::/)'` (25 passed), `-- wyrd-gateway 'all()'` (122);
     `wyrd-server-gateway --lib` under Postgres (115); `wyrd-testing --test
     gateway` `native::` (5) and `discovery::` (1);
     `mise run test:principals:integration`; `mise run py:setup`;
     `test_gateway_openai_client.py` with `test_gateway_jev.py` (57), the
     former again after a type annotation (23); Clippy over the five affected
     crates with all features and targets; `fmt:check`,
     `lint:workspace:governance`, `check:deps`, `codegen:check`, `py:lints`,
     `py:typecheck`, `docs:check`; `git diff --check`. The last code commits
     changed only `discovery.rs`; its journey, the raw-key journey, Clippy on
     `wyrd-testing`, `fmt:check` and governance were rerun after them.
   - **Falsification.** Ignoring the authorization verdict failed the
     disclosure, filter and size-independence tests. Other tests were not
     mutated.
   - **Baseline.** No base run was made. `console_live_route_inventory` failed
     once because its list of unscoped routes lacked the new one; it now shares
     the inventory's list.
   - **Limits.** Suppliers are local mocks. Model limits come from supplier
     documentation read on 2026-12-31. Jev token limits are reported unknown,
     and native Anthropic Messages lists no verified combination. Tenant prices
     show only as `workspace_private`. The guide's Python sample was not run.

## Verification

Run server PG capture, invalidation and EXPLAIN checks, Rust gateway HTTP
for raw denials, and the Python OpenAI lane using openai.OpenAI.get
with a scoped token. Run test:principals:integration for served OpenAPI
and verify the guide. Include tests/integration/test_gateway_jev.py for
item 6. Reuse TASK-001 stream edge proof. Later bindings supply their
own discovery evidence on the integrated gateway.

Apply shared file and Clippy caps, open baseline and evidence rules.
