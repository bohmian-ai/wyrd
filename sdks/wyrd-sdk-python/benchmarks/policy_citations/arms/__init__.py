"""Decoupled benchmark arms behind one ``PolicyArm`` interface.

- ``control_raw``   (:mod:`.control_raw`): Control A — per-provider single-shot raw API
- ``control_tools`` (:mod:`.control_tools`): Control B — per-provider plain local tool loop
- ``wyrd_cited``    (:mod:`.wyrd_cited`): Experiment — one shared Wyrd setup across all providers
"""

from __future__ import annotations

from ..corpus import PolicyCorpus
from ..grader import ArmName
from .common import (
    MODEL_PROVIDERS,
    SHARED_SYSTEM_RULES,
    ClaimedCitation,
    ControlAnswerPayload,
    PolicyAnswerPayload,
    PolicyArm,
    ProviderKind,
)
from .control_raw import (
    AnthropicControlRawArm,
    GeminiControlRawArm,
    OpenAIControlRawArm,
    create_control_raw_arm,
)
from .control_tools import (
    AnthropicControlToolsArm,
    GeminiControlToolsArm,
    OpenAIControlToolsArm,
    create_control_tools_arm,
    execute_plain_tool,
)
from .wyrd_cited import WyrdCitedArm, build_wyrd_service


def create_arm(arm: ArmName, model: str, corpus: PolicyCorpus) -> PolicyArm:
    """Instantiate one benchmark arm by name and model."""
    if arm == "control_raw":
        return create_control_raw_arm(model=model, corpus=corpus)
    if arm == "control_tools":
        return create_control_tools_arm(model=model, corpus=corpus)
    if arm == "wyrd_cited":
        return WyrdCitedArm(model=model, corpus=corpus)
    raise ValueError(f"unsupported arm: {arm!r}")


__all__ = [
    "AnthropicControlRawArm",
    "AnthropicControlToolsArm",
    "ClaimedCitation",
    "ControlAnswerPayload",
    "GeminiControlRawArm",
    "GeminiControlToolsArm",
    "MODEL_PROVIDERS",
    "OpenAIControlRawArm",
    "OpenAIControlToolsArm",
    "PolicyAnswerPayload",
    "PolicyArm",
    "ProviderKind",
    "SHARED_SYSTEM_RULES",
    "WyrdCitedArm",
    "build_wyrd_service",
    "create_arm",
    "execute_plain_tool",
]
