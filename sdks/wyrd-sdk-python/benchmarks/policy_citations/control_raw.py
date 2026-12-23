"""Control A: one call to the provider's native API with every document attached.

The model answers with citations it claims itself; nothing checks them before grading.
"""

from __future__ import annotations

import base64
import time
from dataclasses import dataclass

import anthropic
import openai
from google import genai
from google.genai import types

from .corpus import FEE_SCHEDULE_FILE, PolicyCorpus, PolicyQuestion
from .grader import ArmAnswer
from .task import (
    CONTROL_ANSWER_SCHEMA,
    GEMINI_THINKING_BUDGET,
    MAX_OUTPUT_TOKENS,
    MODELS,
    OPENAI_REASONING,
    SYSTEM_INSTRUCTION,
    Usage,
    api_key,
    question_text,
)


@dataclass(frozen=True)
class ControlRawArm:
    """Control A for one model."""

    model: str
    corpus: PolicyCorpus

    def ask(self, question: PolicyQuestion) -> ArmAnswer:
        """Ask ``question`` once with both PDFs and the CSV attached."""
        usage = Usage(self.model, time.monotonic())
        ask = {"openai": _ask_openai, "anthropic": _ask_anthropic, "gemini": _ask_gemini}
        try:
            text = ask[MODELS[self.model]](self.model, self.corpus, question_text(question), usage)
            return usage.answer(text)
        except Exception as error:  # a failed call is a graded error trial, not a stopped run
            return usage.error(f"{type(error).__name__}: {error}")


def _csv_text(corpus: PolicyCorpus) -> str:
    """The fee schedule as a labelled text part: no provider accepts a CSV attachment."""
    return f"File: {FEE_SCHEDULE_FILE}\n```csv\n{corpus.fee_csv_bytes.decode('utf-8')}```"


def _base64(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def _ask_openai(model: str, corpus: PolicyCorpus, question: str, usage: Usage) -> str:
    client = openai.OpenAI(api_key=api_key("openai"))
    pdfs = [
        {
            "type": "input_file",
            "filename": name,
            "file_data": f"data:application/pdf;base64,{_base64(data)}",
        }
        for name, data in corpus.pdfs()
    ]
    response = client.responses.create(
        model=model,
        instructions=SYSTEM_INSTRUCTION,
        input=[
            {
                "role": "user",
                "content": [
                    *pdfs,
                    {"type": "input_text", "text": _csv_text(corpus)},
                    {"type": "input_text", "text": question},
                ],
            }
        ],
        reasoning=OPENAI_REASONING,
        max_output_tokens=MAX_OUTPUT_TOKENS,
        text={
            "format": {
                "type": "json_schema",
                "name": "policy_control_answer",
                "strict": True,
                "schema": CONTROL_ANSWER_SCHEMA,
            }
        },
    )
    usage.record_openai(response.usage)
    return response.output_text


def _ask_anthropic(model: str, corpus: PolicyCorpus, question: str, usage: Usage) -> str:
    client = anthropic.Anthropic(api_key=api_key("anthropic"))
    pdfs = [
        {
            "type": "document",
            "title": name,
            "source": {"type": "base64", "media_type": "application/pdf", "data": _base64(data)},
        }
        for name, data in corpus.pdfs()
    ]
    response = client.messages.create(
        model=model,
        max_tokens=MAX_OUTPUT_TOKENS,
        system=SYSTEM_INSTRUCTION,
        messages=[
            {
                "role": "user",
                "content": [
                    *pdfs,
                    {"type": "text", "text": _csv_text(corpus)},
                    {"type": "text", "text": question},
                ],
            }
        ],
        output_config={"format": {"type": "json_schema", "schema": CONTROL_ANSWER_SCHEMA}},
    )
    usage.record_anthropic(response.usage)
    return "".join(block.text for block in response.content if block.type == "text")


def _ask_gemini(model: str, corpus: PolicyCorpus, question: str, usage: Usage) -> str:
    client = genai.Client(api_key=api_key("gemini"))
    parts: list[types.Part] = []
    for name, data in corpus.pdfs():
        # Inline data carries no file name, so a text part labels each PDF.
        parts.append(types.Part.from_text(text=f"File: {name}"))
        parts.append(types.Part.from_bytes(data=data, mime_type="application/pdf"))
    parts.append(types.Part.from_text(text=_csv_text(corpus)))
    parts.append(types.Part.from_text(text=question))
    response = client.models.generate_content(
        model=model,
        contents=[types.Content(role="user", parts=parts)],
        config=types.GenerateContentConfig(
            system_instruction=SYSTEM_INSTRUCTION,
            response_mime_type="application/json",
            response_json_schema=CONTROL_ANSWER_SCHEMA,
            max_output_tokens=MAX_OUTPUT_TOKENS,
            thinking_config=types.ThinkingConfig(thinking_budget=GEMINI_THINKING_BUDGET),
        ),
    )
    usage.record_gemini(response.usage_metadata)
    return response.text or ""
