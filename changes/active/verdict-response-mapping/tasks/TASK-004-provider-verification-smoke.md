---
id: TASK-004
kind: implementation
status: proposed
spec: SPEC-verdict-response-mapping
spec_revision: 4
requirements: [REQ-015]
depends_on: [TASK-003]
---

# Verify five providers with one mock/live smoke story

## Outcome and approach

An operator runs one Python SDK story that declares one Service-bound Verifier,
receives five passing Agent-check verdicts and one passing final verdict. Ordinary
smoke uses native HTTP mocks; the existing explicitly selected local live task
uses real providers and refuses incomplete credentials before any provider call.
The Gemini Decisions check includes a real image. This is the test-only
REQ-015/J9 supplement, reusing TASK-003's Google/media support and its predecessor
outputs; no new production behavior is requested.

Follow [the finalized smoke design](../design/live-verification-smoke.md),
especially One Verifier and two upstream modes, Image inside the fifth requirement,
and Connected proof and runners. Use public constructor authoring as explicitly
approved for this story. Keep setup in fixtures and assertions in the test body.

## Existing owners and inputs

Extend `sdks/wyrd-sdk-python/tests/smoke` using its `conftest.py` deployment,
credential and model owners. Add one story file, provisionally
`test_verification_providers.py`, and one valid reusable local photo. Reuse the
native HTTP mock patterns in the existing Python gateway/Decisions journeys;
do not mock the SDK, gateway, checks or Verifier engine. Use repository Postgres
and `WyrdTestServer` with verification runtime plus either mock upstreams or live
endpoints. Its default no-dispatch configuration is insufficient.

The graph uses Service-root binding and explicit `decide: all`. Four checks
judge supplied text `ready`; Gemini Decisions judges a small counter-spill photo
through its media slot. OpenAI/Anthropic/Gemini generation emit named Verdicts;
Jev and Decisions both use canonical `passed`/`failed`/`inconclusive` labels and
`ChoiceTransform`, selecting their question keys without an `outcomes` map.
Reuse four deployments
and credentials, adding the Decisions model/capability to Gemini. Use existing
model overrides plus the distinct Decisions override identified in the design.
Use the existing administrator client for declaration/verification, not the
gateway-only smoke caller token.

## Ordered acceptance and implementation evidence

Add actual assertion locations, focused commands, expected missing-behavior RED,
GREEN results and limitations to these entries as implementation proceeds. Do
not manufacture a failing product change where existing behavior already works.

1. **The shared Verifier passes through native mocks** — REQ-015/J9. With no
   operator keys, a real server/Postgres and local native responses, declare the
   five-check graph and execute it with `ready` and the inspected photo. Assert
   exactly the five IDs, each passed with a nonempty reason and no check error,
   then the final passed verdict. Inspect the five native requests, resolved
   models and bound inputs; generation uses the normal output format and
   decision APIs use native questions. The Decisions image block's MIME and
   decoded bytes match the fixture, and only that check receives the image.
   Tier-1 SDK → server → gateway → native HTTP mock → SDK proof. A behavioral
   RED is a wrong/missing native delivery, image or returned judgment after
   setup succeeds; compilation/setup errors are not RED. Existing production
   behavior may already be GREEN; preserve that honest test-only history.

2. **Explicit live mode refuses missing keys without dispatch** — REQ-015.
   Select live mode with each credential family absent in turn (both Google
   aliases absent for its case). Assert failure naming only missing variables,
   before provider IO; no skip, mock fallback or reduced requirement list.
   Conversely, ordinary mock mode stays mock even when operator keys are
   present. Use a bounded fixture/preflight test and existing request recording;
   do not make paid calls to test absence. Initial RED is current partial-skip
   behavior or an unguarded live dispatch; a unit test alone does not replace
   scenario 1's connected proof.

3. **Existing live selection executes the same complete graph** — REQ-015.
   Wire a focused credential-free repository mock task, provisionally
   `test:verification:smoke`, through existing Python setup/Postgres/migration
   owners. The existing local `test:gateway:smoke:live:pass` supplies keys through
   `pass` and forwards pytest selection; reuse it without creating a second
   credential wrapper. Ensure the existing live inner runner explicitly selects
   live mode for this story and the mock runner explicitly selects mock mode.
   With all four credential families, run the same five-check graph and photo
   against real endpoints and assert the same outcomes. Record model/source
   identities and the actual command/results. No exact prose/confidence/latency
   assertions or retry-until-pass loop. Tier-1 live integration; missing routing
   or capability wiring is RED, while actual external execution may pass first
   time. No live success may be claimed from a mock run.

Keep older provider-specific smoke skip behavior intact. Update smoke marker
and runner documentation to explain these two modes and the focused selector.
Fixture choice, prompt wording, helpers and timeouts are implementation-owned.
If required live access is unavailable, complete mock/check work and report the
precise blocked live proof; do not mark this task implemented without it.

## Focused verification and limits

The new story belongs to Python smoke tier 1. Existing environment owners are
`py:setup`, `scripts/postgres/with-test-postgres.sh`, `db:migrate:all:inner` and
`test:gateway:smoke:live:inner`. Record actual test names/selectors and focused
commands after adding tests and before RED; none are invented by this plan.
Run the new mock task and the focused local live task, plus
`mise run py:format:check`, `mise run py:lints`, `mise run py:typecheck` and
`git diff --check`. Verify runner selection without invoking unrelated paid
smoke tests. Maintain documentation of the local command without exposing or
editing local secrets. No whole gateway suite, SDK aggregate, codegen or
benchmark is required by this test-only supplement.

No production changes, dependencies, migrations, new credential families,
sixth requirement, additional result storage, recording waits or live negative
policy matrix. Existing transport retries and asynchronous recording remain.
Report defects at their owning boundary instead of hiding them in this harness.
