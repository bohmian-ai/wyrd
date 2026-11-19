# TASK-002 primary behavior review

Candidate: `de547542f040e18b117f7535bc18f763537aa0f9`.
Base: `ce48f6bbe367dace64c25d3324592ae5d5406636`.
Review range: `git diff ce48f6bbe...de547542f` (11 commits).
Specification: `SPEC-verdict-response-mapping`, approved revision 1, candidate `spec.md`.
Task: `tasks/TASK-002-multiple-question-verdicts.md`, candidate version and its implementation evidence.

## Scope and authority

Primary acceptance audit of requirements assigned to TASK-002, including pure policy validation, caller-to-result execution, SDK/server/gateway journey assertions, HTTP and MCP proof, retention controls, docs and shipped example. SDK export/model/schema/type details are independently assigned to `repo_rev`; this report does not substitute for that report or independent findings validation.

Read applicable root and docs/Python/TypeScript AGENTS, `changes/spec-driven-development.md`, `TESTING.md`, agent docs index/Rust/errors/agent surfaces/maintainer style, and architecture sections for Verifier, in-memory authoring, recording/eventual consistency, security trust boundaries and Bifrost Variant. Candidate worktree has no `.codegraph/`; the root session index describes another checkout, so direct candidate reads were used.

The current user instruction explicitly identifies HTTP/MCP-only proof and the packet-level no-measurements waiver. This supersedes the older packet README's CLI and benchmark wording for this task review. TASK-001 lines 486–508 record the preceding maintainer waiver and its measurement limits. No Gemini execution acceptance is claimed: TASK-003 owns that provider.

## Navigation and traced behavior

- `crates/wyrd-spec/src/card/verifier/transform.rs:110`: `AllTransform` owns `Vec<LeafTransform>`; nested `all` is unrepresentable in the member union. `LeafPolicy` borrows the existing leaf payloads. `authored`, `validate` (531) and `validate_for` (572) retain one shared source of self-contained and Prompt-aware validation.
- Unchanged shared graph validation: `VerifierSpec::validate_transforms_with` in `verifier/validate.rs:125`; loader `src/validate.rs:42` resolves sibling Prompts, and server `components/cards/service.rs:2059` resolves registered references. Existing SDK authoring and declaration therefore reach aggregate validation through their existing owners.
- `crates/vala/vala-verify/src/blocks/agent.rs:585`: one existing invocation supplies its borrowed typed final response and bound Prompt request to `VerdictTransformer`.
- `blocks/transform.rs:63`: all leaves run through shared `judge` (154), collecting successful judgments before folding their outcomes. An unusable selected answer propagates `BlockError::Terminal` before any aggregate verdict exists. The unchanged engine `blocks/engine.rs:2147` maps that check failure to inconclusive. A valid failed member cannot hide it.
- Successful aggregation folds failed before inconclusive before passed; reasons retain authored policy order. `actual` contains exactly selected native answers and each selected question's outcome/reason. Citations are empty and `Verdict.data` remains `None`.
- Existing result capture/recording paths receive ordinary `CheckOutput`; no new result envelope or durability owner is introduced.

## Acceptance coverage evidence for the final matrix

