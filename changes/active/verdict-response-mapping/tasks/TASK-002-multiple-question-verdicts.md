---
id: TASK-002
kind: implementation
status: implemented
spec: SPEC-verdict-response-mapping
spec_revision: 1
requirements: [REQ-002, REQ-003, REQ-005, REQ-009, REQ-010, REQ-011, REQ-012, REQ-013, REQ-014]
depends_on: [TASK-001]
---

# Ask multiple questions and receive one explained verdict

## Outcome and dependency

An author selects several questions from one native response and receives one
requirement verdict with a retained per-question explanation. Deliver flat
AllTransform across Rust, Python and TypeScript, local/server validation,
execution, capture and existing public contracts. No cross-check batching,
nested composites or dependent-question execution is included.

TASK-001 supplies the actual Jev Prompt/question constructors, shared native
response handle, leaf policies, assembled graph validation and result recording.
Consume these outputs directly: AllTransform dispatches those same leaves over
one response; it does not introduce another decoder, evaluator or provider call.
Google executes the completed policies in TASK-003. Governing inputs are the
[approved spec](../spec.md), the design's
[one-request aggregation](../design/multi-question-decisions.md#one-request-several-questions-one-check-verdict),
[SDK transform projections](../design/sdk-interfaces.md#typed-verdict_transform-projections),
and locked journeys J4–J7.

## Owners, input and output

Extend TASK-001's canonical transform union/check wrapper and shared validation
in wyrd-spec and graph authoring owners. Project AllTransform through existing
SDK exports, Python optional Pydantic/coercion/stubs, TypeScript interfaces and
canonical mappings. A policy on the versioned Verifier selects explicit native
question keys; ordinary check inputs and existing Jev state binding supply the
shared context to the configured gateway deployment.

Vala's concrete VerdictTransformer consumes the same preserved typed response
and the resolved questions used by TASK-001. Reuse its leaf outcomes/reasons;
validate every selected answer before concluding. Return one CheckOutput,
with the existing actual capture holding selected answers and question-level
verdicts/reasons, and an overall factual reason identifying question outcomes.
The existing engine, capture controls and Bifrost writer/read path consume it.
Do not create independently addressable requirements or repurpose Verdict.data.
Include generated/public projections and extend the delivered example/docs as
part of this outcome. Private module/helper choices remain implementation-owned.

Apply the spec's [allocation constraint](../spec.md#sdk-and-server-allocation-review)
to AllTransform construction/attachment and captured graph snapshots as well as
runtime aggregation. Reuse TASK-001's shared Prompt/capture/response owners;
adding selected leaves must not duplicate the full Prompt, native response or
captured graph per leaf. Record ownership/copy review and any needed focused
before/after authoring/aggregation measurements in scenarios 1–3 and 5, using
the packet's existing measurement guidance. Preserve the snapshot and mutation
semantics already exercised by these journeys; no new caching or sharing scheme
is prescribed.

## Ordered acceptance and implementation evidence

Append assertion locations, actual focused commands, observed RED/GREEN and
limitations to these entries as implemented; keep their expected behavior fixed.

1. **Two questions, one passing check** — REQ-002–003, REQ-005, REQ-009,
   REQ-012–013; J4. Starting with TASK-001's configured Jev deployment and
   public constructors, author one check with two Noul questions, expected
   false policies and thresholds 0.9/0.1. Supply real object context containing
   answer/policy and quoted/newline text. Through the real SDK/server/gateway
   path, a mock response of 0.02/0.03 yields one passed requirement. The mock
   observes one native request with complete JSON-as-text state and both
   questions; the result explains both answers. First add the Rust journey,
   then exercise the same boundary through Python and TypeScript. Initial RED
   is absent AllTransform acceptance/execution or loss of its selected keys,
   rather than a fabricated multi-call input. Tier-1 SDK journeys establish the
   consumer path, supplemented by pure aggregation tests.

   Evidence:
   - Rust journey: `sdks/wyrd-sdk-rust/tests/integration/gateway_jev.rs::jev_all_policy_judges_two_questions_in_one_call`.
     Typed `NoulQuestion`s, `VerdictTransform::All(AllTransform { transforms: [LeafTransform::Probability(..)] })`,
     an object context with quotes and a newline. It asserts 0.02/0.03 passed, 0.02/0.98 failed and
     0.02/0.5 inconclusive. It also asserts the exact reason naming both outcomes, empty citations, one
     requirement verdict, `actual = {answers, verdicts}` with each leaf reason, one upstream call, the
     exact question map, and `state` decoding to the bound object.
     `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=gateway_jev::jev_all_policy_judges_two_questions_in_one_call)'"`: GREEN, 1 passed.
   - Python: `test_gateway_jev.py::test_jev_all_policy_judges_two_questions_in_one_call` (3 cases) uses the
     same assertions with the Pydantic `AllTransform`. TypeScript: `gateway-jev.test.ts`
     "jev all policy judges %s in one call" (3 cases). Commands: `cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_gateway_jev.py -k jev_all` (inside `with-test-postgres.sh` after `db:migrate:inner`, `py:setup` built); `cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/gateway-jev.test.ts -t 'jev all'` (inside `with-test-postgres.sh` after `db:migrate:inner`, `ts:typecheck` built). GREEN.
   - Pure aggregation: `vala-verify blocks::transform::tests::all_follows_precedence_over_selected_answers`.
     RED before execution existed: "an all policy is not supported". Spec decoding:
     `wyrd-spec card::verifier::transform::tests::all_policies_hold_unique_flat_leaves`, RED
     "unknown variant `all`". Run them with
     `mise exec -- cargo nextest run --locked -p <crate> --lib -E 'test(/transform::tests/)'`.
   - TDD deviation: the Rust journey was written after the spec/Vala core, not first. The Python and
     TypeScript journeys were written after the Rust journey and passed on first run. Their only
     failure was a fixture marker collision (`BAD-MISSING` matched the existing `MISSING` marker).
   - Allocation: `AllTransform` owns its `Vec<LeafTransform>` by value, and leaves are borrowed as
     `LeafPolicy<'_>` for validation and execution. No Prompt, request or response is copied per
     leaf. Vala borrows each selected `&JevAnswer` from the run's shared response and serializes each
     selected answer once into `actual`. `validate_for` builds one borrowed question view per
     policy. No measurements were taken; benchmark runs stay with packet verification ownership.

2. **Mixed outcomes follow policy, not response order** — REQ-009–010,
   REQ-012; J4. Reuse that authored check with 0.02/0.98 producing failed,
   0.02/0.5 producing inconclusive, and a failed member alongside an
   inconclusive member producing failed. Mix Choice/probability/Score leaves
   from TASK-001 and change answer-map order while adding an unselected
   ancillary answer. The selected keys determine the same overall verdict and
   per-question reasons; no extra invocation is made. Initial RED is absent
   aggregation/precedence or order-dependent selection. Tier-1 representative
   cases accompany focused Vala tests for combinations; no SDK-only policy
   implementation is introduced.

   Evidence:
   - Rust journey: `gateway_jev.rs::jev_all_policy_follows_selected_outcomes_in_any_order`. Mapped Choice,
     expected-false probability and Score leaves, in forward and reversed policy order, over answers in
     reversed key order with an unselected failing `helpful` answer. Five cases: passed; Score failed;
     failed beside inconclusive → failed; inconclusive; band → inconclusive. It asserts equal outcomes,
     verdicts and answers in both orders, that `helpful` is absent from the breakdown, that the reason
     follows policy order, and two upstream calls per verification (one per check).
     `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=gateway_jev::jev_all_policy_follows_selected_outcomes_in_any_order)'"`: GREEN.
   - Python `test_jev_all_policy_follows_selected_outcomes_in_any_order` and TypeScript "jev all policy
     follows selected %s outcomes in any order" have four cases each, including `MIX-FAIL` (a failed
     refund beside an inconclusive `unresolved`). GREEN.
   - Focused combinations: `vala-verify blocks::transform::tests::all_follows_precedence_over_selected_answers`.
     Precedence lives only in Vala; no SDK evaluates a policy.

3. **Correct an invalid aggregate while authoring** — REQ-005, REQ-009,
   REQ-011, REQ-013; J6. Construct an empty typed AllTransform and observe the
   self-contained error. In the locally assembled real Prompt/Agent/Verifier
   graph, validate duplicate selected keys, missing questions, incompatible
   leaves and nested composition. Refuse at the appropriate typed-value or
   graph boundary with field/remediation; incremental editing still works.
   Canonical mappings and server declaration cannot bypass these rules.
   Correct the definition, validate, declare and execute it successfully.
   Python accepts AllTransform directly without model_dump and dictionary-only
   use still works without Pydantic; Rust and TypeScript expose the same union
   and wire semantics. Round-trip the aggregate graph through public read-back
   and redeclaration. No invalid definition reaches upstream. Initial RED is
   absent structural/cross-object validation or a policy dropped in projection.
   Use public language authoring tests plus tier-1 corrected/declaration flows.

   Evidence:
   - Spec owner: `wyrd-spec card::verifier::transform::tests::{all_policies_hold_unique_flat_leaves,
     all_policies_check_every_leaf_against_the_prompt, verifier_schema_offers_verdict_transform_only_on_agent_checks}`.
     They cover empty → `.transforms`, duplicate → `.transforms[1].question`, an invalid leaf at its
     field, a missing question or wrong form at `.transforms[i].question|kind`, and a schema whose
     `all` members are `$defs/LeafTransform` (`choice`, `probability`, `score`).
   - Nested composition: a Wyrd Factory review found the first projection
     (`transforms: VerdictTransform[]`) representable. Members are now the leaf-only
     `LeafTransform` union in Rust, the generated TypeScript (`readonly LeafTransform[]`) and Python
     (`list[LeafTransform]`). A nested `all` does not decode: rule `verdict_transform` at
     `verdict_transform` for mappings, and a Pydantic `ValidationError` for typed values. TypeScript
     refuses it at compile time (`tests/types/authoring.test-d.ts`).
   - Rust journey `gateway_jev.rs::jev_all_policy_is_corrected_while_authoring`: local refusals with
     fields, a raw `POST /v1/cards` bypass refused 400 `WYRD_SPEC_400_VALIDATION` at
     `.transforms[1].question`, no upstream call, then the corrected aggregate validates, declares and
     judges. `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=gateway_jev::jev_all_policy_is_corrected_while_authoring)'"`: GREEN.
   - Python `test_jev_all_policy_is_corrected_while_authoring`: an empty typed `AllTransform`, a
     duplicate in a mapping, nested typed (`ValidationError`), a graph missing-question or wrong-form
     refusal, then a registered judge by `CardRef` that defers the Prompt rules to registration
     (refused with the field, Jev not called). The correction declares and judges.
     `test_jev_all_policy_judges_two_questions_in_one_call` declares the typed policy and its
     `model_dump()` mapping to the same Card refs and reads back the canonical stored policy. TypeScript
     "jev all policy is corrected while authoring" and the read-back in "jev all policy judges %s in
     one call" mirror this. GREEN.
   - Language authoring: `tests/unit/cards/test_verdict_transform_authoring.py` (31 passed; RED first
     for the typed model), `tests/unit/test_public_exports.py` (dictionary-only `all` without
     Pydantic), and `tests/unit/verdict-transform-authoring.test.ts` (22 passed).
   - TDD deviation: the TypeScript type export came before its type assertion.

4. **A failed member cannot conceal an unusable answer** — REQ-009–010;
   J7. Declare a valid aggregate and script a valid failed selected answer
   alongside another selected answer that is missing, mistagged, undeclared
   or numerically invalid. The result follows the explicit existing validation
   error path for unusable output instead of accepting an aggregate judgment.
   Reorder these answers to show that a first failure cannot short-circuit
   validation. Initial RED is missing full selected-answer validation or early
   return after failure. This is a tier-1 negative with focused typed/Vala
   cases where the wire cannot encode a nonfinite number.

   Evidence:
   - Rust journey: `gateway_jev.rs::jev_all_policy_cannot_conceal_an_unusable_answer`. Missing,
     wrong-form and out-of-range `promises_refund` beside a failed `exposes_personal_data`, with the
     failed leaf both first and last. Both requirements are inconclusive with the unusable answer's
     reason, the verdict is inconclusive, and there are two upstream calls with no retry.
     `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=gateway_jev::jev_all_policy_cannot_conceal_an_unusable_answer)'"`: GREEN.
   - Mutation check: an early return after a failed leaf made this journey fail (left Failed, right
     Inconclusive). The source was restored.
   - Python `test_jev_all_policy_cannot_conceal_an_unusable_answer` and TypeScript "jev all policy
     cannot conceal the unusable %s answer" (3 cases each): GREEN.
   - Nonfinite values the wire cannot encode:
     `vala-verify blocks::transform::tests::all_validates_every_selected_answer`.

5. **Read the retained question breakdown** — REQ-005, REQ-012–014; J5/J8.
   Execute an aggregate, then use existing flush/wait/read controls and public
   SDK result inspection after recording becomes visible. Assert selected
   native answers/probabilities and each question's verdict/reason agree with
   the one overall verdict and exact version/policy/provenance. Reuse the
   existing full versus hash/redacted capture and foreign-tenant read paths
   against this aggregate content; raw answers do not escape configured
   capture or permission controls. Include representative shipped HTTP/MCP/CLI
   aggregate declaration/execution/read-back proof. Initial RED is a missing
   recorded breakdown or dropped policy; response-handle-only capture cannot
   pass. Existing leaf and direct-Verdict regression proof must continue to
   pass. This is tier-1 retained-result proof, not an in-memory-only test.

   Evidence:
   - Rust journey: `gateway_jev.rs::jev_all_breakdown_is_retained_under_capture_controls`. After
     recording is visible, the details read shows the exact Verifier version and one retained
     requirement with the returned id, outcome and reason. Under `full`, the breakdown equals the
     returned one, with both native answers and per-question outcomes. Under `hash`, it is a 64-hex
     digest. Provenance is Agent `safety-judge` with route `jev`, and another tenant is refused with
     `WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND`.
     `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=gateway_jev::jev_all_breakdown_is_retained_under_capture_controls)'"`: GREEN.
   - Python `test_jev_all_breakdown_is_retained_under_capture_controls` and TypeScript "jev all breakdown
     is retained under %s %s capture": the same assertions, including exact per-question reasons. GREEN.
   - MCP: `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/verification.rs::verification::pg_tests::jev_policy_judgments_read_back_through_mcp`
     now pins the descriptor union `choice, probability, score, all` with leaf-only
     `$defs/LeafTransform`. It adds an `all` requirement (refund Choice + expected-false
     `unresolved`) executed over `verification.execute`, and checks the combined reason, the retained
     `check.verdict_transform`, the full breakdown or its digest, and provenance.
     `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(=verification::pg_tests::jev_policy_judgments_read_back_through_mcp)'"`: GREEN.
     No CLI command reads verification details, so there is no CLI proof.
   - Docs and example: `examples/gateway-setup/verifiers/safe-answer.yaml`, bound in `refund-desk.yaml`,
     with a README step 7 and an `all` row and paragraph in `docs/src/content/docs/reference/verifier-card.md`.
     Journey `gateway_jev.rs::jev_safe_answer_example_judges_as_documented` (GREEN). The Python and
     TypeScript refund-example journeys still pass with the extra Verifier. `mise run docs:check` passes.
   - Regression: all 16 Rust `gateway_jev::` journeys and all 31 Python and 31 TypeScript Jev journeys
     pass. `cargo nextest run -p wyrd-spec -p vala-verify -p wyrd-client --lib`: 1176 passed.
   - Gates: `fmt`, `lints` (clippy), `py:format`, `py:lints`, `py:typecheck`, `ts:format`,
     `ts:lints`, `ts:typecheck`, `ts:napi:check`, `codegen:check`, `check:deps`, `docs:check` and
     `git diff --check` are clean.

## Test owners and verification

Extend TASK-001's actual SDK/native-mock and result-inspection story owners;
the input to these tests must be its real authored declarations and leaf
policies. Rust uses `wyrd-ai` target `integration` with the journey profile;
Python uses integration-marked pytest stories; TypeScript uses the public
Vitest integration stories. Their repository Postgres/setup recipes and
HTTP/MCP/CLI owners are described in
[TASK-001](TASK-001-jev-verdict-checks.md#test-owners-and-focused-verification).
Register new modules under existing test targets and keep matching story
semantics across the SDKs. Record exact focused commands once the added tests
exist and before RED; this task names no new executable test selectors.

Put exhaustive pure composition/validation cases in the owning wyrd-spec and
Vala modules; keep language constructor/coercion/lifetime tests in that language.
Use the affected contract/codegen, export/stub/type and N-API checks; Rust and
touched Python/TypeScript format/lints; and the changed docs/example checks.
Full integrated SDK/gateway lanes and the applicable sanctioned-wait inventory
and clean benchmark obligations remain with
[packet verification ownership](README.md#verification-ownership). Do not add a
new runner, store, IO wait or model call to make composition work.
