"""Shared constants, schemas, and helpers used across all three benchmark arms."""

from __future__ import annotations

import os
from types import TracebackType
from typing import Any, Literal, Protocol

from pydantic import BaseModel, ConfigDict, Field

from ..corpus import PolicyQuestion
from ..grader import ArmAnswer, ObservedCitation

ProviderKind = Literal["openai", "anthropic", "gemini"]

MAX_ITERATIONS = 10
MAX_OUTPUT_TOKENS = 1024
AGENT_TIMEOUT_MS = 90_000

MODEL_PROVIDERS: dict[str, ProviderKind] = {
    "gpt-6-luna": "openai",
    "claude-haiku-5-5": "anthropic",
    "gemini-3.8-flash": "gemini",
}

# Published genai-prices v2 base rates for raw-API Control arms (USD per 1M tokens).
# The Wyrd arm always reads authoritative cost directly from bifrost.gateway.calls.
_CONTROL_RATES_PER_M: dict[str, tuple[float, float, float]] = {
    # (uncached_in, cached_in, out)
    "gpt-6-luna": (0.10, 0.01, 0.50),
}

SHARED_SYSTEM_RULES = (
    "You are a regulated healthcare compliance analyst answering questions strictly from the "
    "Meridian Health policy documents provided. Never rely on outside knowledge. "
    "There are three files: meridian_policy_v2.pdf (ACTIVE v2.0 policy, 24 pages), "
    "meridian_policy_v1.pdf (SUPERSEDED v1.0 policy, 24 pages), and "
    "meridian_fee_schedule_v2.csv (active v2 fee schedule, 50 data rows; header is row 1). "
    "Always check appendices and exceptions for overrides of general rules, and use active v2.0 "
    "over superseded v1.0. If the requested fact is not present in the documents, return "
    "status='not_found' and answer=null."
)


class PolicyArm(Protocol):
    """Common interface implemented by Control A, Control B, and the Wyrd Experiment arm."""

    def __enter__(self) -> PolicyArm:
        """Open the arm's resources."""
        ...

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        traceback: TracebackType | None,
    ) -> None:
        """Release the arm's resources."""
        ...

    def ask(self, question: PolicyQuestion) -> ArmAnswer:
        """Answer one policy question and return structured answer, citations, and metrics."""
        ...


class PolicyAnswerPayload(BaseModel):
    """Typed structured answer used by the Wyrd Experiment arm."""

    model_config = ConfigDict(extra="forbid")

    status: Literal["answered", "not_found"] = Field(
        description="Use 'answered' only when supported by the documents; otherwise 'not_found'."
    )
    answer: str | None = Field(
        default=None,
        description="Exact normalized value (integer or code) when answered; null when not_found.",
    )


class ClaimedCitation(BaseModel):
    """One model-claimed citation returned by Control A or Control B."""

    file: str = Field(description="Exact filename (e.g. meridian_policy_v2.pdf).")
    page: int | None = Field(default=None, description="1-based PDF page number when citing a PDF.")
    row: int | None = Field(
        default=None, description="1-based CSV row number (header=1) when citing a CSV."
    )
    quote: str | None = Field(
        default=None, description="Short verbatim quote from that exact page or row."
    )


class ControlAnswerPayload(BaseModel):
    """Structured answer + model-claimed citations for Control A and Control B."""

    status: Literal["answered", "not_found"]
    answer: str | None = None
    citations: list[ClaimedCitation] = Field(default_factory=list)


def require_api_key(provider: ProviderKind) -> str:
    """Resolve the provider API key from environment variables without logging it."""
    env_map: dict[ProviderKind, tuple[str, ...]] = {
        "openai": ("OPENAI_API_KEY",),
        "anthropic": ("ANTHROPIC_API_KEY",),
        "gemini": ("GEMINI_API_KEY", "GOOGLE_API_KEY"),
    }
    for var in env_map[provider]:
        val = os.environ.get(var)
        if val:
            return val
    raise RuntimeError(f"missing API key env var for {provider} ({' or '.join(env_map[provider])})")


def estimate_control_cost(
    model: str,
    input_tokens: int,
    cached_tokens: int | None,
    output_tokens: int,
) -> float | None:
    """Estimate USD cost for Control arms from published genai-prices base rates."""
    rates = _CONTROL_RATES_PER_M.get(model)
    if rates is None:
        return None
    in_rate, cache_rate, out_rate = rates
    cached = cached_tokens or 0
    uncached = max(input_tokens - cached, 0)
    return round(
        (uncached * in_rate + cached * cache_rate + output_tokens * out_rate) / 1_000_000.0,
        8,
    )


def parse_control_json(raw_text: str) -> ControlAnswerPayload:
    """Parse JSON (tolerating Markdown code fences) into ``ControlAnswerPayload``."""
    text = raw_text.strip()
    if text.startswith("```"):
        text = text.split("\n", 1)[-1]
        if text.endswith("```"):
            text = text.rsplit("```", 1)[0]
        text = text.strip()
    return ControlAnswerPayload.model_validate_json(text)


def to_observed_citations(claimed: list[ClaimedCitation]) -> tuple[ObservedCitation, ...]:
    """Convert model-claimed control citations into unvalidated ``ObservedCitation`` rows."""
    return tuple(
        ObservedCitation(
            file=c.file,
            page=c.page,
            row=c.row,
            quote=c.quote,
            server_validated=False,
        )
        for c in claimed
    )


def control_json_schema() -> dict[str, Any]:
    """Closed JSON Schema for ``ControlAnswerPayload`` compatible with all 3 providers."""
    return {
        "type": "object",
        "properties": {
            "status": {"type": "string", "enum": ["answered", "not_found"]},
            "answer": {"type": ["string", "null"]},
            "citations": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "file": {"type": "string"},
                        "page": {"type": ["integer", "null"]},
                        "row": {"type": ["integer", "null"]},
                        "quote": {"type": ["string", "null"]},
                    },
                    "required": ["file", "page", "row", "quote"],
                    "additionalProperties": False,
                },
            },
        },
        "required": ["status", "answer", "citations"],
        "additionalProperties": False,
    }
