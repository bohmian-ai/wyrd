"""A person assesses one finding of a completed execution's code review report.

The details name the selected report and its finding; a principal holding
``executions:write`` saves an assessment, an identical save replays it, a
change names the revision it read, and a stale change is refused. A reader
without ``executions:write`` sees it as another author's and cannot save.
"""

from __future__ import annotations

from collections.abc import Iterator
from pathlib import Path

import pytest
from wyrd import WyrdError, verify
from wyrd.cards import Cards
from wyrd.client import WyrdClient
from wyrd.state import WyrdState
from wyrd.testing import WyrdTestServer

from .support import declare, details, pull, service_key

pytestmark = pytest.mark.integration


@pytest.fixture
def reviewed(tmp_path: Path) -> Iterator[tuple[WyrdTestServer, str]]:
    """A server and the ID of one completed ``reports-findings`` execution."""
    with WyrdTestServer(verification_runtime=True) as server:
        cards = Cards(WyrdClient())
        declare(cards, "cards/finding_feedback/review-desk.yaml")
        state = WyrdState.from_path(
            pull(cards, "review-desk", tmp_path / "desk"),
            WyrdClient(credential=service_key("review-desk")),
        )
        state.start_bifrost()
        try:
            result = state.run("agent").observe.verify("reports-findings", 2)
            assert result.verdict == "passed"
            yield server, result.execution_id
        finally:
            state.shutdown()


def client_for(server: WyrdTestServer, role: str) -> WyrdClient:
    """A client acting as a fresh service holding ``role``."""
    key = server.bootstrap_service([role], name=f"feedback-{role}")
    return WyrdClient(server_url=server.base_url, credential=key, grpc_url=server.grpc_url)


def test_a_person_assesses_a_finding_of_the_selected_report(
    reviewed: tuple[WyrdTestServer, str],
) -> None:
    server, execution_id = reviewed
    review = details(execution_id)["review"]
    assert review["state"] == "selected"
    assert review["source"] == {"step": "review"}
    assert [finding["id"] for finding in review["findings"]] == ["F-1"]
    target: verify.FindingTarget = {"step": "review", "finding": "F-1"}

    assessor = verify.Execution(execution_id, WyrdClient())
    first = assessor.save_finding_feedback(target, "incorrect", note="Working is shown below.")
    assert (first["revision"], first["assessment"]) == (1, "incorrect")
    assert (
        assessor.save_finding_feedback(target, "incorrect", note="Working is shown below.") == first
    )
    with pytest.raises(WyrdError) as unread:
        assessor.save_finding_feedback(target, "correct")
    assert unread.value.code == "WYRD_VERIFICATION_409_FEEDBACK_CONFLICT"
    revised = assessor.save_finding_feedback(target, "correct", expected_revision=1)
    assert revised["revision"] == 2
    assert "note" not in revised
    with pytest.raises(WyrdError) as stale:
        assessor.save_finding_feedback(target, "not_actionable", expected_revision=1)
    assert stale.value.code == "WYRD_VERIFICATION_409_FEEDBACK_CONFLICT"
    with pytest.raises(WyrdError) as missing:
        assessor.save_finding_feedback({"step": "review", "finding": "F-9"}, "correct")
    assert missing.value.code == "WYRD_VERIFICATION_404_FINDING_NOT_FOUND"
    assert assessor.finding_feedback(target) == {"mine": revised, "others": []}

    viewer = verify.Execution(execution_id, client_for(server, "viewer"))
    assert viewer.finding_feedback(target) == {"others": [revised]}
    with pytest.raises(WyrdError) as refused:
        viewer.save_finding_feedback(target, "correct")
    assert refused.value.code == "WYRD_PERMISSION_403_DENIED_RBAC"
