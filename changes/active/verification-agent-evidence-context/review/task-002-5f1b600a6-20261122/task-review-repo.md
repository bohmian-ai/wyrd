# TASK-002 repository boundary review

**Review complete; proposed findings await independent validation.** The coordinator initially stopped discovery after detecting HEAD moving to `97925bd368ed87445c2427f4a61b1f873b736033`, then established documentation-only correspondence: the later commit adds the supplied spec/task files with unchanged initial SHA256 fingerprints, and its diff from the candidate across `crates`, `sdks`, `fixtures`, and `docs` is empty. The explicit reviewed candidate remains `5f1b600a656332403d2a8639998e25a6105d8c71`; supplied source, authority and evidence content did not change. The initial BLOCKED concern is withdrawn. All proposals below remain **UNVALIDATED**, pending the fresh validator; this specialist report does not issue the overall acceptance verdict.

Subject: base `12c424aeb439ed209a5df845d7bf772ad8410486`, candidate `5f1b600a656332403d2a8639998e25a6105d8c71`; supplied approved specification revision 8, REQ-010/013. Production source was inspected without modification. Findings below are proposals for independent validation.

## Coverage

Read the task/evidence, root and Python/TypeScript/docs AGENTS, `changes/spec-driven-development.md`, `TESTING.md`, `agent_docs/index.md`, Rust/style/agent-surface guides, and the Agent and tool-record authority sections. Used CodeGraph before tracing source. Inspected the actual cumulative diff, unchanged public export owners and package export map, authoring macros, Python registration and package/stub exports, typed call-record projections, existing SDK integration consumers, and changed tests.

| Boundary | Assessment |
| --- | --- |
| Agent source authoring | Native Rust canonical value, shared authoring macros, Python wrapper/registration/export/stub, TS native dispatch and fluent authoring fields all carry source selections. New language tests assert offline authored shape only. |
| Call-record wire shapes | `ToolCallRecord.tool` projects the same built-in/external identity union; `mcp_card` carries exact provenance. Python readback remains the existing JSON/dict conversion; TS uses generated wire shapes. Named public type projections are incomplete (REPO-1). |
| Shipped-language journeys | MCP/server journeys provide meaningful hosted source/permission/provenance proof. They do not exercise the new public SDK authoring-to-server-to-readback paths in Python/TS (REPO-2). Rust source authoring is a shared-client unit assertion; Rust hosted workspace journeys switch YAML fixtures. |
| Rust item documentation | Most new owners, fields, methods, tests and result-media changes have relevant docs. Three new `ToolId` trait methods have none despite the explicit item-level rule (REPO-3). |
| Tier placement | New PyO3 source class lives in Python SDK; spec types remain IO/async/PyO3-free. Existing client/native bindings delegate validation and behavior to shared owners. No new dependency, feature, per-tool Card or second recording pipeline in this diff. |
| Generated artifacts and checks | Generated TS projection changes correspond to new spec fields/types. No generator change was required. This reviewer did not execute Cargo/codegen/check lanes; mandatory gate results must be reconciled by the coordinator. |
| Docs | Human and machine docs both describe Wyrd catalog selection. New external authoring/readback shapes exist in source/stubs/generated types, but public reference prose remains focused on built-ins. Authority conflict below needs reconciliation. |

## Proposed blockers

### REPO-1 — MISSING: public named projections of the new tool identities/source

