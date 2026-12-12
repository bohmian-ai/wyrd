"""Control B (multi-turn plain local tools) dispatched per provider."""

from __future__ import annotations

from ...corpus import PolicyCorpus
from ..common import MODEL_PROVIDERS, PolicyArm
from .anthropic import AnthropicControlToolsArm
from .gemini import GeminiControlToolsArm
from .openai import OpenAIControlToolsArm
from .tools import execute_plain_tool, plain_tool_schemas


def create_control_tools_arm(model: str, corpus: PolicyCorpus) -> PolicyArm:
    """Create the provider-specific Control B arm for ``model``."""
    provider = MODEL_PROVIDERS[model]
    if provider == "openai":
        return OpenAIControlToolsArm(model=model, corpus=corpus)
    if provider == "anthropic":
        return AnthropicControlToolsArm(model=model, corpus=corpus)
    return GeminiControlToolsArm(model=model, corpus=corpus)


__all__ = [
    "AnthropicControlToolsArm",
    "GeminiControlToolsArm",
    "OpenAIControlToolsArm",
    "create_control_tools_arm",
    "execute_plain_tool",
    "plain_tool_schemas",
]
