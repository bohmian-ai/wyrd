# TASK-009 domain review

Subject: base `e4267375016073e74462c74babf1c6be0b6b669a`, candidate `c5f915fbcdbda461e997e9751a9779fdcdb12e3e`; approved SPEC-tool-discovery revision 2, REQ-030–035. Subject identity and local document hashes are in `subject.md`. Candidate HEAD remained unchanged at completion.

## Boundary and method

Independently inspected public catalog visibility, direct/facade effect and argument dispatch, permissions, audit and tenant context; hosted selected identities, source revocation, external binding metadata and nested ToolBridge restrictions. Read approved requirements independently of task assertions. Read root AGENTS, agent docs/style/surface rules, workflow and testing references, relevant security accepted-run/tool boundaries, and the changed owning design sections. Used CodeGraph before tracing source; its broad queries returned incomplete slices, followed by exact ranges and actual cumulative diff. No production or task changes. No runtime execution performed in this specialist pass; C1/C2 are recorded implementer executions, not independently rerun here.

## Covered paths

| Boundary | Implementation and executable assertions inspected | Assessment |
|---|---|---|
| Compact public catalog and eligible writes, REQ-030 | `mcp/discovery.rs:128–250` assembles original descriptor owners, with exact existing admission predicates; search/describe use the same visibility filter at 368–439; `mcp/discovery.rs` journey checks 10/11 catalogs and complete inventory, hidden/recursive IDs and reason fields at 1035–1114 | Source and recorded C1 support the contract. |
| Effect/schema validation and unchanged domain dispatch, REQ-031 | `mcp/discovery.rs:450–476` refuses unknown/hidden and wrong-effect before validating selected schema; `mcp/mod.rs:304–510` obtains caller from trusted context and routes direct/facade into existing typed adapters. `gateway.rs` journey 379–470 verifies domain read 403 and cross-group denied write leaves policy unchanged. Existing verification journeys retain exact-resource/foreign-target refusal. | No security defect found. Under-scoped facade write early refusal and lack of domain audit are expressly accepted by the maintainer/design; not reported as a regression. |
| Hosted exact authority/identity, REQ-033–034 | Vala `tools.rs:682–747` keeps typed BuiltinTool/ExternalTool identity and pinned Card separately from display ID. Server `hosted/tools.rs:450–464` and `947–977` authorize exact tool before execution/upstream; accepted caller is retained by Invocation. External MCP `connection/registration` at 352–418 checks current tenant registration and exact UID even when reusing connection. | Selected name does not become permission. Existing accepted-run authority and independent current source checks are retained. |
| External refusal/pinning/audit proof | MCP verification journey `an_mcp_tool_source_calls_the_registered_server` at 3127–3283 checks actual remote call count, typed content, pinned UID/version, refusal with zero upstream calls and no source content, new-version grant refusal, retained allowed/denied audit entries. Following pin/revocation journey changes Card/catalog during an invocation and deletes pinned source before next call. Recorded C1 covers these converted facade consumers. | Credible retained real-server assertions for sensitive seam; no source-backed permission or tenancy defect found. |
| Nested execution and control exclusion, REQ-034 | Vala ToolBridge `resolve` at 1233–1250 admits only selected BuiltinTool values excluding code.run/fs.write/publish. Generic controls are absent from selected catalog, and cannot enter through bridge built-in parsing. Control invocation schema-validates before Dispatch. Tests at end of `tools.rs` check unselected and recursive controls execute no target and spend once. | No bypass found. Lifecycle/concurrency of newly spawned builtin tasks assigned to separate specialist. |
| Exact inspected schemas, REQ-033 | Hosted binding discards external outputSchema; describe gets a synthetic universal schema (finding below). | FAIL for available external output schema. |

## Proposed finding DOMAIN-1 — available upstream output schema is discarded

Classification: **MISSING**. Requirement: REQ-033, “Describe returns one selected tool’s exact description/input schema, available output schema”; owning `architecture/wyrd-design.md` Agent section likewise says exact schemas.

Location: `crates/wyrd/wyrd-server/src/verification/hosted/tools.rs:307–315` builds Remote from a discovered MCP Tool but retains no `output_schema`; Remote at 1313–1325 has no such field; `Remote::output_schema` at 1345–1347 always returns `{}`. Consumer: Vala `blocks/tools.rs:1450–1457` publishes that value as the selected definition’s output_schema.

Starting state/trigger: register/select a normal MCP server whose tools/list descriptor declares a nontrivial outputSchema (for example required numeric score), then have the hosted Agent call wyrd_describe_tool for the selected external tool.

Expected: the inspected definition carries that selected, attempt-pinned output schema. Actual: it reports `{}`, silently losing the available declared result contract. The model cannot inspect the output shape promised by progressive discovery. This is a supported MCP descriptor field, not hypothetical invalid input. Existing fixture has no outputSchema assertion, so the passing invocation proof does not detect this omission. It existed in the old eager adapter but the newly assigned inspect requirement makes preserving the available descriptor necessary now.

Smallest correction: preserve optional upstream output schema in the existing Remote binding and let its existing AgentTool::output_schema/ControlTool describe path return it (represent absence consistently with the optional definition field). Do not add a second registry or result validator. Add a controlled external-MCP hosted journey asserting describe returns the declared schema, stays pinned within the attempt, and describing executes no upstream tool. An owner-local assertion may additionally cover absent schema; no broad suite or production orchestration changes required.

Builtin descriptor projection also reuses only description/input schema, and its AgentTool returns a broad object schema. The concrete external omission above is sufficient and unambiguous; preserving already available builtin output contracts can be checked by the validator under the same owner correction without inventing new schemas for tools which never declared them.

## Limits

This is a bounded specialist report, not the overall acceptance verdict. Runtime counts are the task’s recorded evidence; independently checked source/assertions do not claim rerun results. No new benchmarks, source branch merge, source UI TASK-008 completion, live GitHub proof or Experiment contract revision is required by this review.
