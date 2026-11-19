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
        prompt=Prompt.openai_chat(model("openai"), messages=instruction, response_format="verdict"),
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
        prompt=Prompt.gemini(model("gemini"), messages=instruction, response_format="verdict"),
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
