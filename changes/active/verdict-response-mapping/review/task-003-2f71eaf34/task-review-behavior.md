# TASK-003 behavior review

Subject: base `de547542f040e18b117f7535bc18f763537aa0f9`, candidate `2f71eaf34ebfb55df74c12da2252ead1855e783f`. Reviewed the direct cumulative diff and candidate source. Approved authority: SPEC-verdict-response-mapping revision 1, spec blob `accc94e551fead37878cbeaf1776d48c43ddf43d`; original task `tasks/TASK-003-gemini-decisions.md`. HEAD remained the candidate after inspection and focused tests.

## Scope and authority

Primary coverage is the complete assigned behavioral requirements, native Prompt rendering and media, one-call Agent execution, transformation, authoritative validation, recording and supported regressions. Gateway security, native transport/parity, wait inventory and mandatory benchmarks belong to the domain specialist. SDK native/managed projection parity, exports, generated contracts, allocation comparison, documentation and examples belong to the repository specialist. The final verdict must reconcile their reports; a PASS here does not waive those boundaries.

Read root AGENTS.md, relevant Python/TypeScript/docs rules, spec, original task evidence, task README verification ownership, spec-driven development, maintainer style, testing map, agent Rust/error rules, and owning architecture sections: Prompt, Verifier, in-memory authoring, recording and eventual consistency, and trust boundaries. No `.codegraph` index exists.

Navigation: `skald-prompt/src/builder.rs` lowers shared question types into native Decisions; `skald-spec/src/{wire/google_decisions,prompt,authoring,request,response,adapter}.rs` owns the native contract and rendering; `skald-agent/src/loop_runtime.rs` executes fixed decisions once; `wyrd-spec/src/card/verifier/transform.rs` describes selected question forms and validates the policy; `vala-verify/src/blocks/{agent,transform}.rs` consumes the existing typed final response and returns CheckOutput; existing recording and SDK result owners preserve the result. Connected proof lives in Rust `gateway_decisions.rs`, Python `test_gateway_decisions.py`, TypeScript `gateway-decisions.test.ts`, and MCP `tests/bifrost/mcp/verification.rs`.

## Acceptance matrix

PASS below means source and assertions establish the behavior, supported by the task's candidate execution record and the explicitly listed independent reruns. It is not a claim that this reviewer reran the SDK/Postgres journeys.

