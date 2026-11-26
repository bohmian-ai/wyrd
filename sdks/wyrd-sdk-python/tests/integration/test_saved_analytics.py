"""An engineer saves, shares and runs a dashboard; each viewer runs it with their own data authority."""

import pytest
from wyrd import WyrdError
from wyrd.analytics import Analytics
from wyrd.client import WyrdClient
from wyrd.testing import WyrdTestServer

pytestmark = pytest.mark.integration

SQL = "SELECT COUNT(*) AS t, CAST($1 AS BIGINT) AS n FROM bifrost.drift.observations"
"""One aggregate read of a built-in table returning columns ``t`` and ``n``."""


def query(sql: str) -> dict:
    return {
        "kind": "query",
        "spec": {
            "sql": sql,
            "parameters": [
                {"binding": "variable", "name": "n", "value_type": "integer", "default": 7}
            ],
        },
    }


def test_engineer_saves_shares_and_runs_a_dashboard(wyrd_server: WyrdTestServer) -> None:
    author = Analytics(
        WyrdClient(credential=wyrd_server.bootstrap_service(["editor"], name="py-author"))
    )
    teammate = Analytics(
        WyrdClient(credential=wyrd_server.bootstrap_service(["viewer"], name="py-teammate"))
    )
    teammate_id = teammate.create({"title": "scratch", "definition": query(SQL)})["summary"][
        "created_by"
    ]

    saved = author.create({"title": "requests", "definition": query(SQL)})
    query_id = saved["summary"]["id"]
    chart = author.create(
        {
            "title": "requests chart",
            "definition": {
                "kind": "chart",
                "spec": {
                    "visualization": {"type": "timeseries", "x": "t", "y": ["n"]},
                    "query": {"saved": {"id": query_id, "revision": 1}},
                },
            },
        }
    )
    board = author.create(
        {
            "title": "overview",
            "definition": {
                "kind": "dashboard",
                "spec": {
                    "default_range": {"last": "6h"},
                    "panels": [
                        {
                            "id": "requests",
                            "layout": {"x": 0, "y": 0, "w": 6, "h": 4},
                            "chart": {"saved": {"id": chart["summary"]["id"], "revision": 1}},
                        }
                    ],
                },
            },
        }
    )
    board_id = board["summary"]["id"]

    revised = author.update(
        query_id, {"base_revision": 1, "title": "v2", "definition": query(SQL + " + 1")}
    )
    assert revised["revision"] == 2
    with pytest.raises(WyrdError) as stale:
        author.update(query_id, {"base_revision": 1, "title": "lost", "definition": query(SQL)})
    assert stale.value.code == "WYRD_ANALYTICS_409_REVISION_CONFLICT"
    assert author.revision(query_id, 1)["title"] == "requests"
    assert len(author.revisions(query_id)["revisions"]) == 2
    assert {asset["id"] for asset in author.list()["assets"]} >= {query_id, board_id}

    with pytest.raises(WyrdError) as hidden:
        teammate.get(board_id)
    assert hidden.value.code == "WYRD_ANALYTICS_404_ASSET_NOT_FOUND"
    subject = {"principal": {"id": teammate_id, "kind": "service"}}
    with pytest.raises(WyrdError) as private:
        author.grant(board_id, {"subject": subject, "level": "read", "include_dependencies": False})
    assert private.value.code == "WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY"
    access = author.grant(
        board_id, {"subject": subject, "level": "read", "include_dependencies": True}
    )

    opened = teammate.get(board_id)
    assert opened["summary"]["access"] == {"read": True, "edit": False, "manage": False}
    ran = teammate.execute_dashboard(board_id, {"selections": {"variables": {}}})
    assert ran["panels"][0]["outcome"]["state"] == "populated", ran
    assert ran["panels"][0]["executed"]["params"] == [7]
    unsaved = teammate.execute_dashboard_definition({"definition": opened["definition"]["spec"]})
    assert "dashboard" not in unsaved
    assert (
        unsaved["panels"][0]["outcome"]["result"]["rows"]
        == ran["panels"][0]["outcome"]["result"]["rows"]
    )
    one = author.execute({"target": {"asset": {"id": chart["summary"]["id"], "revision": 1}}})
    assert one["outcome"]["state"] == "populated", one

    author.revoke(board_id, access["grants"][0]["binding_id"])
    with pytest.raises(WyrdError) as gone:
        teammate.get(board_id)
    assert gone.value.code == "WYRD_ANALYTICS_404_ASSET_NOT_FOUND"
