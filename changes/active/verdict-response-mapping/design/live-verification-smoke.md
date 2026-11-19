# Live verification across five provider paths

Status: finalized

The maintainer agreed and requested supplemental TASK-004 on 2026-11-19.
Specification revision 4 records the test-only agreement and the subsequent
choice of canonical labels for both decision checks. Private fixture,
prompt and helper choices remain implementation-owned.

## Problem

The completed task journeys prove protocol and verdict behavior against native
provider mocks. Existing live smoke tests exercise provider calls and Prompt
lowering, but the maintainer wants connected proof that actual provider answers
produce requirement verdicts and one final Verifier verdict.

## Desired outcome

One Python SDK smoke test declares one Verifier with five Agent-check
requirements: OpenAI, Anthropic, Gemini generation, Jev and Gemini Decisions.
Each requirement returns an ordinary verdict, and the Verifier returns its
ordinary aggregate verdict. Follow the existing gateway smoke pattern and
place the test in `sdks/wyrd-sdk-python/tests/smoke`.

The maintainer clarified two modes: ordinary smoke uses mocks without real
credentials; explicit execution through `mise.local.toml` uses live providers
and fails if required credentials are missing. Both use the same Verifier.
The maintainer also requires a Gemini Decisions image example similar to
Google's announcement.

## Constraints and non-goals

This supplement authorizes planning test-only work, not running live providers
during design/planning. No production changes, new credentials, dependencies,
storage or benchmark machinery are proposed.
Reuse public SDK authoring, the real WyrdTestServer, repository Postgres and
existing gateway configuration. Existing journeys retain exhaustive edge/error
proof; this is compact connected smoke proof. The five paths do not mean every
supported provider, model or operation: Vertex, streaming, tools and performance
qualification remain outside this request.

## Proposed implementation

### One Verifier and two upstream modes

Add `tests/smoke/test_verification_providers.py` with one pass-only story and a
fixture returning its declared `WyrdState`. Bind one `provider-verdicts` Verifier
to the root Service using `Service.verified_by`. A dummy subject Agent or extra
component is unnecessary; `state.run()` already observes the Service root.

The Verifier accepts text `answer` and image `scene`, has five named requirements
and explicitly uses `decide: all`. The first four judge whether the supplied
answer is the word `ready`. The fifth judges the image's cleanup action. Prompts
must judge actual evidence, rather than request `passed` regardless of input.

| Requirement | Existing public Prompt builder | How it produces a verdict |
| --- | --- | --- |
| `openai` | `Prompt.openai_chat` | Named Wyrd `verdict` response format. |
| `anthropic` | `Prompt.anthropic` | Named Wyrd `verdict` response format. |
| `gemini` | `Prompt.gemini` | Named Wyrd `verdict` response format. |
| `jev` | `Prompt.jev` | Typed Choice with canonical labels and `ChoiceTransform`. |
| `gemini-decisions` | `Prompt.gemini_decisions` | Image plus text; typed cleanup Choice with canonical labels and `ChoiceTransform`. |

Both decision providers use canonical `passed`/`failed`/`inconclusive` labels
and the same `ChoiceTransform`, selecting the relevant question key without an
`outcomes` map. Provider-specific evidence does not require a different policy.

All five Agents use `ExecutionRoute.wyrd_gateway` and one tool-free invocation.
Use the existing response-format owner for generation; never send a Verdict
schema to either native decision API.

Mock mode uses `WyrdTestServer(provider_base_url=..., verification_runtime=True)`
against a real local HTTP provider mock. Reuse the repository's native response
and request-recording patterns. The mock must serve the actual OpenAI,
Anthropic, Gemini GenerateContent, Jev SystemOne and Google Decisions routes;
unknown routes fail. The default server without an upstream override does not
dispatch provider calls, so it cannot substitute for this connected mock.

Live mode uses `WyrdTestServer(live_providers=True, verification_runtime=True)`.
Before starting it or making a paid call, require `OPENAI_API_KEY`,
`ANTHROPIC_API_KEY`, `GOOGLE_API_KEY` or `GEMINI_API_KEY`, and `TYPESAFE_API_KEY`.
Missing credentials fail with variable names only. Never fall back to mocks,
skip a requirement, or silently replace an inaccessible model in live mode.

