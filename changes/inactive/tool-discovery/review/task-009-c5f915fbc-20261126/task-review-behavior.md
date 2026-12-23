# TASK-009 primary behavior review

## Subject and scope

Base: `e4267375016073e74462c74babf1c6be0b6b669a`.
Candidate: `c5f915fbcdbda461e997e9751a9779fdcdb12e3e`.
Reviewed actual cumulative Git diff. Approved contract: SPEC-tool-discovery revision 2, REQ-030–035; original task and C1–C9 local execution record frozen in `subject.md`. HEAD remained candidate at the end of inspection. This report does not alter source, requirements, task status, or implementation.

Read task-review skill, root contributor rules, maintainer style, Rust and agent-surface guidance, relevant workflow/testing sections, discovery spec/task, and accepted-run security authority. CodeGraph used before source tracing; its broad path query returned incomplete relevant coverage, followed by direct reads of the named owners. Navigation: public `WyrdMcpHandler::call_tool` → discovery envelope → existing `invoke_operation`; common `Catalog`; hosted `HostedTools::open` → `ToolSession::resolve` → three `ControlTool`s → selected catalog → existing `Dispatch::call` and delivery/record owners; actual provider adapters and session/journal reconstruction. Domain security, hosted concurrency/lifecycle, and cross-tier consumer/guidance expertise are separately assigned; their reports remain necessary for the final verdict.

## Requirement and scenario matrix

These rows establish primary coverage, not an independent final verdict over specialist-owned areas. Execution C1–C9 is the implementer record in the task; except the focused rerun below I did not independently execute those lanes.

| Contract / scenario | Implementation and actual assertions inspected | Evidence and primary result |
|---|---|---|
| REQ-030, scenario 1: compact public exposure and complete inventory | `mcp/discovery.rs::DIRECT`, `advertised`, `operations`; `mcp/mod.rs::get_tool/list_tools/call_tool`; MCP discovery journey exact ordered 10/11 list, fixed facade descriptors, hard-coded 71 existing operation inventory, browse/page, selected describe and invalid envelope cases. Public catalog preserves current descriptors, not source-worktree-only additions. | C1/C6; PASS for structural and journey assertions. Public authorization correctness also needs domain report. |
| REQ-031, scenarios 1–2: invocation and unchanged domain owners | `envelope` resolves visible ID/effect then `Catalog::validate`; `invoke_operation` retains typed domain adapters/context. No facade/probe enters operation catalog. Gateway descriptor visibility now per exact capability. Existing MCP investigation/query/verification/admin journeys route through the shared `connectivity::operation` helper and preserve domain readbacks. | C1; PASS on common dispatch structure; domain and lifecycle conclusions assigned separately. Earlier schema refusal/hidden writes are accepted design behavior, not regressions by themselves. |
| REQ-032, scenario 8: selected surfaces and instructions | Authority diff and `agent_docs/agent-surfaces.md` expressly remove automatic endpoint parity and describe fixed public/hosted projections and coarse generic-write approval. `guide` examples use the facade; discovery journey checks first-contact instructions and executes Bifrost examples. SDK/proxy consumers and generated/document projections assigned to repo specialist. | C5/C6/C7; PASS for inspected guidance and instructions, subject to repo specialist coverage. Maintainer-approved capacity-driver SDK test deletions are excluded from criticism. |
| REQ-033, scenario 3: fixed controls and authoring | `ToolSession::resolve` builds selected builtin/external catalog and returns precisely three fixed definitions, or none for empty selection; catalog is not embedded in instructions/schemas. `controls_are_fixed_and_an_empty_selection_exposes_none` checks exact definitions across 200 sentinels. `a_grown_catalog_leaves_the_prepared_request_unchanged` compares actual prepared messages/tools for 0 vs 200 added bindings and verifies provider receives searchable entries. | C1/C2 plus independent focused rerun below; PASS for exposure invariance and discovery reachability. External output-schema preservation separately reported by domain reviewer. |
| REQ-033–034, scenarios 4–5: connected evidence and exact selected execution | Python `test_a_judge_cites_a_prior_run_output_it_opened` records a real finished Run/Artifact then queued judge search/describe/invocation, checks every turn has three controls, selection, exact schema fields, original digest, issued unit references and accepted original-line citation. `Dispatch::call` retains underlying ToolId/Mcp Card, original arguments, recipient, digest/bytes and typed media; selected external security proof assigned domain specialist. | C1/C3/C7; PASS for inspected internal journey assertions and underlying delivery structure; external schema exception is specialist-owned. |
| REQ-034–035, scenario 6: input/selection/one charge/result limits | `ControlTool::answer` spends once before bounded envelope decode; invoke validates selected schema and calls existing dispatch without a second spend. Unit `every_control_request_spends_once_and_refuses_outside_its_selection` checks malformed, unselected, recursive, invalid nested and oversized input requests produce no extra operation record. `ToolBridge::resolve` still excludes code.run/fs.write/publish and controls. **Search/describe bypass result limit**, unlike underlying invocations. | C2; FAIL: BEHAVIOR-1 below. Concurrency/cancellation and task-spawn preservation separately assigned. |
| REQ-034–035, scenario 7: provider conversion and continuation seam | `every_tool_capable_provider_carries_the_controls` drives real Anthropic/Responses/Gemini adapters, inspects both requests and returned description/read content and exactly one underlying fs.read record. Session journal `a_continuation_rediscovers_a_lost_schema_without_replaying_effects` seeds actual reconstructed turns without prior description, asserts kept invocation/image and rediscovered same schema, describes twice but invokes once. This is deliberately Skald seam proof with counted tool doubles, not a new full Wyrd compaction implementation. | C2/C8 and C3 recovered publication proof; PASS for bounded continuation/adapters claim. Full accounting/compaction stays Experiment TASK-007 and is not demanded here. |