| Requirement / task scenario | Implementation and assertions examined | Execution evidence and assessment |
| --- | --- | --- |
| REQ-001, scenarios 1–2 | `builder.rs:691–745` builds the ordinary Prompt; authoring dispatch preserves `provider: google`, `format: decisions`, native body. Rust journey `gateway_decisions.rs:268`; Python `:309` checks declared Prompt specs and redeclared refs; TS `:192` compares typed/native/mixed refs and stored questions. | Task records Rust 7, Python 16, TS 7 journey passes; independently reran native compile/read-back and typed builder tests. PASS. |
| REQ-002, scenario 2 | Shared Noul/Choice/Score conversions in `builder.rs:605–647`; no new question-model family. Builder tests compare typed/native maps, Google versus Jev Noul fields, omission, Choice labels and Score order. Python `:256` and TS `:192` exercise managed models and native maps. | Independently reran both exact builder tests and native wire bounds/round-trip tests. Python dictionary-only/import proof is in task scenario 2; binding/export completeness is specialist-owned. PASS for behavior. |
| REQ-003, scenario 3 | `prompt.rs:1779` preserves original input without media and splits media into ordered content blocks only when needed; `:1972` binds native media. Rust journey `:577` drives string, Content and Content-array forms through actual verification and checks image bytes/parts; `:445` checks object context quoting/newlines; Python `:459` and TS `:327` drive changed language media boundaries. | Task records all connected journeys green. Independent exact media owner test passed, covering image/audio/video/PDF and refusal cases. PASS. |
| REQ-004, scenarios 1, 3, 5–6 | Native typed Decisions response is distinct from Jev. `loop_runtime.rs:239,292–335` routes `answers_structured()` to the shared call-once path, refuses tools before dispatch, retains typed final_response and does not enter a generation loop. Rust `:268` checks one upstream call, key, model and exact body without tools/schema; native malformed/refusal journey `:707` checks no fabricated judgment. | Behavioral assertions and task execution record support PASS; transport, gateway permission/capability parity, native validation and mandatory performance gates require domain report. |
| REQ-005, scenarios 1, 4 | Existing Agent-check wrapper and exact versioned Verifier remain the policy owner. `blocks/agent.rs:585–605` reads the typed final_response and dispatches the native request into the transformer, preserving actual/provenance; direct-Verdict branch `:607–618` remains separate and unchanged. MCP `verification.rs:1423–1627` executes and reads the authored policy through ordinary tools. | Task records real SDK/MCP passes. PASS. |
| REQ-006, scenario 4 | `blocks/transform.rs:299–317,394–427` selects explicit keys, rejects undeclared Choice labels and applies only authored canonical/mapped outcomes; confidence is validated/captured but never gates the outcome. Rust Choice journey covers all three canonical outcomes; MCP covers custom label mapping. | Independent exact Google facade test passed, including custom mappings. PASS. |
| REQ-007, scenario 4 | Transformer reads native Google Noul, validates finite 0.01–0.99 probability and confidence, then reuses existing polarity/threshold logic. Google test covers true/false at native bounds and uncertainty; aggregate journeys cover expected-false results in real requests. | Independent exact facade test passed; task's Rust/Python/TS aggregate execution evidence supports integration. PASS. |
| REQ-008, scenario 4 | `transform.rs:338–358` reuses grade/evaluate_operator against the resolved native question's level count, without confidence normalization. Google unit test checks fractional 1.5/1.4 with authored expected 1.5; existing shared Score cases cover scalar operators and scale refusal. | Independent exact Google facade test passed. No separately duplicated Google arithmetic journey is needed under scenario 4's explicit representative-journey rule. PASS. |
| REQ-009, scenarios 4, 6 | `transform.rs:85–123` judges every selected leaf before combining outcomes; explicit key lookup ignores map order and unrelated usable answers. Rust `:445` checks three all mixtures, exact reasons/breakdown and one call; `:707` checks unusable selected answer beside a failing answer. Shared TASK-002 tests remain the combination owner. | Independent facade test passed, including failure over inconclusive. Task records connected all journeys and MCP execution/read-back green. PASS. |
| REQ-010, scenario 6 | `Answers::of/get` accepts only matching native protocol, missing keys error; judge rejects wrong tags, nonfinite/out-of-contract values, undeclared labels and invalid selected confidence/probability. Rust journey `:707` covers safety refusal, missing/wrong-tag/unknown-label/out-of-range answers, invalid all member and transient upstream failure; these become inconclusive check errors with explicit reasons. | Independent facade test passed, including typed NaN/infinity. Candidate journey execution recorded green. PASS. |
| REQ-011, scenarios 2, 4, 6–7 | Shared construction validates native views. Existing `VerdictTransform::validate_for` gets Google question forms via `DecisionQuestionView::google`, preserving shared form/map/key rules. Rust journey `:873` checks local known missing question, registered reference authoritative refusal, no upstream side effects, and corrected successful declaration/execution. | Candidate record identifies focused journey command and green result. Native bounds independently rerun green. PASS. |
| REQ-012, scenario 4 | `transform.rs:128–139` produces canonical Verdict, empty citations, no Verdict.data and existing actual payload. Rust `:445` waits/reads persisted full/hash results, Verifier version and Agent/route provenance; Python `:426`, TS full/hash loop `:287`, and MCP `:1423` inspect ordinary recorded results and refuse foreign tenant reads. | Real result assertions connect invocation to asynchronous recording; task records green executions. PASS. |
| REQ-013, scenarios 2, 5, 7 | Existing SDK constructors and actual runtime MCP result operations exercise the projected format/policy. MCP uses existing Gateway administration and executes verification rather than substituting administration for verdict proof. HTTP/CLI deployment, OpenAPI, schemas, exports/stubs and docs are repository/domain specialist boundaries. | PASS for consumer flow; final coverage depends on specialist evidence. |
| REQ-014, scenario 7 | Shared leaf/all policy and direct-Verdict branches preserved; no new authorization semantics in primary paths. Native Decisions action output remains keyed answer JSON via call_once, with existing ResponseAdapter structured output. Existing Jev/Google-generation regression owners remain registered in gateway journey selectors. | Task records complete gateway journey lane, existing MCP Jev result test, ordinary Google Action authoring and public-export tests green. Root should retain TDD separately and reconcile broad gate/performance evidence. PASS for source-backed behavioral scope. |