Reuse smoke `deploy`, managed-secret submission and model selection. There are
four deployments/credential families and five protocol paths: add the Decisions
model and `decisions` capability to the existing Gemini deployment. Both Google
checks share its credential. Keep current generation/Jev model defaults and
`WYRD_SMOKE_<PROVIDER>_MODEL` overrides; the distinct Decisions model needs its
own `WYRD_SMOKE_GEMINI_DECISIONS_MODEL` override, default `gemini-decision-1`.
No fifth provider identity or separate credential bootstrap is needed.

Use the existing administrator client for declaration and verification, as the
Decisions authoring journeys do. The older smoke's gateway-only `live_invoker`
token does not grant Verifier execution. This example need not introduce another
permissions scenario or pretend that token is sufficient.

### Image inside the fifth requirement

Google's [announcement](https://blog.google/innovation-and-ai/technology/developers-tools/gemini-decisions-api/)
shows a breakroom counter image and a meeting note, with spill, cleanup and
severity questions. Recommend using its cleanup Choice as this smoke's image
judgment, retaining five outer requirements and five nominal invocations.
Existing deterministic journeys already cover all numeric and aggregation policies.

Use a small, valid, checked-in photo of a localized counter spill with a cloth
nearby. Inspect it before choosing it. Use a neutral filename and a context note
that does not reveal the answer. Bind the photo through `InputSlot.media`,
`wyrd.verify.File` and `${media:scene}` into `Prompt.gemini_decisions`; the result
is native text plus an inline image block. The other four checks bind only text.
This proves actual media upload/binding rather than forwarding a filename.

Use canonical Choice labels with descriptive criteria: `passed` means a small
spill needing a cloth; `failed` means a major spill or hazard needing professional
cleanup; `inconclusive` means no cleanup needed or insufficient evidence.
Apply `ChoiceTransform` without an `outcomes` map, just as for Jev.
The requirement means the scene calls for
simple local cleanup, not that the counter is already clean. A Choice policy
avoids introducing a confidence cutoff or brittle exact numeric score.

Prefer a local reusable photo to fetching Google's example during execution:
mock mode stays offline and both modes judge identical bytes. Choose the asset
during implementation; none was acquired or created in this design pass. The
header-only PNG in the current mocked media-binding journey is not a decodable
image and cannot serve as the real photo.

### Connected proof and runners

Execute `state.run().observe.verify("provider-verdicts", answer="ready", scene=...)`
once. Assert exactly the five expected IDs, every outcome `passed`, nonempty
reasons, no check errors and final `result.verdict == "passed"`. Assert public
result mappings directly. Failures should identify the requirement and preserve
scrubbed provider/check diagnostics; exact prose, confidence, probabilities,
token counts and latency are not smoke assertions.

In mock mode also inspect actual upstream deliveries: distinct native paths,
resolved models, bound text, appropriate output settings/native questions and
image MIME/decoded bytes matching the fixture. This prevents five repeated calls
to one deployment from masquerading as five-provider proof. No test-level retry
until a judgment happens to pass; retain existing transport retry behavior only.

Keep the initial live story pass-only, as proposed. The existing deterministic
journeys cover failed/inconclusive policy aggregation, provider errors and
tenancy. Any live refusal, error or inconclusive judgment fails this pass story.
Five logical invocations need not mean five HTTP attempts when transport retries.

The returned result suffices for this request; durable result read-back already
has task journeys. Do not add a recording wait or polling loop to execution.
Any later read-back assertion must use explicit harness flush and public reads
outside execution, preserving asynchronous recording.

Add a focused repository mock runner, provisionally `test:verification:smoke`,
reusing `py:setup`, the Postgres wrapper and migration task. Reuse the existing
operator-local `test:gateway:smoke:live:pass` task: the task catalog identifies
it as supplying provider keys through `pass` and forwarding pytest arguments.
The `pass` suffix names the credential source, not the expected verdict. Keep
that task and its secrets local; record the focused selector after the test
exists. The existing live inner runner explicitly sets nonsecret
`WYRD_SMOKE_LIVE=1` for this story. The new repository mock runner explicitly
selects mock mode. Credential presence alone never activates live mode. One
mode flag satisfies the two-mode requirement without a plugin or pytest CLI
extension. Do not read or edit local secrets during repository implementation.

The existing broad live runner selects all of `tests/smoke`; when it collects
this story, it must also explicitly select live mode so it cannot report mock
success as live proof. Older provider-specific tests may retain their skip
behavior; this new all-five test is strict. Update the smoke marker description
to acknowledge credential-free and opt-in live modes. Existing unit runners
select `tests/unit`, so this story is not accidentally added to that lane.

