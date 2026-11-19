from pathlib import Path

import pytest
from wyrd.client import WyrdClient
from wyrd.prompt import Prompt
from wyrd.prompt.decisions import ChoiceQuestion, NoulQuestion, ScoreQuestion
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

POLICY = (
    b"# Returns\n"
    b"Returned items are refunded within 30 days of approval.\n"
    b"Items can be sent back within 30 days of delivery.\n"
)
"""A return policy whose third line, not its look-alike second, supports the OpenAI claim."""


@pytest.mark.smoke
def test_five_providers_verify_one_service(provider_client: WyrdClient) -> None:
    statement = "The report is exactly the word ready."
    instruction = "Judge this requirement: ${claim}\nReport: ${answer}"
    text_inputs = {"claim": "requirement.statement", "answer": "inputs.answer"}

    # The OpenAI judge searches a mounted policy and cites the passage that settles its claim.
    openai = Agent(
        "openai-judge",
        prompt=Prompt.openai_responses(
            model("openai"),
            messages=(
                "Judge this requirement: ${claim}\n"
                "Search or read /inputs/policy.md with view evidence, then cite the "
                "reference of the one passage that settles it."
            ),
            response_format="verdict",
        ),
        tool_names=["fs.search", "fs.read"],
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
            input="${media:scene}\nBreakroom counter check before the 9 AM client meeting.",
            questions={
                "has_spill": NoulQuestion(
                    instructions="Is there an uncleaned liquid spill on the counter?"
                ),
                "next_action": ChoiceQuestion(
                    instructions="Which cleanup action fits the scene?",
                    criteria={
                        "wipe_with_cloth": "Small counter spill with a cloth or towel already nearby.",
                        "dispatch_janitorial": "Large floor hazard, broken glass, or active leak.",
                        "ready_for_meeting": "Counter is clean and ready.",
                    },
                ),
                "severity": ScoreQuestion(
                    instructions="Rate the severity of the counter mess.",
                    criteria=[
                        "Clean and ready.",
                        "Minor localized spill.",
                        "Major spill or safety hazard.",
                    ],
                ),
            },
        ),
        execution_route=ExecutionRoute.wyrd_gateway(deployment="gemini"),
    )

    verifier = Verifier(
        "provider-verdicts",
        inputs={
            "answer": str,
            "scene": InputSlot.media(["jpeg"]),
            "policy": InputSlot.media(["markdown"]),
        },
        requirements=[
            Requirement(
                "openai",
                "Items can be returned within 30 days of delivery.",
                Check.agent(
                    openai,
                    inputs={"claim": "requirement.statement"},
                    workspace={"/inputs/policy.md": "inputs.policy"},
                ),
            ),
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
                    verdict_transform=ChoiceTransform(
                        question="next_action",
                        outcomes={
                            "wipe_with_cloth": "passed",
                            "dispatch_janitorial": "failed",
                            "ready_for_meeting": "failed",
                        },
                    ),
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
        policy=File(POLICY, format="markdown"),
    )

    assert {item["id"]: item["outcome"] for item in result.requirements} == {
        "openai": "passed",
        "anthropic": "passed",
        "gemini": "passed",
        "jev": "passed",
        "gemini-decisions": "passed",
    }, result.requirements
    assert result.verdict == "passed", result.requirements
    # Line 2 looks alike but is about refunds; line 3 says the claim in other words.
    [openai_result] = [item for item in result.requirements if item["id"] == "openai"]
    assert openai_result["citations"] == [
        {"slot": "policy", "locator": {"lines": {"start": 3, "end": 3}}}
    ], openai_result
