# Five-provider verification example

Status: finalized

## Agreed outcome

One readable Python SDK example in `tests/smoke`: five named judge Agents,
one Verifier with five explicit requirements, one Service, one
`observe.verify` call, and direct assertions on requirement/final verdicts.
The complete expected code is in
[TASK-004](../tasks/TASK-004-provider-verification-smoke.md); it is not repeated here.

OpenAI, Anthropic and Gemini generation return Wyrd Verdicts directly. Jev and
Gemini Decisions both use canonical Choice labels and `ChoiceTransform`.
The first four checks judge `ready`; Decisions judges a real counter-spill photo
through normal File/media binding, similar to the
[Google example](https://blog.google/innovation-and-ai/technology/developers-tools/gemini-decisions-api/).

## Implementation boundary

Keep all authoring and the verification call in the example. One ordinary
client fixture configures and tears down the existing server/deployments:
normal mode uses native HTTP mocks; explicit local live mode uses real
providers. Both use repository Postgres and verification runtime. Live mode
requires all four credential families; it fails setup instead of skipping or
falling back. Existing local `test:gateway:smoke:live:pass` supplies credentials
through `pass`. Credential presence never opts into live execution.

Reuse the smoke deployment/model helpers and extend the existing native mock
owner at `tests/integration/gateway/support.py::Upstream`. It handles four
protocols but needs successful judgment responses and the Decisions route.
Share that existing implementation at common test scope without copying it;
preserve current defaults and leave unrelated evidence/Bifrost helpers alone.
No duplicate handler, Desk wrapper, response framework, dynamic declaration
assembly, native-request assertion matrix or extra credential-test matrix.

## Rejection and authority

The earlier design was overexpanded and its implementation was rejected.
Specification revision 5 and rewritten TASK-004 supersede those instructions.
A synthetic illustration is not the agreed photo. Moving the rejected
machinery into fixtures does not satisfy the rewrite.

No unresolved product decision. Photo selection and minimal shared mock/fixture
mechanics are implementation-owned. No production changes, new dependencies,
recording waits, benchmarks or additional language surfaces are proposed.
Planning writes the expected example only; it does not execute live providers.