Affected owners: smoke test/setup, a reusable photo, task selection in
`mise.toml`, the pytest marker description and runner documentation. No proposed
production contract, export, schema, dependency or migration change. If live
execution reveals a product defect, diagnose its owner rather than compensating
in the test harness.

Verification during implementation: focused mock task; missing-live-credential
preflight proves zero provider calls; affected Python lint/type checks; then
explicit local live task recording source/model identities, five requirement
outcomes and the final verdict. No full gate or performance experiment is
justified by test-only work. Mock success is never reported as completed live proof.

## Evidence and rationale

The checked-in `mise.toml` defines `test:gateway:smoke:live` and its inner task.
During planning, `mise tasks ls --hidden` also confirmed the existing local
`test:gateway:smoke:live:pass` task, described as supplying provider keys from
`pass` and forwarding pytest arguments. This corrects the earlier design-only
assumption that the local entry point needed creating; no new live wrapper is
needed and no secret values were inspected.

Verified repository owners, inspected in the verdict-response-mapping worktree:

- `sdks/wyrd-sdk-python/tests/smoke/conftest.py::{deploy,model,live_gateway}`:
  four providers, model overrides, managed credentials, partial skips and
  always-live setup. Reuse setup owners, not that fixture unchanged for mocks.
- `tests/smoke/test_gateway_live_providers.py::test_live_providers_accept_the_generated_verdict_schema`:
  schema acceptance without Verifier execution or requirement aggregation.
- `tests/integration/test_gateway_decisions.py::{desk,judge,test_google_choice_check_becomes_the_verdict,test_google_media_binds_as_a_native_image_block}`:
  real SDK/server/native-gateway transform and media-binding paths.
- `tests/integration/test_gateway_jev.py::refund_desk`: corresponding Jev path.
- Python stubs for `Service.verified_by`, `WyrdState.run`, `Observe.verify`
  and `Prompt.gemini_decisions`: public root binding, execution and media inputs.
- Python `src/testing.rs::__enter__` and Rust test-server
  `with_gateway_provider_root_for_test`/`with_live_gateway_providers_for_test`:
  existing mutually exclusive native mock/live compositions.
- `architecture/wyrd-design.md`, Prompt, Verifier and recording sections:
  transformed versus direct verdicts, ordinary aggregation and asynchronous results.

Unprefixed test paths above are relative to `sdks/wyrd-sdk-python`.

Primary sources: the linked Google announcement and
[Google codelab](https://codelabs.developers.google.com/getting-started-with-gemini-decisions-api)
confirm `gemini-decision-1`, image/text inputs and typed decisions;
[TypeSafe Choice](https://docs.typesafe.ai/primitives/choice) confirms keyed label
selection. Protocol documentation does not prove this operator's account access
or the proposed photo's actual judgment. Model defaults were inspected, not
authenticated. No live call, test or benchmark was run for this research.

## Decisions and alternatives

Maintainer agreement: one Verifier, five Agent-check requirements, Python smoke
placement, per-requirement and final verdicts; ordinary mock execution and strict
explicit live execution; the image inside the fifth requirement, cleanup Choice,
Service-root binding, pass-only scope and constructor authoring. Planning reuses
the discovered existing local credential runner rather than duplicating it.

## Standards conflicts

No production architecture change is proposed. `TESTING.md`'s general client
journey checklist requires checked-in YAML, while this packet's
`tasks/README.md#verification-ownership` expressly requires actual constructors
for authoring proof. Recommend continuing that packet-specific constructor
pattern here, making typed questions/transforms and live model overrides
visible without synthesizing/editing YAML. The maintainer agreed to that
continuation; REQ-015 records this story-specific choice, not a blanket exception.

The existing smoke marker describes live-only tests and the fixture skips
missing credentials. The maintainer has expressly chosen different semantics
for this new story. Update their descriptions at the owner, preserving older
tests rather than silently rewriting the entire smoke suite.

## Open questions

No unresolved material decision. Photo selection, mock fixture layout, prompt
wording, helper placement and appropriate timeout values remain private
implementation choices. Actual model access and image judgment remain untested
until the explicit live execution.

## Handoff

Ready for the requested supplemental TASK-004 under approved spec revision 4.
Use its ordered scenarios as the implementation evidence record. Design and
planning do not themselves run live providers, implement, commit or review code.
