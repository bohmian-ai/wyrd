"""The task every arm is given, the models it is given to, and the answer it must return.

Every arm sends ``SYSTEM_INSTRUCTION`` and ``question_text(question)`` verbatim; only the
protocol, the tools and how the answer schema travels differ between arms.
"""

from __future__ import annotations

import os
import time
from dataclasses import dataclass
from typing import TYPE_CHECKING, Literal

from pydantic import BaseModel, ConfigDict, Field

from .corpus import PolicyQuestion
from .grader import ArmAnswer, ObservedCitation

if TYPE_CHECKING:
    from anthropic.types import Usage as AnthropicUsage
    from google.genai.types import GenerateContentResponseUsageMetadata
    from openai.types.responses import ResponseUsage

Provider = Literal["openai", "anthropic", "gemini"]

MODELS: dict[str, Provider] = {
    "gpt-6-luna": "openai",
    "claude-haiku-5-5": "anthropic",
    "gemini-3.8-flash": "gemini",
}
"""Every model the benchmark can run, and the provider that serves it."""

SYSTEM_INSTRUCTION = (
    "You are a healthcare compliance analyst. Answer the question using only the Meridian Health "
    "documents available to you: two policy PDFs and a fee schedule CSV. Never rely on outside "
    "knowledge. Give the exact value the question asks for. If the documents do not establish the "
    "requested fact, return status 'not_found' with a null answer. Cite the document evidence "
    "that supports your answer."
)
QUESTION_TEMPLATE = "Question: {question}"

MAX_ITERATIONS = 10
"""Model turns a tool-using arm may take before its answer counts as an error."""
MAX_OUTPUT_TOKENS = 1024
AGENT_TIMEOUT_MS = 90_000
OPENAI_REASONING = {"effort": "low"}
GEMINI_THINKING_BUDGET = 256

PRICES_PER_MILLION_TOKENS: dict[str, tuple[float, float, float]] = {
    "gpt-6-luna": (0.10, 0.01, 0.50),
}
"""Published USD rates per 1M (uncached input, cached input, output) tokens for the Control
arms; a model without rates records an unknown cost. The Wyrd arm reads its exact cost from
the gateway instead."""

_API_KEY_VARIABLES: dict[Provider, tuple[str, ...]] = {
    "openai": ("OPENAI_API_KEY",),
    "anthropic": ("ANTHROPIC_API_KEY",),
    "gemini": ("GEMINI_API_KEY", "GOOGLE_API_KEY"),
}


def question_text(question: PolicyQuestion) -> str:
    """The user turn every arm sends for ``question``."""
    return QUESTION_TEMPLATE.format(question=question.question)


def api_key(provider: Provider) -> str:
    """Return the provider's API key from the environment, without logging it.

    Raises:
        RuntimeError: None of the provider's API key variables is set.
    """
    for variable in _API_KEY_VARIABLES[provider]:
        if value := os.environ.get(variable):
            return value
    names = " or ".join(_API_KEY_VARIABLES[provider])
    raise RuntimeError(f"missing API key env var for {provider} ({names})")


class PolicyAnswer(BaseModel):
    """The verdict data the Wyrd Agent returns; Wyrd carries the citations itself."""

    model_config = ConfigDict(extra="forbid", title="PolicyAnswerPayload")

    status: Literal["answered", "not_found"] = Field(
        description="Use 'answered' only when supported by the documents; otherwise 'not_found'."
    )
    answer: str | None = Field(
        default=None,
        description="Exact normalized value (integer or code) when answered; null when not_found.",
    )


class ClaimedCitation(BaseModel):
    """One citation a Control model claims; nothing checks it before grading."""

    file: str
    page: int | None = None
    row: int | None = None
    quote: str | None = None


class ControlAnswer(BaseModel):
    """The answer and claimed citations a Control model returns."""

    status: Literal["answered", "not_found"]
    answer: str | None = None
    citations: list[ClaimedCitation] = []


def _nullable(json_type: str) -> dict[str, object]:
    return {"anyOf": [{"type": json_type}, {"type": "null"}]}