- **Locations:** `sdks/wyrd-sdk-rust/src/lib.rs:187`–197 (new source export and existing call-record export group); unchanged `crates/shared/wyrd-client/src/verify/mod.rs:51`–64; unchanged `sdks/wyrd-sdk-ts/wyrd/src/index.ts:278`–332; `sdks/wyrd-sdk-ts/wyrd/package.json:42` export map.
- **Authority:** REQ-013 requires changed public contracts consistently projected through Rust, Python and TypeScript. TASK-002 flow explicitly requires consistent ToolSource exports. SDK AGENTS requires public types through the public package, with no deep internals.
- **Trigger:** An SDK consumer wants to annotate a reusable source selection or inspect the external identity of a returned call record using the SDK package alone.
- **Expected:** Public SDK imports name the source and typed tool identity needed to consume this capability; Rust can match an external call and inspect its exact UID/upstream name without another tier dependency.
- **Actual/proof:** Rust re-exports `ToolSource` and `ToolCallRecord`, but neither `ToolId` nor `ExternalTool` is re-exported through the SDK or its shared-client public modules. The new enum's variants cannot be matched by name through `wyrd_ai`; consumers would need a direct `wyrd-spec` dependency or JSON roundtrip. TS generated `card-types.ts` declares `ToolSource`, `ToolId`, and `ExternalTool`, but the explicit root export list exports none of them; the package allows only `.` and `./otel`, so the generated file is not an exported package subpath. Python stubs do name these contracts.
- **Consequence:** The advertised first-class public typed readback/source contract has inconsistent accessible names across SDKs; external provenance cannot be structurally inspected in ordinary Rust SDK code using only the SDK dependency.
- **Smallest correction:** Export the new named public contract types from the existing SDK surface owners (including the built-in enum needed to destructure Rust's identity completely), and add minimal public-import/type-usage assertions. Preserve private transport ownership and generated-file ownership.

### REPO-2 — EVIDENCE_GAP: SDK source authoring and external readback lack language journeys

- **Locations:** `sdks/wyrd-sdk-python/tests/unit/cards/test_authoring.py:899`; `sdks/wyrd-sdk-ts/wyrd/tests/unit/authoring.test.ts:162`; evidence disclosure `changes/active/verification-agent-evidence-context/tasks/TASK-002-agent-tool-sources.md:99`–101. SDK integration searches contain no `ToolSource`, `tool_sources`, or `mcp_card` assertions.
- **Authority:** Root AGENTS Testing 1 requires real SDK → WyrdTestServer + repository Postgres → SDK proof on every shipped language surface, including edge/negative flow. Python/TS nested AGENTS repeat this requirement; REQ-010 ships authoring and REQ-013 ships changed public typed records.
- **Trigger:** A Python or TS user authors and declares a source-selected Agent, executes it against the server, and reads details containing an external tool's exact UID/name and Card provenance.
- **Expected proof:** Focused language-owned journeys exercise declaration/execution and SDK details readback, with relevant refusal behavior, using the real server/dependency boundary.
- **Actual/proof:** The two new tests stop at `Agent.spec()`/offline native authoring shape. Changes in the existing verifier integration files only accommodate widened tool identity types. The task explicitly says no Python/TS hosted journey was added because the hosted path is language independent. MCP journeys cannot prove SDK projection/transport/readback wiring on those surfaces.
- **Consequence:** Required integration behavior through the shipped language surfaces is unproven; source plausibility and offline authoring cannot establish that public SDK values survive declaration and return correctly.
- **Smallest correction:** Extend existing focused Python/TS verifier-building-block journeys to author source selections through public APIs, execute against WyrdTestServer/Postgres, assert retained external identity/provenance and a bounded negative flow, then record exact candidate-bound selectors/results. No production rewrite is implied by this evidence gap. Reuse the existing Rust hosted and MCP assertions where their boundary is sufficient, but confirm shared-client/Rust public import/readback coverage after REPO-1.

### REPO-3 — VIOLATION: new identity conversion/comparison items have no rustdoc

- **Locations:** `crates/wyrd-spec/src/card/agent.rs:132`, `:138`, `:144`.
- **Authority:** Root AGENTS Code says every new/changed Rust item has rustdoc and missing rustdoc blocks merge. `agent_docs/rust.md` explicitly applies regardless of visibility, including private and test items.
- **Trigger:** Building/reviewing the newly introduced `ToolId` contract and its built-in/external conversions and built-in-only equality.
- **Expected:** Item-local rustdoc explains preservation of exact external identity and what comparing an external identity to a built-in means.
- **Actual/proof:** `From<BuiltinTool>::from`, `From<ExternalTool>::from`, and `PartialEq<BuiltinTool>::eq` have no rustdoc at all. The enum-level documentation does not satisfy the explicit every-item rule.
- **Consequence:** A mandatory repository acceptance condition is unmet; compiler missing-docs checking does not enforce trait implementation method docs.
- **Smallest correction:** Add bounded rustdoc to these three methods describing conversion identity preservation and comparison semantics. No runtime change or new test is required.

## Authority reconciliation

`architecture/wyrd-design.md:636`–639 says name-only source selection pins at invocation start and retains the source/definitions through recovery. Supplied approved rev8 REQ-010 instead binds per attempt and resolves again after recovery. The implementation follows rev8 (`HostedTools::pinned` called in each `open`), and its source/generated/stub docs still use invocation terminology. This is a concrete owning-document contradiction, reported to the coordinator, not a request to undo the approved rev8 behavior. Resolve the supplied authority's stale recovery wording through its owner before asserting complete authority alignment.

## Verification limits

No Cargo commands were run; coordinator owns serialized execution. Static review establishes the public-export omission, absent journey assertions and missing docs. Recorded execution claims are inherited task evidence rather than fresh runtime results. Behavioral findings in dispatch/media, authority/tenancy, and lifecycle/performance remain assigned to the other selected reviewers. Recorded TDD violations remain violations independently of behavioral acceptance.
