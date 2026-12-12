"""Control B (Gemini): multi-turn GenerateContent tool loop without Wyrd citation enforcement."""

from __future__ import annotations

import time
from dataclasses import dataclass
from typing import Any

from ...corpus import PolicyCorpus, PolicyQuestion
from ...grader import ArmAnswer
from ..common import (
    GEMINI_THINKING_BUDGET,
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
class GeminiControlToolsArm:
    """Multi-turn Gemini GenerateContent tool loop over plain local document tools."""

    model: str
    corpus: PolicyCorpus

    def __enter__(self) -> GeminiControlToolsArm:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        return None

    def ask(self, question: PolicyQuestion) -> ArmAnswer:
        """Run a plain Gemini tool loop and return self-reported citations."""
        from google import genai
        from google.genai import types

        started = time.monotonic()
        total_in = total_cached = total_out = turns = 0
        any_cached = False

        try:
            client = genai.Client(api_key=require_api_key("gemini"))
            decls = [
                types.FunctionDeclaration(
                    name=t["name"],
                    description=t["description"],
                    parameters_json_schema=t["parameters"],
                )
                for t in plain_tool_schemas()
            ]
            contents: list[Any] = [
                types.Content(
                    role="user", parts=[types.Part.from_text(text=question_text(question))]
                )
            ]
            trace: list[dict[str, Any]] = []

            for _ in range(MAX_ITERATIONS):
                turns += 1
                resp = client.models.generate_content(
                    model=self.model,
                    contents=contents,
                    config=types.GenerateContentConfig(
                        system_instruction=SYSTEM_INSTRUCTION,
                        tools=[types.Tool(function_declarations=decls)],
                        response_mime_type="application/json",
                        response_json_schema=control_json_schema(),
                        max_output_tokens=MAX_OUTPUT_TOKENS,
                        thinking_config=types.ThinkingConfig(
                            thinking_budget=GEMINI_THINKING_BUDGET
                        ),
                    ),
                )
                um = resp.usage_metadata
                total_in += int(getattr(um, "prompt_token_count", 0) or 0)
                total_out += int(getattr(um, "candidates_token_count", 0) or 0)
                c = getattr(um, "cached_content_token_count", None)
                if c is not None:
                    total_cached += int(c)
                    any_cached = True

                fn_calls = list(resp.function_calls or [])
                if not fn_calls:
                    payload = parse_control_json(resp.text or "")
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
                        transcript={"tool_trace": trace, "final_text": resp.text},
                    )
                if resp.candidates and resp.candidates[0].content is not None:
                    contents.append(resp.candidates[0].content)
                resp_parts = []
                for fc in fn_calls:
                    args = dict(fc.args or {})
                    trace.append({"tool": fc.name or "", "arguments": args})
                    resp_parts.append(
                        types.Part.from_function_response(
                            name=fc.name or "",
                            response=execute_plain_tool(self.corpus, fc.name or "", args),
                        )
                    )
                contents.append(types.Content(role="user", parts=resp_parts))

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