| Existing references | Source/assertion evidence checked | Assessment |
|---|---|---|
| REQ-002/003/005/009/012/013; scenario 1, J4 | Rust `gateway_jev.rs:1519`, Python `test_gateway_jev.py:1011`, TS `gateway-jev.test.ts:862`: real public typed authoring/declaration/SDK execution; all three mixtures; exact overall and per-leaf reasons/answers; one requirement; mock upstream observes one native call with both questions and JSON-text bound object context | PASS on inspected assertions and task-recorded GREEN runs |
| REQ-009/010/012; scenario 2, J4 | Rust `gateway_jev.rs:1652`, Python 1081, TS 913; mixed Choice/probability/Score policies, reversed member order, ancillary answer excluded, failed-over-inconclusive, one invocation per check. Pure owner precedence test independently rerun | PASS |
| REQ-005/009/011/013; scenario 3, J6 | `transform.rs:747,796` tests empty/duplicate/invalid leaves and Prompt mismatch at indexed fields. Rust journey 1833 checks local graph refusals and raw HTTP declaration bypass refusal, then correction/execution. Python 1143 and TS 972 additionally cover locally unresolved registered Agent references rejected authoritatively at registration, zero upstream calls, correction. Python 1011/TS 862 compare redeclared identities and stored aggregate policy. Leaf-only structural and language-specific proof additionally covered by repo reviewer | PASS |
| REQ-009/010; scenario 4, J7 | Rust journey 1972, Python 1229, TS 1024: missing/mistagged/out-of-range selected Noul beside failed Noul in both member orders, explicit inconclusive reason, one call per check. Pure owner test also covers undeclared Choice and Score range; preexisting shared leaf tests cover nonfinite input unreachable on JSON wire | PASS |
| REQ-005/012/014; scenario 5, J5/J8 | Rust 2066, Python 1255, TS 1054: after existing public wait/read controls, exact Verifier version, ordinary result and reasons, selected breakdown under full capture, digest-only hash capture, Agent/route provenance, foreign-tenant 404. MCP `verification.rs:1106` executes both leaf/all, checks retained policy, aggregate breakdown/reasons, schema member union, full/hash and foreign denial | PASS |
| REQ-013/014; docs/example and preserved workflows | Reference docs decision table/actual/error semantics agree with owner. `safe-answer.yaml` wired into shipped refund desk; Rust `jev_safe_answer_example_judges_as_documented` at 1212 declares the actual files and asserts failed/passed results, reasons, selected breakdown and one call. Task evidence records original leaf/gateway/example regressions in all SDKs; direct-Verdict branch at `agent.rs:604` and its result path are unchanged | PASS within TASK-002 scope |

Recorded execution evidence is attached to the candidate's task file: five exact Rust aggregate journey commands, MCP journey, example journey, Python/TS aggregate selectors and aggregate regression results (16 Rust, 31 Python, 31 TS), plus 1176 owner library tests and affected checks. Their assertions exercise the real WyrdTestServer/repository Postgres/configured gateway/native mock boundary, rather than an isolated evaluator. Later packet-only commits change evidence and CLI proof scope, not runtime code. No need to repeat full suites during this bounded audit.

## Independent rerun

Executed in the candidate worktree, sequentially while owning the shared Cargo slot:

```sh
mise exec -- cargo nextest run --locked -p vala-verify --lib -E 'test(=blocks::transform::tests::all_follows_precedence_over_selected_answers) | test(=blocks::transform::tests::all_validates_every_selected_answer)'
```

GREEN: 2 passed, 94 skipped; run ID `b577d5cd-fa0f-41db-9ba4-bfd30b06508b`. `git diff --check ce48f6bbe...de547542f` also passed. Other test/check execution results above are inspected recorded evidence, not review reruns.

## Wait and allocation inventory

Added or moved PostgreSQL waits: none. Scribe waits: none. Object-storage waits: none. Vault waits: none. Additional provider calls: none. The changed production execution code is synchronous processing after the preexisting invocation, and returns through the unchanged capture/asynchronous recording path. No wait needs a new sanctioned exception.

Each member borrows its payload via `LeafPolicy` and selected native `&JevAnswer`; the full Prompt, response and graph are not copied per member. Added necessary work is a judgment vector, per-question explanation strings, selected keys, JSON encoding of each selected answer once for retained `actual`, and the selected-answer/verdict maps. Prompt question views are built once per policy validation. No client/pool/schema/runtime rebuilding or lock/await was added. No timing/allocation measurement or clean L1 benchmark was run under the explicit waiver; this is source-backed ownership review, not a measured performance result.

## Findings and process

No material implementation defect or required evidence gap proposed by this primary review. Independent repository-boundary review and fresh validation remain required before final verdict.

Behavioral assessment: PASS within assigned scope, subject to those independent reports.
TDD compliance: VIOLATED. The packet explicitly records Rust journeys after production core and TypeScript type export before type assertion. Subsequent mutation proof strengthens the unusable-answer assertion but cannot establish test-first history. Preserve that history in the final verdict; no production churn or fabricated historical RED is warranted.

Skipped rerunning full SDK/MCP journeys, broad checks and waived benchmarks/profiling. Native mocks establish policy/protocol behavior, not real-model judgment accuracy or measured throughput.
