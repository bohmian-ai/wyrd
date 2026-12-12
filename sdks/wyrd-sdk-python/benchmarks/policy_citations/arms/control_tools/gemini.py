"""Control B (Gemini): multi-turn GenerateContent tool loop without Wyrd citation enforcement."""

from __future__ import annotations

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
    parse_control_json,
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
                (
                    f"Question: {question.question}\n"
                    "Inspect the relevant pages/rows with tools, then return the JSON answer."
                )
            ]

            for _ in range(MAX_ITERATIONS):
                turns += 1
                resp = client.models.generate_content(
                    model=self.model,
                    contents=contents,
                    config=types.GenerateContentConfig(
                        system_instruction=SHARED_SYSTEM_RULES,
                        tools=[types.Tool(function_declarations=decls)],
                        response_mime_type="application/json",
                        response_json_schema=control_json_schema(),
                        max_output_tokens=MAX_OUTPUT_TOKENS,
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
                    return ArmAnswer(
                        status=payload.status,
                        answer=payload.answer,
                        citations=to_observed_citations(payload.citations),
                        turns=turns,
                        input_tokens=total_in,
                        cached_input_tokens=total_cached if any_cached else None,
                        output_tokens=total_out,
                        elapsed_seconds=time.monotonic() - started,
                    )
                if resp.candidates and resp.candidates[0].content is not None:
                    contents.append(resp.candidates[0].content)
                resp_parts = [
                    types.Part.from_function_response(
                        name=fc.name or "",
                        response=execute_plain_tool(
                            self.corpus, fc.name or "", dict(fc.args or {})
                        ),
                    )
                    for fc in fn_calls
                ]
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
