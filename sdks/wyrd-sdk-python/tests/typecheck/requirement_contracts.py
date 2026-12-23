"""Type contracts for requirement resolution and protected execution."""

from __future__ import annotations

from typing import TYPE_CHECKING

from typing_extensions import assert_type
from wyrd.cards import CardRef, Cards

if TYPE_CHECKING:
    from typing import Literal

    from wyrd.cards import ProtectedExecutionResult, RequirementManifest


def requirement_results_are_typed(cards: Cards, rule: CardRef) -> None:
    manifest = cards.resolve_requirements(requirements=[rule])
    assert_type(manifest, RequirementManifest)
    assert_type(manifest["schema_version"], Literal[1])
    assert_type(cards.protected_result("execution-id"), ProtectedExecutionResult)
