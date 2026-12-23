"""Exercise the public Python SDK against the isolated protected fixture."""

import json
import sys

from wyrd import WyrdClient, WyrdError
from wyrd.cards import CardKind, CardRef, Cards


def test_protected_disclosure() -> None:
    """Verify the projection, source kinds, and denied private inspection."""
    fixture = json.load(sys.stdin)
    cards = Cards.connect(WyrdClient(fixture["origin"], fixture["token"]))
    result = cards.protected_result(fixture["projection"]["execution_id"])
    assert result == fixture["projection"]
    assert "PRIVATE_" not in json.dumps(result)

    rule = CardRef(**fixture["rule"])
    selected_set = CardRef(**fixture["set"])
    assert cards.get(rule).kind == CardKind.Requirement
    assert cards.get(selected_set).kind == CardKind.RequirementSet
    manifest = cards.resolve_requirements(requirement_sets=[selected_set], requirements=[rule])
    assert len(manifest["requirements"]) == 1
    assert manifest["requirements"][0]["ref"] == fixture["rule"]
    assert manifest["requirements"][0]["set_refs"] == [fixture["set"]]
    assert manifest["requirements"][0]["direct"] is True

    try:
        cards.inspect_protected(CardRef(**fixture["verifier"]))
    except WyrdError as error:
        assert error.status == 403
        assert "PRIVATE_" not in str(error)
    else:
        raise AssertionError("customer received private inspection")


if __name__ == "__main__":
    test_protected_disclosure()