CONTROL_ANSWER_SCHEMA: dict[str, object] = {
    "type": "object",
    "properties": {
        "status": {"type": "string", "enum": ["answered", "not_found"]},
        "answer": _nullable("string"),
        "citations": {
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "file": {"type": "string"},
                    "page": _nullable("integer"),
                    "row": _nullable("integer"),
                    "quote": _nullable("string"),
                },
                "required": ["file", "page", "row", "quote"],
                "additionalProperties": False,
            },
        },
    },
    "required": ["status", "answer", "citations"],
    "additionalProperties": False,
}
"""``ControlAnswer`` as the closed schema every provider's strict structured output accepts.

Written out because strict mode needs every field required and no titles, which pydantic's
generated schema does not give."""


@dataclass
class Usage:
    """The model calls one Control conversation has made so far and the tokens they used.

    ``cached_input_tokens`` stays ``None`` until a call reports a cache count.
    """

    model: str
    started: float
    turns: int = 0
    input_tokens: int = 0
    output_tokens: int = 0
    cached_input_tokens: int | None = None

    def record_openai(self, metered: ResponseUsage | None) -> None:
        """Add one completed OpenAI Responses call; a call without usage still counts."""
        details = metered.input_tokens_details if metered else None
        self._record(
            metered.input_tokens if metered else 0,
            metered.output_tokens if metered else 0,
            details.cached_tokens if details else None,
        )

    def record_anthropic(self, metered: AnthropicUsage) -> None:
        """Add one completed Anthropic Messages call."""
        self._record(metered.input_tokens, metered.output_tokens, metered.cache_read_input_tokens)

    def record_gemini(self, metered: GenerateContentResponseUsageMetadata | None) -> None:
        """Add one completed Gemini GenerateContent call; a call without usage still counts."""
        self._record(
            (metered.prompt_token_count or 0) if metered else 0,
            (metered.candidates_token_count or 0) if metered else 0,
            metered.cached_content_token_count if metered else None,
        )

    def _record(self, input_tokens: int, output_tokens: int, cached: int | None) -> None:
        self.turns += 1
        self.input_tokens += input_tokens
        self.output_tokens += output_tokens
        if cached is not None:
            self.cached_input_tokens = (self.cached_input_tokens or 0) + cached

    def cost_usd(self) -> float | None:
        """The estimated cost from published rates, or ``None`` when the model has none."""
        rates = PRICES_PER_MILLION_TOKENS.get(self.model)
        if rates is None:
            return None
        uncached_rate, cached_rate, output_rate = rates
        cached = self.cached_input_tokens or 0
        uncached = max(self.input_tokens - cached, 0)
        total = uncached * uncached_rate + cached * cached_rate + self.output_tokens * output_rate
        return round(total / 1_000_000, 8)

    def answer(
        self, text: str, tool_calls: tuple[str, ...] = (), **transcript: object
    ) -> ArmAnswer:
        """The Control model's final ``text`` parsed as a ``ControlAnswer``.

        Raises:
            pydantic.ValidationError: ``text`` is not a ``ControlAnswer``.
        """
        parsed = ControlAnswer.model_validate_json(text)
        citations = tuple(
            ObservedCitation(claim.file, page=claim.page, row=claim.row, quote=claim.quote)
            for claim in parsed.citations
        )
        return self._result(
            parsed.status,
            parsed.answer,
            citations,
            None,
            tool_calls,
            {"final_text": text, **transcript},
        )

    def error(
        self, error: str, tool_calls: tuple[str, ...] = (), **transcript: object
    ) -> ArmAnswer:
        """An error answer that still reports the calls and tokens spent before it."""
        return self._result("error", None, (), error, tool_calls, transcript)

    def _result(
        self,
        status: Literal["answered", "not_found", "error"],
        answer: str | None,
        citations: tuple[ObservedCitation, ...],
        error: str | None,
        tool_calls: tuple[str, ...],
        transcript: dict[str, object],
    ) -> ArmAnswer:
        return ArmAnswer(
            status=status,
            answer=answer,
            citations=citations,
            turns=self.turns,
            input_tokens=self.input_tokens,
            cached_input_tokens=self.cached_input_tokens,
            output_tokens=self.output_tokens,
            cost_usd=self.cost_usd(),
            elapsed_seconds=time.monotonic() - self.started,
            error=error,
            tool_calls=tool_calls,
            transcript=transcript,
        )
