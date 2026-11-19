---
id: TASK-003
kind: implementation
status: proposed
spec: SPEC-verdict-response-mapping
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-012, REQ-013, REQ-014]
depends_on: [TASK-001, TASK-002]
---

# Use Gemini Decisions through the same verification workflow

## Outcome and dependency

An author configures a normal Google Decisions gateway deployment, authors
Prompt.gemini_decisions with shared native input and typed questions, and uses
the existing leaf or all policy to receive and inspect a normal verdict. The
native gateway route also accepts authorized direct Decisions requests, using
the same provider/auth/usage/error owners as Agent calls.

TASK-001 provides the typed question objects, leaf policies, shared response
facade and retained-result path; TASK-002 provides completed aggregation and
its SDK contract. Reuse these outputs against Google's own response variant.
This task owns Google's native input/request/response onboarding and its complete
consumer path, not a second verdict engine or a raw-body-only workaround.

Follow the [approved spec](../spec.md),
[Gemini scope](../design/multi-question-decisions.md#gemini-decisions-same-transforms-additional-native-integration),
[SDK/provider interfaces](../design/sdk-interfaces.md#gemini-onboarding-is-part-of-this-change),
and [typed question lowering](../design/question-models.md#provider-differences-and-ownership).
Use the official contract researched in the design to pin native fixtures;
new material contract differences require specification clarification, while
ordinary transport/library details remain implementation-owned.

## Existing owners and connected flow

Skald's skald-spec native wire/request/response/authoring/Prompt owners currently
model Google GenerateContent and Jev SystemOne, but not Decisions. Extend them
with Google's distinct native Decisions contract, `decisions` format, placeholder
discovery/rendering and supported native input/media forms. Extend the existing
skald-prompt builder/question lowering and the actual public SDK Prompt
constructors; do not reinterpret Google as Jev or translate raw native Jev maps.
New Python bindings stay in the Python SDK. Use Google's existing client/auth
and shared transport/retry owners, and the Agent fixed-answer call_once path in
`skald-agent/src/loop_runtime.rs`, to preserve the typed final_response without
streaming/tools or another normalized response model.

The gateway contract/deployment owners are
`wyrd-spec/src/gateway/{mod,deployment,native}.rs`; gateway execution is owned by
`wyrd-server/src/components/gateway`, including caller, ingress, routes and
capture. Extend the existing workflow with `decisions` operation/capability,
native `/v1/decisions` ingress and upstream Google `/v1beta/decisions` dispatch.
Apply existing provider compatibility, credentials, permissions, admission,
usage, error and capture owners; adding an operation does not authorize new
identity, authorization, tenancy, billing or retry semantics. In particular,
Google Prompt provider naming and the existing gateway Google adapter naming
retain their established meanings; introduce no aliases or second provider.

Input: public deployment configuration through existing administration, an
ordinary authored Google Prompt/Agent/Verifier graph and execution evidence.
Output: a real native Google request with bound input and keyed questions;
Google's decoded answer then feeds TASK-001/002's policies and existing recorded
result. Retain native usage and additional Noul confidence as evidence. Include
normal schema/codegen, all SDK exports/stubs/interfaces, gateway administrative
and HTTP/MCP/CLI projections, tested examples and docs within this outcome.

## Mandatory provider-pattern parity at review

REQ-004's provider conventions are a hard review requirement. Use
`skald-spec/src/wire/jev.rs` as the concrete type pattern: `wire_contract!`
produces owned native request/question/nested-criteria contracts and their
borrowed views; validation reads those views without copying request text.
Decisions must use that existing mechanism and typed native response/answer/usage
contracts, not an independently hand-written JSON validator or substitute
response envelope. Extend normal ProviderRequest/ProviderResponse dispatch and
reuse gateway RequestJson/body forwarding without forcing an owned tree or
serializing/reparsing intermediate provider bodies. Reuse shared transport,
client and retry owners as Jev and the other providers do, while keeping Google's
own authentication and wire semantics.

The implementation evidence must identify the existing owner reused for each
of these paths and the corresponding Decisions source. Review must examine
that source parity as well as the scenario and benchmark evidence; passing
functional journeys or aggregate benchmarks cannot excuse a divergent provider
implementation. This adds no new provider identity or generic adapter framework.

Provider-pattern parity also includes the spec's
[SDK/server allocation constraint](../spec.md#sdk-and-server-allocation-review).
Inspect the existing Prompt and Card authoring owners before adding Google
constructors, native input/question lowering or SDK views. Preserve shared
captures, lazy reference derivation and native views across construction,
attachment, validation, declaration and invocation. Do not introduce eager
Prompt/media/question-map copies or repeated Pydantic/dictionary/native
conversions to add Decisions. Record this source comparison and any needed
matched allocation measurements in scenarios 1–3 and 5, covering affected
managed/native SDK memory as well as the server path. The clean hot-path
benchmarks remain separate proof; they do not establish constructor allocation
costs by themselves.

## Ordered acceptance and implementation evidence

Implement each entry as a test-first cycle, recording assertion locations,
exact focused commands before RED, the observed missing behavior, GREEN and
material limitations in place. Reuse already-correct proof without fabricating
failures or introducing broader promises.

1. **A native Google Choice reaches the same verdict consumer** — REQ-001–006,
   REQ-012–013; J2. With normal gateway administration, configure a local mock
   Google deployment serving Decisions. Author the Google Prompt via the
   public Rust constructor using TASK-001's typed ChoiceQuestion and policy,
   declare and verify through the real SDK/server/gateway path. The mock sees
   upstream POST `/v1beta/decisions` with resolved model, bound top-level input
   and questions, using existing Google auth. Its native selected choice
   reaches the canonical SDK verdict, reason and capture. There is one request,
   no tool loop, no Verdict output schema and no caller-written native body.
   Initial RED is unsupported native format/operation, missing dispatch or
   absent Google response consumption. This is tier-1 Rust delivery proof;
   provider transport/auth tests supplement it. Inspect the same path against
   the mandatory provider-pattern section: the request has native owned/borrowed
   contracts and dispatch reaches the shared typed transport/response owners;
   a JSON-based parallel implementation cannot satisfy this entry.

   Evidence:
   - `PG` below abbreviates `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && …"`.
     `RJ` is `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^gateway_decisions::/)'`
     under `PG`: GREEN, 7 passed. `RJ` is now in the Rust selector of `test:gateway:journey`.
   - Rust journey: `sdks/wyrd-sdk-rust/tests/integration/gateway_decisions.rs::decisions_choice_check_becomes_the_verdict`.
     `Prompt::gemini_decisions` is built from a typed `ChoiceQuestion` with a `ChoiceTransform`, declared through
     `WyrdState`, and verified. The mock sees exactly one `POST /v1beta/decisions` per reply under
     `x-goog-api-key` with the operator key. The body is exactly `{model: gemini-decision-1, input: <bound reply>,
     questions}`, with no tools or response schema. The selected label is the requirement and execution verdict,
     with the generated reason and no citations.
   - Owner tests, under `cargo nextest run --locked -p <crate> --lib -E 'test(/decisions|google_answers/)'`:
     - skald-spec `wire::google_decisions::tests::{documented_forms_round_trip, bad_forms_and_bounds_are_rejected, documented_answers_decode_typed}`;
     - skald-spec `adapter::tests::decisions_adapter_reads_the_typed_answer_as_structured_output`;
     - skald-spec `authoring::tests::native_decisions_prompt_compiles_for_google_only`;
     - skald-providers `clients::google::google_decisions::{decisions_posts_to_the_decisions_route_and_answers_typed, decisions_safety_refusal_is_a_status_error}`.
     All GREEN.
   - RED observed: the providers tests failed with `VariantMismatch { sent: "unknown", provider: "google" }`, and
     the gateway build failed with `non-exhaustive patterns: GatewayOperation::Decisions / IngressDialect::GeminiDecisions not covered`.
   - Provider-pattern parity, by source inspection:
     - Wire: `skald-spec/src/wire/google_decisions.rs` uses `wire_contract!` for the request, input, content,
       question and Noul criteria, owned and borrowed (`GoogleDecisionsRequestView`), and validates the borrowed view.
       This is the `wire/jev.rs` pattern. The response, answer and usage are typed `GoogleDecisionsResponse`,
       `GoogleDecisionsAnswer` and `GoogleDecisionsUsage`.
     - Dispatch: `ProviderRequest::GeminiDecisions` and `ProviderResponse::GeminiDecisions` (`request.rs`, `response.rs`, `adapter.rs`).
     - Transport: the Google client `clients/google.rs` (`send_native`, `decisions_url`) over the shared transport and retry, under Google's key header.
     - Agent: the fixed-answer `call_once` path through `skald-agent/src/loop_runtime.rs::answers_structured`.
     - Gateway: `GatewayOperation::Decisions` and `IngressDialect::GeminiDecisions`, with `Prepared::Native`
       borrowing the caller's `RequestJson` (see scenario 5).
     - Verdict: `vala-verify/src/blocks/transform.rs::VerdictTransformer` reads the Google variant through the same answer view.
     - No JSON-only validator, normalized response or new provider identity was added.
   - Behavioral verification: PASS. TDD: VIOLATED. The SDK journey was written after the production path; the
     owner-level RED above preceded the code.

2. **All SDKs retain Google question and input meaning** — REQ-001–003,
   REQ-011, REQ-013; J1/J2/J6. Repeat declaration/execution/read-back through
   the actual Python and TypeScript Prompt classes and typed question objects.
   Compare typed, mapping and mixed authoring; direct Python models need no
   model_dump, dictionary-only use needs no extra, and rebuilt declarations
   preserve native meaning. Shared NoulCriteria lowers to Google's
   true_description/false_description while the existing Jev path still emits
   true/false; omission stays omission. Choice labels and Score order persist.
   Native maps are validated as Google input, not silently translated from
   Jev. Check the provider's distinct question/criteria limits during
   construction/local validation/declaration, then correct and execute a valid
   graph. Invalid definitions make no upstream call. Initial RED is absent
   constructor/projection/lowering or reuse of Jev limits. Public SDK tier-1
   journeys plus owner/type tests establish the boundaries.

   Evidence:
   - Python: `sdks/wyrd-sdk-python/tests/integration/test_gateway_decisions.py`, 16 tests, GREEN, run by
     `PG` + `cd sdks/wyrd-sdk-python && uv run python -m pytest -q -p no:cacheprovider tests/integration/test_gateway_decisions.py`.
     - `test_typed_native_and_mixed_questions_author_one_google_prompt` covers typed, mapping and mixed authoring
       giving one stored body. Shared `NoulCriteria` lowers to `true_description`/`false_description`, while
       `Prompt.jev` still emits `true`/`false`, and omission stays omission. Choice labels and Score order persist,
       and a redeclaration gives the same Card refs.
     - `test_google_bounds_refuse_a_prompt_at_construction` refuses no questions, a bad key, empty input, Jev's
       native criteria and `gs://` media at construction, naming the field, with no upstream call.
   - Pydantic-free authoring: `tests/unit/test_public_exports.py::test_decision_authoring_from_dictionaries_needs_no_pydantic`
     builds `Prompt.gemini_decisions`, an `Action.agent` and a dict policy with Pydantic blocked. GREEN.
   - TypeScript: `sdks/wyrd-sdk-ts/wyrd/tests/integration/gateway-decisions.test.ts`, 7 tests, GREEN, run by
     `PG` + `cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/gateway-decisions.test.ts`.
     "typed google choice check becomes the verdict" covers typed, native and mixed authoring declaring the same
     refs. The Jev lowering is checked with `render()`. "google bounds refuse a prompt at construction" is the
     refusal case. Both journeys are in the `test:gateway:journey` selectors.
   - Owner tests: skald-prompt `builder::tests::{gemini_decisions_typed_questions_lower_to_google_questions, gemini_decisions_prompt_refuses_google_bounds}`. GREEN.
   - Allocation and source comparison:
     - Python `src/prompt.rs` and TS `native/src/authoring.rs` route both `jev` and `gemini_decisions` through one
       generic `native_questions`.
     - Input converts once through the existing JSON boundary into `GoogleDecisionsInput`, and the shared
       `skald-prompt::gemini_decisions` builder validates the serialized request's borrowed view.
     - No per-call Prompt, media or question-map copy was added beyond the Jev path.
     - The Rust builders `skald-prompt/src/builder.rs::{jev, gemini_decisions}` do identical work: check the
       model, build the owned request by moving the caller's input and questions, serialize once to a `Value`,
       deserialize and validate its borrowed view, drop it, and finalize. Inspection therefore establishes
       preservation, so the README's measurement trigger does not apply.
     - Measured comparison, same host, release build, with the Jev constructor as the baseline. The harness
       was an uncommitted scratch binary: a stdlib counting `GlobalAlloc` over the workspace `Cargo.lock`, with
       no new dependency. Each constructor was given the same typed `NoulQuestion`/`ChoiceQuestion` mix,
       cloned outside the counted window, and run 2000 times after warm-up:

       | Questions × text | Jev allocs / bytes / ns | Decisions allocs / bytes / ns |
       |---|---|---|
       | 2 × 64 B | 59 / 5,568 / 3,011 | 63 / 5,718 / 3,203 |
       | 8 × 512 B | 170 / 42,284 / 16,154 | 186 / 42,794 / 16,527 |
       | 32 × 4 KiB | 618 / 970,292 / 240,716 | 682 / 972,308 / 244,134 |

     - Decisions makes 2 more allocations per question; bytes are within 0.2–2.7% and time within 1.4–6.4% of Jev.
       The extra allocations come from the input enum and Google's longer criteria member names in the
       transient validation `Value`.
     - No retained growth: the net live-byte change per run equals the freed, moved-in inputs, so the dropped
       Prompt holds nothing beyond them.
     - Limits:
       - Rust constructor only. The Python and TS bindings share `native_questions` with Jev (source comparison above) and were not measured.
       - There is no pre-change "before" for a new constructor; Jev is the parity baseline.
       - Timing is a single unpinned host run.
   - Behavioral verification: PASS. TDD: VIOLATED. The SDK journeys were written after the bindings, and the only
     failure they found was a stub gap (`GatewayOperation` lacked `"decisions"`), fixed in `gateway_admin/_policy.py`.

3. **Native content and media survive real binding** — REQ-003–004; J2/J4.
   Through an authored Google check, supply text and quoted/newline object
   context through normal input bindings, then native Content and Content-array
   inputs including media through the existing media evidence/binding workflow.
   Assert the mock receives correct Google native parts/media representation,
   not JSON-as-text in place of media. The native answer still reaches the same
   canonical verdict; no additional provider call or new media transport is
   introduced. Initial RED is lost placeholders, unsupported native input
   shape, incorrect media lowering or media erased at gateway dispatch. Use
   existing Skald native rendering tests and the real SDK/server media journey;
   every advertised native input form has connected proof, with representative
   media-binding assertions at each changed language boundary.

   Evidence:
   - Rust journey: `gateway_decisions.rs::decisions_bind_media_as_native_image_blocks` (`RJ`). The same check is
     authored with text input, one native text block, and a native block array. In each case
     `${reply}` binds as text and `${media:screenshot}` PNG evidence reaches Google as
     `{"type":"image","data":"iVBORw0KGgo=","mime_type":"image/png"}`, in one call with a passed verdict.
   - Quoted and newline object context: `gateway_decisions.rs::decisions_all_policy_judges_two_questions_in_one_call`
     binds a `{answer: "…\"Sure\"…\n…"}` object, and the upstream input is its exact JSON text.
   - Python and TS media: `test_google_media_binds_as_a_native_image_block` and "google media binds as a native image block". GREEN.
   - Owner test: skald-spec `prompt::tests::decisions_input_binds_native_media_blocks` covers image, audio, video and
     PDF blocks, plus `gs://` and unsupported-MIME refusals. GREEN.
   - Behavioral verification: PASS. TDD: VIOLATED. The journeys followed the implementation.

4. **Reuse leaf and aggregate policies on Google answers** — REQ-005–010,
   REQ-012; J2/J3/J4/J5. Feed Google's distinct native responses through the
   declarations/policies delivered by TASK-001 and TASK-002, including all
   canonical/custom Choice outcomes, both Noul polarities/bounds/middle,
   native fractional Score, and the all mixtures 0.02/0.03, 0.02/0.98 and
   0.02/0.5. A failed member dominates inconclusive; answer ordering and
   ancillary keys do not change selection. Reasons/answers and aggregate
   breakdown are retained and read through the ordinary recorded-result path
   with provenance and capture controls. Assert Google's extra Noul confidence
   and its usage shape survive the normal provider/gateway projections without
   changing authored outcomes. One invocation supplies all selected answers.
   Initial RED is wrong response-variant dispatch, lost native values or
   Google answers bypassing the shared policies. Tier-1 representative cases
   and native decoder/usage unit tests connect the actual consumers; do not
   repeat every arithmetic case already proved in TASK-001/002.

   Evidence:
   - Owner test: vala-verify `blocks::transform::tests::google_answers_feed_the_same_policies`
     (`cargo nextest run --locked -p vala-verify --lib -E 'test(/google_answers/)'`). GREEN. It covers:
     - canonical and custom Choice, ignoring confidence;
     - both Noul polarities at their inclusive bounds and the middle;
     - fractional Score 1.5 and 1.4;
     - the `all` mixtures 0.02/0.03 → passed, 0.02/0.98 → failed and 0.02/0.5 → inconclusive;
     - a failed member dominating an inconclusive one;
     - retention of Google's confidence;
     - out-of-range Noul and confidence, missing answers and NaN/∞ as check errors.
     RED observed: Google answers were refused as the wrong protocol.
   - wyrd-spec `card::verifier::transform` `google_decisions_prompts_check_policies_like_jev` covers policy/question validation. GREEN.
   - Rust journey: `decisions_all_policy_judges_two_questions_in_one_call` (`RJ`). One call answers both questions.
     Reasons, the `{answers, verdicts}` breakdown and provenance (Agent and `decide` route) read back through
     `Execution::details` under `full`, and as a digest under `hash`. Another tenant gets
     `WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND`.
   - Python `test_google_all_policy_judges_two_questions_in_one_call` and
     `test_google_judgments_are_retained_under_capture_controls`, and the matching TS tests. GREEN.
   - MCP: `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/verification.rs::verification::pg_tests::gemini_decisions_judgments_read_back_through_mcp`
     (`PG` + `cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(/decisions_judgments_read_back_through_mcp/)'`). GREEN.
     It executes over `verification.execute`. The Choice and `all` judgments, Google's confidence in `actual` and
     the route read back through the details tool, and a foreign tenant is refused.
   - Usage: gateway `decisions_forward_natively_and_account_google_usage` normalizes Google's input tokens and keeps
     the typed provider usage (`input_tokens_by_modality`).
   - Behavioral verification: PASS. TDD: PASS for the Vala reader (RED first). VIOLATED for the SDK and MCP journeys.

5. **The native gateway operation respects its existing boundaries** —
   REQ-004, REQ-013–014; J2/J7. Through real gateway configuration and its
   public native HTTP route, submit a valid authorized Decisions request and
   receive the native response intact. Use existing HTTP/MCP/CLI administration
   owners to configure/read the new capability rather than a provider-specific
   control path. A deployment missing capability, an incompatible provider,
   unsupported tools/generation options or a principal denied that operation
   refuses before upstream. Pin structured refusal fields/catalog code at
   the appropriate boundary. Use the existing tenant/provenance/capture paths
   to demonstrate a second tenant cannot inspect the resulting answers.
   Initial RED is a missing route/capability projection, bypassed compatibility
   or permission check, or loss of native fields. Gateway tier-1 journeys and
   focused served OpenAPI/runtime MCP checks establish this behavior; static
   permission checks alone are insufficient.

   Evidence:
   - Gateway journey: `crates/wyrd/wyrd-testing/tests/gateway/operations.rs::gemini_decisions_dispatch_natively_within_their_boundaries`
     (`PG` + `cargo nextest run --locked -p wyrd-testing --test gateway -P journey --run-ignored=all -E 'test(=operations::gemini_decisions_dispatch_natively_within_their_boundaries)'`). GREEN.
     - An authorized `POST /v1/decisions` reaches `/v1beta/decisions` with the resolved model and the operator key,
       never the caller token. Google's answer returns intact, and the captured row accounts `tokens(310, 0)`.
     - These are refused before any upstream call: a reader (403 `WYRD_PERMISSION_403_DENIED_RBAC`), `tools` and
       `temperature` (400 `WYRD_GATEWAY_400_INVALID_REQUEST`), an Anthropic deployment declaring `decisions`
       (400 `WYRD_GATEWAY_400_INVALID_CONFIGURATION`) or addressed for it (404 `WYRD_GATEWAY_404_MODEL_UNAVAILABLE`),
       and the `gemini` deployment once it drops the capability (404).
     - A second tenant gets 404 and reads none of the first tenant's captured calls.
   - Rust SDK: `native_decisions_relay_intact` (`RJ`) covers the direct relay, invalid bodies refused before Google,
     and the safety refusal relayed without the key.
   - Served OpenAPI: `crates/wyrd/wyrd-server/tests/integration/pg_openapi_contract.rs::{gateway_ingress_publishes_typed_contracts, gateway_inference_ingress_publishes_the_fallback_header}`
     (`PG` + `cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E 'test(/pg_openapi_contract::gateway_/)'`). GREEN, 3 passed.
     `/v1/decisions` publishes `GatewayGeminiDecisionsRequest`/`Response` and the OpenAI error envelope. The
     request is closed (`additionalProperties: false`), and the fallback and `wyrd-card-uid` headers are published.
   - CLI administration: `crates/wyrd/wyrd-cli/tests/gateway_server_journey.rs::gateway_commands_manage_redacted_tenant_configuration`
     (`PG` + `cargo test --locked -p wyrd-cli --test cli -- --ignored gateway_server_journey:: --test-threads=1`). GREEN, 3 passed.
     A Gemini deployment declaring `decisions` reads back, and an OpenAI one is refused with `WYRD_GATEWAY_400_INVALID_CONFIGURATION`.
     The HTTP and MCP administration owners accept the same document (Rust journey fixture and MCP journey).
   - Ingress seam: wyrd-gateway `adapter::tests::decisions_compact_and_decoded_bodies_validate_alike`
     (`cargo nextest run --locked -p wyrd-gateway --lib -E 'test(/adapter::tests::decisions_/)'`). GREEN, 3 passed.
     - Compact and decoded `RequestJson` forms of a valid body both prepare natively. The compact body is borrowed
       (`ptr::eq`) with its text kept.
     - Both forms of invalid bodies name the same field.
     - `decisions_bad_forms_are_rejected_before_provider_io` covers unknown members, undocumented forms, bounds,
       streaming and cross-adapter or cross-dialect refusals.
     - `decisions_forward_natively_and_account_google_usage` proves byte-for-byte forwarding with only the model rewritten.
   - Behavioral verification: PASS. TDD: VIOLATED for the journeys and contract tests, which followed the route.
     The adapter RED (non-exhaustive dispatch, and `preparation_matches_the_typed_capability_source` false) preceded the code.

6. **Refusals and malformed output cannot become judgments** — REQ-004,
   REQ-009–012; J6/J7. Declare a valid Google check and have the native mock
   return a documented safety refusal, transient error, or missing/mistagged/
   undeclared/out-of-range selected answer. Preserve existing retry/error
   conventions and explicit check-validation errors, including Google's native
   Noul bounds and an unusable aggregate member beside a valid failed member.
   Assert nonfinite handling at the typed seam where not JSON-representable.
   Also submit an invalid locally available graph and an invalid graph resolved
   from registered references to prove local and authoritative validation at
   their specified boundaries. Failures never become a provider-authored
   failed claim or accepted pass; invalid declarations never reach upstream.
   Initial RED is missing native error mapping, contract validation or selected
   response checking. Use tier-1 negative flows and native owner tests.

   Evidence:
   - Rust journey: `decisions_refusals_and_malformed_answers_are_not_judgments` (`RJ`).
     - Each of these is an inconclusive requirement with a check-error reason, never a failed or passed judgment:
       - Google's documented safety refusal (400, `SKALD_PROVIDERS_400_BAD_REQUEST`, one call, not retried);
       - an undeclared Choice label;
       - a mistagged answer;
       - a missing answer;
       - a Noul of 0.995 outside 0.01..0.99;
       - an unusable `all` member beside a valid failed member.
     - No reason contains the operator key.
     - A transient 503 is inconclusive under `SKALD_PROVIDERS_5XX_UPSTREAM`. The gateway's shared retry and
       cool-down semantics apply unchanged, and the retry count is not pinned.
   - Local versus authoritative validation: `decisions_registration_refuses_policies_no_local_graph_can_check` (`RJ`).
     - An in-graph Decisions judge with a policy for an undeclared question fails `validate()`, naming
       `requirements[0].check.verdict_transform.question`.
     - The exact `CardRef` to the registered judge passes local validation, and registration refuses it with
       `WYRD_SPEC_400_VALIDATION`, naming the field, with no Google call.
     - The corrected definition declares and passes.
   - Nonfinite: vala-verify `google_answers_feed_the_same_policies` builds typed NaN/∞ Google Noul answers, and both are check errors.
   - Python `test_google_refusals_and_malformed_answers_are_check_errors` and the TS equivalent. GREEN.
   - Behavioral verification: PASS. TDD: VIOLATED. The journeys followed the implementation.

7. **Existing providers and public contracts still work** — REQ-013–014; J8.
   Reuse Google GenerateContent, Jev native gateway, transformed Jev leaf/all
   and direct-Verdict regression journeys. Shared typed questions also build
   an ordinary Google Agent action without a verdict policy, retaining its
   existing action-output semantics. Served OpenAPI, schemas, runtime MCP and
   SDK exports/stubs include the operation/format consistently. Provide a
   journey-tested Google example and update the relevant provider/verification
   documentation. Existing behavior should already pass; new projection and
   constructor assertions fail initially where Decisions is absent.

   Evidence:
   - Regressions: `mise run test:gateway:journey` ran in full.
     - Rust gateway target: 18 + 2 vault passed, covering GenerateContent, Messages, OpenAI families and the new
       Decisions journey.
     - CLI: 3 passed. MCP admin: 1 passed. Rust SDK `gateway_admin|gateway_decisions|gateway_inference|gateway_jev`: 44 passed.
     - Python gateway: 90 passed.
     - TS: 58/60 on the first run, then 60/60 after the fix below (`mise run ts:test:gateway:journey:inner` under `PG`).
     The MCP `jev_policy_judgments_read_back_through_mcp` ran GREEN beside the new MCP test.
   - Diagnosis of the TS failure, a pre-existing TASK-002 regression:
     - **Symptom:** `gateway-jev.test.ts` "jev refund example judges … as documented" failed with
       `spec hash mismatch` at `WyrdState.declare` (`:1115`) in the full file run, and passed alone.
     - **Evidence:** the traced declaration carries `safe-answer` 1.0.0. `safetyDesk` (`:818`) declares an inline
       `Verifier("safe-answer")` 1.0.0 on the file-scoped server (`:293-312`). `14ad42426` added
       `verifiers/safe-answer.yaml` (also `safe-answer` 1.0.0, different spec) to `examples/gateway-setup/refund-desk.yaml:15`.
     - **Cause:** two specs share one Card identity in one tenant, and the later declaration is refused.
     - **Fix site:** the TS helper, not the documented example. The Verifier is renamed `typed-safe-answer`
       (requirement IDs unchanged), following the `typed-refund-desk` precedent of `9a0b91125`.
     - **Other callers checked:** Python (`test_gateway_jev.py`) and Rust (`gateway_jev.rs`) start a server per
       test and are not exposed. A read-only diagnostician independently returned the same cause, fix site and
       affected callers.
   - Ordinary Google Agent action: `sdks/wyrd-sdk-python/tests/unit/cards/test_verdict_transform_authoring.py::test_a_gemini_decisions_agent_action_keeps_action_semantics`.
     Typed questions build a Decisions Agent that `Action.agent` accepts and that refuses `verdict_transform`.
     The Pydantic-free script covers the dictionary form. `uv run python -m pytest -q tests/unit/cards/test_verdict_transform_authoring.py tests/unit/test_public_exports.py`: 65 passed.
   - Projections: served OpenAPI (scenario 5); the MCP details schema; regenerated TS `card-types.ts`
     (`GatewayOperation`/`PromptFormat` include `decisions`) and napi `index.d.ts`/`index.d.cts`; Python stubs.
     `ts:napi:check`, `codegen:check`, `py:lints` (stub check) and `py:typecheck` are clean.
   - Example: `examples/gateway-setup/{gemini-decide.json, google-desk.yaml, verifiers/google-safe-answer.yaml}`
     and README step 8. `gateway_decisions.rs::google_desk_example_judges_as_documented` (`RJ`) stores the
     deployment from the file, declares the desk and verifies the documented failed reason and a passing answer,
     one Google call each. `gateway.json` stays at four deployments because `test_installed_cli_gateway_setup`
     pins that count.
   - Docs: `docs/src/content/docs/reference/verifier-card.md` names Google `decisions` beside Jev for Agent checks,
     decision answers, confidence retention, provider refusals and the `verdict_transform_prompt` rule.
     `docs/public/llms-full.txt` was regenerated. `mise run docs:check`: exit 0.
     `architecture/wyrd-design.md` already describes the operation and format.
   - Behavioral verification: PASS. TDD: NOT_APPLICABLE for docs and projections.

## Test owners and focused verification

Use TASK-001/002's actual SDK story declarations and shared conversion/capture
assertions, with a distinct native Google mock response and request recorder.
Do not pretend Google support is established by deserializing Jev fixtures.
The SDK targets/setup recipes are in
[TASK-001](TASK-001-jev-verdict-checks.md#test-owners-and-focused-verification).

Native provider/render/usage unit tests belong in the existing Skald owners;
pure operation/deployment contracts in wyrd-spec; facade cases in Vala.
Gateway native delivery belongs in `wyrd-testing` target `gateway`
(`tests/gateway/{native,operations,...}.rs`), whose repository Postgres/setup
and journey selectors are owned by `test:gateway:native` and
`test:gateway:journey`. SDK gateway owners already have Jev and Google patterns.
CLI target `cli`, MCP target `mcp` and server integration/OpenAPI owners cover
their respective shipped boundaries. Reuse their existing setup and select
actual focused cases; record exact new commands after tests exist and before
RED. Do not add another test binary or treat gateway-admin proof as a substitute
for verifier execution through MCP/HTTP/CLI.

Alongside native contract tests, exercise equivalent valid and invalid compact
RequestJson input and existing decoded input through the Decisions ingress
validation seam. Both follow the same native validation rules and field errors;
borrowed validation preserves the forwarding body without materializing an
owned tree or copying its text. Assert this using existing provider-contract
and body-preservation test patterns; source inspection proves the ownership and
allocation path that JSON equality alone cannot establish. Record actual tests
and focused commands in scenario 5's evidence, not a second acceptance ledger.

Existing gateway lanes enumerate selected SDK modules/files explicitly. If
adding a Decisions story module/file, include it in those existing selectors so
`test:gateway:journey` actually runs the new proof; no new parallel lane is
needed. Full SDK lanes already collect their integration stories.

Finish affected Rust/Python/TypeScript format/lint/type checks, Python export
and stub checks, TypeScript N-API declarations, codegen:check, check:deps,
served/runtime contract checks and changed docs/examples. Apply the
[packet verification ownership](README.md#verification-ownership) for full
integrated SDK/gateway proof and mandatory hot-path inventory/clean benchmarks.
No schema migration, new dependency, per-call client/pool construction or new
hot-path wait is authorized by this onboarding.
