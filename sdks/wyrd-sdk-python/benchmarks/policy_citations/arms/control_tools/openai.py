"""Control B (OpenAI): multi-turn Responses tool loop without Wyrd citation enforcement."""

from __future__ import annotations

import json
import time
from dataclasses import dataclass
from typing import Any

from ...corpus import PolicyCorpus, PolicyQuestion
from ...grader import ArmAnswer
from ..common import (
    MAX_ITERATIONS,
    MAX_OUTPUT_TOKENS,
    SHARED_SYSTEM_RULES,
    control_json_schema,
    estimate_control_cost,
    parse_control_json,
    require_api_key,
    to_observed_citations,
)
from .tools import execute_plain_tool, plain_tool_schemas


@dataclass
class OpenAIControlToolsArm:
    """Multi-turn OpenAI Responses tool loop over plain local document tools."""

    model: str
    corpus: PolicyCorpus

    def __enter__(self) -> OpenAIControlToolsArm:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        return None

    def ask(self, question: PolicyQuestion) -> ArmAnswer:
        """Run a plain OpenAI tool loop and return self-reported citations."""
        import openai

        started = time.monotonic()
        total_in = total_cached = total_out = turns = 0
        any_cached = False

        try:
            client = openai.OpenAI(api_key=require_api_key("openai"))
            tools = [
                {
                    "type": "function",
                    "name": t["name"],
                    "description": t["description"],
                    "parameters": t["parameters"],
                    "strict": True,
                }
                for t in plain_tool_schemas()
            ]
            conversation: list[dict[str, Any]] = [
                {
                    "role": "user",
                    "content": (
                        f"Question: {question.question}\n"
                        "Use the document reading tools to inspect the relevant pages/rows, then "
                        "return the structured JSON answer with exact citations."
                    ),
                }
            ]

            for _ in range(MAX_ITERATIONS):
                turns += 1
                resp = client.responses.create(
                    model=self.model,
                    instructions=(
                        f"{SHARED_SYSTEM_RULES} You have plain document tools; batch independent "
                        "tool calls in one turn when reading multiple pages/rows."
                    ),
                    input=conversation,  # type: ignore[arg-type]
                    tools=tools,  # type: ignore[arg-type]
                    reasoning={"effort": "low"},
                    max_output_tokens=MAX_OUTPUT_TOKENS,
                    text={
                        "format": {
                            "type": "json_schema",
                            "name": "policy_control_answer",
                            "strict": True,
                            "schema": control_json_schema(),
                        }
                    },
                )
                u = resp.usage
                total_in += int(getattr(u, "input_tokens", 0) or 0)
                total_out += int(getattr(u, "output_tokens", 0) or 0)
                details = getattr(u, "input_tokens_details", None)
                if details is not None and getattr(details, "cached_tokens", None) is not None:
                    total_cached += int(details.cached_tokens)
                    any_cached = True

                calls = [
                    item for item in resp.output if getattr(item, "type", "") == "function_call"
                ]
                if not calls:
                    payload = parse_control_json(resp.output_text)
                    cached_val = total_cached if any_cached else None
                    return ArmAnswer(
                        status=payload.status,
                        answer=payload.answer,
                        citations=to_observed_citations(payload.citations),
                        turns=turns,
                        input_tokens=total_in,
                        cached_input_tokens=cached_val,
                        output_tokens=total_out,
                        cost_usd=estimate_control_cost(self.model, total_in, cached_val, total_out),
                        elapsed_seconds=time.monotonic() - started,
                    )

                for item in resp.output:
                    conversation.append(item.model_dump(exclude_none=True))
                for call in calls:
                    args = json.loads(call.arguments) if call.arguments else {}
                    out = execute_plain_tool(self.corpus, call.name, args)
                    conversation.append(
                        {
                            "type": "function_call_output",
                            "call_id": call.call_id,
                            "output": json.dumps(out),
                        }
                    )

            cached_val = total_cached if any_cached else None
            return ArmAnswer(
                status="error",
                answer=None,
                citations=(),
                turns=turns,
                input_tokens=total_in,
                cached_input_tokens=cached_val,
                output_tokens=total_out,
                cost_usd=estimate_control_cost(self.model, total_in, cached_val, total_out),
                elapsed_seconds=time.monotonic() - started,
                error=f"exceeded max_iterations ({MAX_ITERATIONS})",
            )
        except Exception as exc:
            return ArmAnswer(
                status="error",
                answer=None,
                citations=(),
                turns=turns,
                input_tokens=total_in,
                cached_input_tokens=total_cached if any_cached else None,
                output_tokens=total_out,
                elapsed_seconds=time.monotonic() - started,
                error=f"{type(exc).__name__}: {exc}",
            )
