---
id: TASK-004
kind: implementation
status: superseded
spec: SPEC-verdict-response-mapping
spec_revision: 5
requirements: [REQ-015]
depends_on: [TASK-003]
---

# One readable provider verification example

The maintainer approved this rewritten task and its complete expected code on
2026-11-19. Its implementation subsequently landed in `deb75166d`/`cd52ba588`,
with Decisions-example refinements in `a8213aa58`/`ba5614ca6`. No completion
evidence was recorded here. On the maintainer's approval of citation behavior,
[TASK-005](TASK-005-optional-citations-and-provider-smoke.md) takes over all
remaining corrections and mock/live proof under spec revision 6. This task is
superseded, not complete; the retained code below records the approved example
shape and is not another active implementation assignment.

## Implement this

Put one example-style test in
`sdks/wyrd-sdk-python/tests/smoke/test_verification_providers.py`.
The developer reads the five Agents, one Verifier with five explicit requirements,
one Service, and one `observe.verify` call in order. The same test runs against
native provider mocks normally and real providers through the existing local
live command. Gemini Decisions receives a real counter-spill photograph.

Replace the rejected implementation; do not rearrange its machinery. The code
below is the expected test, not pseudocode. Only prompt wording, formatting and
an equivalent existing import location may change without changing its shape.

```python
from pathlib import Path

import pytest
from wyrd.client import WyrdClient
from wyrd.prompt import Prompt
from wyrd.prompt.decisions import ChoiceQuestion
from wyrd.state import WyrdState
from wyrd.verify import (
    Agent,
    Check,
    ChoiceTransform,
    ExecutionRoute,
    File,
    InputSlot,
    Requirement,
    Service,
    Verifier,
)

from .conftest import model


@pytest.mark.smoke
def test_five_providers_verify_one_service(provider_client: WyrdClient) -> None:
    statement = "The report is exactly the word ready."
    instruction = "Judge this requirement: ${claim}\nReport: ${answer}"
    text_inputs = {"claim": "requirement.statement", "answer": "inputs.answer"}

    openai = Agent(
        "openai-judge",
        prompt=Prompt.openai_chat(
            model("openai"), messages=instruction, response_format="verdict"
        ),
        execution_route=ExecutionRoute.wyrd_gateway(deployment="openai"),
    )
    anthropic = Agent(
        "anthropic-judge",
        prompt=Prompt.anthropic(
            model("anthropic"), messages=instruction, response_format="verdict"
        ),
        execution_route=ExecutionRoute.wyrd_gateway(deployment="anthropic"),
    )
    gemini = Agent(
        "gemini-judge",
        prompt=Prompt.gemini(
            model("gemini"), messages=instruction, response_format="verdict"
        ),
        execution_route=ExecutionRoute.wyrd_gateway(deployment="gemini"),
    )
    jev = Agent(
        "jev-judge",
        prompt=Prompt.jev(
            model("jev"),
            state="${answer}",
            questions={
                "ready": ChoiceQuestion(
                    instructions=statement,
                    criteria={
                        "passed": "The report is exactly the word ready.",
                        "failed": "The report contains something else.",
                        "inconclusive": "There is not enough evidence to judge.",
                    },
                )
            },
        ),
        execution_route=ExecutionRoute.wyrd_gateway(deployment="jev"),
    )
    decisions = Agent(
        "gemini-decisions-judge",
        prompt=Prompt.gemini_decisions(
            model("gemini_decisions"),
            input="Counter before the meeting: ${media:scene}",
            questions={
                "cleanup": ChoiceQuestion(
                    instructions="What cleanup does the counter in the photo need?",
                    criteria={
                        "passed": "A small spill that a cloth can wipe up.",
                        "failed": "A major spill or hazard needing professional cleanup.",
                        "inconclusive": "No cleanup needed, or insufficient visual evidence.",
                    },
                )
            },
        ),
        execution_route=ExecutionRoute.wyrd_gateway(deployment="gemini"),
    )

    verifier = Verifier(
        "provider-verdicts",
        inputs={"answer": str, "scene": InputSlot.media(["jpeg"])},
        requirements=[
            Requirement("openai", statement, Check.agent(openai, inputs=text_inputs)),
            Requirement("anthropic", statement, Check.agent(anthropic, inputs=text_inputs)),
            Requirement("gemini", statement, Check.agent(gemini, inputs=text_inputs)),
            Requirement(
                "jev",
                statement,
                Check.agent(
                    jev,
                    inputs={"answer": "inputs.answer"},
                    verdict_transform=ChoiceTransform(question="ready"),
                ),
            ),
            Requirement(
                "gemini-decisions",
                "The counter needs only a cloth to clean up a small spill.",
                Check.agent(
                    decisions,
                    inputs={"scene": "inputs.scene"},
                    verdict_transform=ChoiceTransform(question="cleanup"),
                ),
            ),
        ],
        decide="all",
    )
    service = Service("provider-example").verified_by([verifier])
    state = WyrdState.declare(service, client=provider_client)

    result = state.run().observe.verify(
        "provider-verdicts",
        answer="ready",
        scene=File(Path(__file__).with_name("breakroom-counter.jpg"), format="jpeg"),
    )

    assert {item["id"]: item["outcome"] for item in result.requirements} == {
        "openai": "passed",
        "anthropic": "passed",
        "gemini": "passed",
        "jev": "passed",
        "gemini-decisions": "passed",
    }, result.requirements
    assert result.verdict == "passed", result.requirements
```