## Proposed blocking finding BEHAVIOR-1 — INCORRECT

**Requirement:** REQ-035: reuse existing argument/result limits. Task scenario 6 specifically includes oversized results. Applicable agent-surface guidance also requires bounded tool result size.

**Location:** `crates/vala/vala-verify/src/blocks/tools.rs` `ControlTool::answer` search/describe branches (around lines 1408–1465), `found` (1491–1494), and the three AgentTool result exits (1550–1570). Contrast `Dispatch::call` at1013–1045, which serializes through `Capped(max_result_bytes)` and refuses overflow.

**Starting conditions and trigger:** An ordinary selected tool catalog with more than a few tools, session `max_result_bytes=1024`, and model `wyrd_search_tools {"query":"sentinel","limit":20}`. These exact supported session bounds and request already exist in `blocks_agent.rs::a_grown_catalog_leaves_the_prepared_request_unchanged`: `limits()` at163–169 sets 1024 bytes; `SentinelToolset` passes those bounds into the actual session; the test asserts 20 full sentinel summaries reach the provider. A single registered external tool with a large description/input schema similarly exceeds the production default64KiB through `wyrd_describe_tool` because HostedTools carries upstream descriptions/schemas without a matching discovery-result bound.

**Expected:** Discovery responses obey the same session result-byte ceiling as invocations, refuse oversized results clearly, retain one request charge, execute no target, and preserve exact in-bound schemas. Do not truncate a schema into an apparently valid but different contract.

**Actual:** Search/describe construct `Answer::Found(Value)` and return it directly to the model/history. Only `Answer::Called` has passed through the existing capped result path. Page count and query length bound item count, not serialized byte size. No outer Skald consumer adds the session byte bound.

**Proof:** Independent command run at candidate:

```text
mise exec -- cargo nextest run --locked -p vala-verify --test integration -E 'test(=blocks_agent::a_grown_catalog_leaves_the_prepared_request_unchanged)'
Nextest run ID 18bbf8e7-9f6f-4428-82b0-5d229169ea26
1 passed; 29 skipped.
```

This existing test positively asserts delivery of all20 entries under a1024-byte cap. Independently calculating compact JSON from its exact asserted fixture fields gives a **2151-byte lower bound excluding the cursor**. This is a source-derived size calculation, not an instrumented runtime byte measurement; the test run independently establishes that the oversized full page is actually delivered. Existing unit negatives test oversized inputs, not oversized discovery outputs.

**Consequence:** The new metadata path bypasses an explicit per-result resource boundary and can grow provider history with schemas/summaries above the configured ceiling. This directly affects the catalog-growth outcome this task serves.

**Smallest correction boundary:** Enforce existing session result-byte limits for locally answered search and describe results at their shared hosted control/delivery owner. Reuse the existing capped serializer/error behavior rather than another allowance/accounting system or an executable registry. Add focused tests for an oversized search page and oversized selected schema/description, asserting no result above the ceiling reaches a provider, exactly one request is spent, no underlying tool runs/is recorded, and a subsequent in-bound discovery answer remains exact. Adapt the growth fixture's configured result budget or requested page size so its structural exposure proof operates within the enforced bound; retain the growth assertion itself.

## Verification limits and handoff

No production/test implementation files changed. No broad suites, live provider, live GitHub proof, benchmark, merge, commit or staging. Frozen source remains candidate. C1–C9 recorded totals are not represented here as independently rerun results. BEHAVIOR-1 needs fresh validation; output-schema preservation and task-local permit propagation must be reconciled from the assigned specialist reports before acceptance. No other primary blocking finding retained.
