"""Control A (single-shot raw provider API) dispatched per provider."""

from __future__ import annotations

from ...corpus import PolicyCorpus
from ..common import MODEL_PROVIDERS, PolicyArm
from .anthropic import AnthropicControlRawArm
from .gemini import GeminiControlRawArm
from .openai import OpenAIControlRawArm


def create_control_raw_arm(model: str, corpus: PolicyCorpus) -> PolicyArm:
    """Create the provider-specific Control A arm for ``model``."""
    provider = MODEL_PROVIDERS[model]
    if provider == "openai":
        return OpenAIControlRawArm(model=model, corpus=corpus)
    if provider == "anthropic":
        return AnthropicControlRawArm(model=model, corpus=corpus)
    return GeminiControlRawArm(model=model, corpus=corpus)


__all__ = [
    "AnthropicControlRawArm",
    "GeminiControlRawArm",
    "OpenAIControlRawArm",
    "create_control_raw_arm",
]