## Infrastructure: reuse these owners

`provider_client` is a fixture in smoke `conftest.py` yielding an ordinary
`WyrdClient`. It owns only server/deployment setup and teardown, never the Agents,
Verifier, Service, image input or assertions above.

- Normal mode: real `WyrdTestServer` plus repository Postgres, with the gateway
  pointed at the existing native HTTP mock. Use synthetic test keys only.
- Live mode: the same server configured with `live_providers=True`; submit the
  operator's existing keys through the existing smoke `deploy` helper. Enable
  verification runtime in both modes. Require all four credential families;
  fail setup if one is missing. Credential presence never chooses live mode.
- Reuse `tests/smoke/conftest.py::{model,secret,deploy,deployed_models}`. Add the
  Decisions model to the Gemini deployment with its `decisions` capability and
  existing Google credential. Default it to `gemini-decision-1`, using the
  existing model-override convention. Do not add another provider identity.
- Extend the existing `tests/integration/gateway/support.py::Upstream`; it
  already owns native OpenAI, Anthropic, Gemini and Jev HTTP handling. It currently
  returns greetings and a Jev Noul, so add narrowly selectable successful Verdict
  and Choice responses plus the missing Decisions route, preserving existing
  defaults. Do not write another provider handler or repeat response envelopes.
  Promote that existing mock and its minimal recording types into common Python
  test support for both suites; leave Bifrost/evidence readers in their current
  owner. The test above must not import another test suite's internals.
- Check in a real, decodable JPEG photo of a small counter spill with a cloth
  nearby. Inspect it; use a neutral filename/context. Do not substitute another
  generated drawing or a file containing only an image header. No runtime image
  download is needed.

Keep infrastructure small and conventional: fixture/context-manager lifecycle,
existing provider responses and one explicit mock/live setting. No `Desk`
wrapper, provider factory/framework, dynamic check/statement dictionaries,
request-body inspection in the example, or extra credential-test matrix. Do not
move the rejected code into `conftest.py` and call it reuse.

## Connected proof and completion evidence

REQ-015 is the sole supplemental obligation; prior TASK-001–003 policy/contract
coverage remains in place.

1. Run this exact example with mock providers through a focused repository
   smoke task using existing Python setup, Postgres and migration owners.
   All five requirement outcomes and the final verdict pass. Extend the existing
   mock only as needed to make this connected story work. Record any genuine
   behavioral RED and GREEN; existing product behavior may already pass.
2. Select this same test through the existing local
   `test:gateway:smoke:live:pass` workflow. That task supplies keys from `pass`;
   its suffix does not name the expected verdict. Explicit live selection changes
   fixture configuration only. All five requirement outcomes and the final
   verdict pass against actual providers. Missing credentials fail fixture setup;
   do not add a matrix of preflight tests or retry until a judgment passes.

Record actual selectors/commands once the test exists, model/source identities
and mock/live results here. Both executions are SDK → real server/Postgres →
real gateway → native upstream → SDK; only the mock run replaces the upstream.
Run affected Python format/lint/type checks and existing focused consumers of
shared mock code that changes. Use owning mise tasks; no broad live sweep or
whole-repository gate. If live access is unavailable, say exactly which proof
remains blocked instead of claiming completion from mocks.

No production behavior, dependencies, migrations, new result storage or recording
waits. Update runner descriptions only where needed to select this test correctly.
Do not restore the rejected packet's native-payload assertions or acceptance
matrix: this task proves the visible developer workflow.