## Independent executable checks

All commands ran at candidate HEAD without production edits, using repository mise and no live credentials:

```
mise exec -- cargo nextest run --locked -p vala-verify --lib -E 'test(=blocks::transform::tests::google_answers_feed_the_same_policies)'
```

Result: 1 passed, 96 skipped; run ID `da3dbf75-89cd-442f-b902-fcff2a031478`.

```
mise exec -- cargo nextest run --locked -p wyrd-skald-spec --lib -E 'test(=prompt::tests::decisions_input_binds_native_media_blocks) | test(=authoring::tests::native_decisions_prompt_compiles_for_google_only) | test(=wire::google_decisions::tests::documented_forms_round_trip) | test(=wire::google_decisions::tests::bad_forms_and_bounds_are_rejected) | test(=wire::google_decisions::tests::documented_answers_decode_typed)'
```

Result: 4 passed, 108 skipped; run ID `2bb27e31-d433-4c74-8b84-68a60a712e64`. The media selector copied from the task's module description did not select the actual media test. Confirmed the actual name with `mise exec -- cargo nextest list --locked -p wyrd-skald-spec --lib -E 'test(/decisions_input/)'`, then ran:

```
mise exec -- cargo nextest run --locked -p wyrd-skald-spec --lib -E 'test(=prompt::prompt_media::decisions_input_binds_native_media_blocks)'
mise exec -- cargo nextest run --locked -p wyrd-skald-prompt --lib -E 'test(=builder::builder_tests::gemini_decisions_typed_questions_lower_to_google_questions) | test(=builder::builder_tests::gemini_decisions_prompt_refuses_google_bounds)'
```

Results: media 1 passed, 111 skipped, run ID `51e10dfa-b5fd-44fa-98fd-98dc5fbd8bb3`; builder 2 passed, 24 skipped, run ID `ddf13d30-0e8b-47c4-8256-6f789d8a3fcf`.

An initial command using the task's shorthand package `skald-spec` failed before execution because the actual package is `wyrd-skald-spec`. This is a corrected invocation, not evidence of a production failure. No failing test needed diagnosis or implementation.

## Findings, limits and TDD

No blocking implementation defect or additional primary evidence gap proposed. Do not treat this as the integrated acceptance verdict: specialist boundaries and mandatory clean benchmarks still require reconciliation and independent validation.

The recorded SDK/Postgres/MCP journey executions and broad checks were inspected as candidate evidence but not independently rerun here. The review independently reran eight pure owner tests. No accuracy claim follows from native mock outputs. No production changes, commits, or changes to the existing TASK-002 review directory were made.

Behavioral source/assertion review supports the matrix above. TDD remains VIOLATED for the SDK/media/MCP and gateway journeys and most projection tests as recorded by the implementer. Expected compiler/setup failures are not behavioral RED. The Vala Google response-reader RED is separately recorded as test-first; later green tests and allocation measurements do not repair historical TDD violations.
