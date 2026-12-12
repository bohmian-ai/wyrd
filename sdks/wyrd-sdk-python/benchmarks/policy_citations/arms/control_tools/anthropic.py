"""Control B (Anthropic): multi-turn Messages tool loop without Wyrd citation enforcement."""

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
    SYSTEM_INSTRUCTION,
    control_json_schema,
    estimate_control_cost,
    parse_control_json,
    question_text,
    require_api_key,
    to_observed_citations,
)
from .tools import execute_plain_tool, plain_tool_schemas


@dataclass
class AnthropicControlToolsArm:
    """Multi-turn Anthropic Messages tool loop over plain local document tools."""

    model: str
    corpus: PolicyCorpus

    def __enter__(self) -> AnthropicControlToolsArm:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        return None

    def ask(self, question: PolicyQuestion) -> ArmAnswer:
        """Run a plain Anthropic tool loop and return self-reported citations."""
        import anthropic

        started = time.monotonic()
        total_in = total_cached = total_out = turns = 0
        any_cached = False

        try:
            client = anthropic.Anthropic(api_key=require_api_key("anthropic"))
            tools = [
                {
                    "name": t["name"],
                    "description": t["description"],
                    "input_schema": t["parameters"],
                }
                for t in plain_tool_schemas()
            ]
            messages: list[dict[str, Any]] = [{"role": "user", "content": question_text(question)}]
            trace: list[dict[str, Any]] = []

            for _ in range(MAX_ITERATIONS):
                turns += 1
                resp = client.messages.create(
                    model=self.model,
                    max_tokens=MAX_OUTPUT_TOKENS,
                    system=SYSTEM_INSTRUCTION,
                    tools=tools,  # type: ignore[arg-type]
                    messages=messages,  # type: ignore[arg-type]
                    output_config={
                        "format": {"type": "json_schema", "schema": control_json_schema()}
                    },
                )
                total_in += int(getattr(resp.usage, "input_tokens", 0) or 0)
                total_out += int(getattr(resp.usage, "output_tokens", 0) or 0)
                c = getattr(resp.usage, "cache_read_input_tokens", None)
                if c is not None:
                    total_cached += int(c)
                    any_cached = True

                tool_uses = [b for b in resp.content if getattr(b, "type", "") == "tool_use"]
                if not tool_uses:
                    text = "".join(
                        getattr(b, "text", "")
                        for b in resp.content
                        if getattr(b, "type", "") == "text"
                    )
                    payload = parse_control_json(text)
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
                        tool_calls=tuple(t["tool"] for t in trace),
                        transcript={"tool_trace": trace, "final_text": text},
                    )
                messages.append(
                    {"role": "assistant", "content": [b.model_dump() for b in resp.content]}
                )
                tool_results = []
                for tu in tool_uses:
                    args = dict(tu.input or {})
                    trace.append({"tool": tu.name, "arguments": args})
                    tool_results.append(
                        {
                            "type": "tool_result",
                            "tool_use_id": tu.id,
                            "content": json.dumps(execute_plain_tool(self.corpus, tu.name, args)),
                        }
                    )
                messages.append({"role": "user", "content": tool_results})

            return ArmAnswer(
                status="error",
                answer=None,
                citations=(),
                turns=turns,
                input_tokens=total_in,
                cached_input_tokens=total_cached if any_cached else None,
                output_tokens=total_out,
                elapsed_seconds=time.monotonic() - started,
                error=f"exceeded max_iterations ({MAX_ITERATIONS})",
                tool_calls=tuple(t["tool"] for t in trace),
                transcript={"tool_trace": trace},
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
