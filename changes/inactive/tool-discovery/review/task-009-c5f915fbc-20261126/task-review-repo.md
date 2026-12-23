# TASK-009 repository and maintainer boundary review

Base: `e4267375016073e74462c74babf1c6be0b6b669a`  
Candidate: `c5f915fbcdbda461e997e9751a9779fdcdb12e3e`  
Contract: SPEC-tool-discovery revision 2, particularly REQ-032 and shared ownership in REQ-034. The local spec/task and authority identities are fixed by `subject.md`.

## Scope and authority

Reviewed shared descriptor/search/schema ownership, cross-tier dependency rules, changed public documentation and contributor guidance, runtime-derived schemas and served-contract assertions, and affected Rust/Python/TypeScript fixture consumers. Security and hosted lifecycle are separately assigned; this report does not duplicate their conclusions. Read root and nested Python, TypeScript and documentation AGENTS, relevant architecture Agent/MCP sections, `agent_docs/{index,rust,maintainer-style,agent-surfaces}.md`, testing references and current workflow. Used CodeGraph before source navigation, followed by exact cumulative diffs and relevant source/assertions.

The implementation changes are committed; local spec/task/proof and unrelated dirty workflow/skills remain outside the code diff. HEAD remained the candidate at the final source check. No source, tests, packet authority or implementation evidence was edited.

## Boundary coverage

| Boundary | Evidence inspected | Assessment |
| --- | --- | --- |
| Shared mechanism and execution owners | `skald-tool/src/discovery.rs` Catalog/Entry/Search, `wyrd-spec/src/discovery.rs`, public `mcp/discovery.rs` operations/advertised/search/describe/envelope, Vala selected catalog construction and Dispatch references | One shared metadata/search/schema mechanism with boundary-specific projections. Public catalog reuses domain descriptors and typed adapters; hosted catalog maps to the existing selected Dispatch indices. No additional executable registry, login or self-HTTP runtime. New jsonschema dependency is on the existing runtime tool owner; `wyrd-spec` remains pure contracts. |
| Catalog growth and bounded search | Catalog binary exact lookup, deterministic ranking and cursor fingerprint, 5/20 page bounds, query bound; `search_ranks_deterministically_and_pages_everything`, `search_refuses_foreign_cursors_and_bounds`, `validation_names_paths_not_values` | Assertions exercise full pagination, exact/word matches, visibility changes, limits/cursor refusal and sanitized selected-schema errors. Workspace jsonschema has default features disabled; no new network dependency is enabled. Lifecycle interpretation is assigned to invariant reviewer. |
| Journey-selected public surfaces and authoring | Candidate AGENTS and `agent_docs/agent-surfaces.md` changes, `architecture/wyrd-design.md` Agent and verification projections | REQ-032 is implemented: HTTP does not imply blanket CLI/MCP/SDK convenience parity; explicit existing promises and shipped-surface journeys stay. Exact direct shortlist, on-demand default, generic-write host approval limitation and selected-vs-exposed distinction are documented. Current dirty workflow/skill text already expresses streamlined planning; candidate did not overwrite it. |
| User and agent instructions | `reference/mcp-tools.md`, `reference/agent-tools-and-authorization.md`, `docs/public/llms-full.txt`, MCP guide changes | Public reference identifies 10/11 tools and invocation envelope, exact-schema inspection and facade refusal reasons. Hosted reference explains fixed controls, empty selection, qualified external names, once-per-control charging and underlying identity. Guide examples route on-demand reads through envelopes. No unmeasured token/latency claims introduced. |
| Runtime schemas and contract projections | New serde/schemars contracts, MCP descriptor generation and `every_tool_schema_is_accepted_by_common_tool_callers`; changed `pg_openapi_contract` assertions | Schemas derive from contracts; no committed JSON schemas or new language facade conveniences. Served tool-call assertions preserve built-in/external ToolId arms and mcp_card field. C6 records codegen/docs checks; C9 records 28 served-contract tests. |
| Rust/Python/TypeScript consumers | Rust `tool_call` and PolicyDesk, Python conftest routed/judge scripts and upstream provider fixture, MCP-framework refusals, TS support assistant and hosted/verifier assertions | Consumers invoke exact selected IDs via wyrd_tool; language test boundaries remain real SDK/server journeys. Python added real Run/Artifact discovery/describe assertions. Existing language domain assertions remain, apart from schema-layer refusal projections allowed by selected-schema validation. No Python/N-API production binding changes need additional exports or authored stubs. |
| Verification records | Original task C1-C9 and matching actual test/assertion changes | Recorded affected real-server and language journeys support this boundary. TypeScript earlier 37/38 run failed on the explicitly removed capacity-driver test; final 34/34 verifier run plus unchanged hosted assertions from that earlier run are not misrepresented here as a newly rerun combined suite. No local runtime reruns were performed by this specialist. |
| Mandatory source documentation | New shared catalog test helpers | Narrow mandatory rustdoc violation proposed below. |

The maintainer explicitly approved deletion of the SDK capacity-driver call-boundary and heap-capture tests. That scope decision is retained; no benchmark, replacement profiling tests, blanket SDK parity or new smoke harness is requested. Drivers and capacity owners stay in place. No separate supported-use regression was established from those deletions.

## Proposed finding REPO-1 — undocumented new shared-catalog test helpers

Classification: **VIOLATION** (mandatory repository documentation gate; no runtime defect claimed).

Authority: `AGENTS.md:158–160` requires rustdoc on every new or changed Rust item and says missing rustdoc blocks merge. `agent_docs/rust.md:233–241` explicitly includes private helpers and test helpers. This is an explicit gate, not an optional style preference.

Locations: `crates/skald/skald-tool/src/discovery.rs:329` (`entry`), `:348` (`catalog`), and `:371` (`ids`). The entire module is new in the immutable diff. These three helpers have no rustdoc. `catalog` additionally calls `expect` on its fixed unique-ID fixture without documenting that invariant in a `# Panics` section.

Starting condition and trigger: a maintainer reads or changes the newly introduced shared catalog test fixture used by ranking, paging, cursor and argument-validation tests. Expected: each new helper documents its fixture/workflow role, with the named panic invariant where applicable. Actual: the fixture constructors and projection helper are undocumented despite the explicit gate. Evidence is the exact source at those lines and its new-file diff; compilation/clippy success does not establish this repository documentation requirement.

Consequence: candidate does not satisfy the mandatory Rust documentation merge rule. The finding does not imply incorrect catalog behavior.

Smallest correction: document only these new helpers beside their definitions: the common strict input shape/source group fixture, the fixed catalog's purpose and unique-ID panic invariant, and the page-ID projection used for ordering assertions. Preserve behavior and existing assertions; no production or test-logic change is needed. Verify by focused content review and ordinary formatting if required. Do not create another runtime suite or expand this into unrelated documentation cleanup.

## Limits

This specialist independently inspected source and actual assertions and checked `git diff --check`; it did not rerun builds or journeys. C1-C9 results are implementation records, not executions performed by this reviewer. Final acceptance and any retained finding require fresh independent validation. No other blocking finding is proposed within this assigned boundary.
