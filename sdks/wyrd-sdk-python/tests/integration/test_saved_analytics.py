"""An engineer saves, shares and runs a dashboard; each viewer runs it with their own data authority."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest
from wyrd import WyrdError
from wyrd.analytics import Analytics
from wyrd.cards import Cards
from wyrd.client import WyrdClient
from wyrd.testing import WyrdTestServer
from wyrd.verify import Service

if TYPE_CHECKING:
    from wyrd.analytics import AnalyticsDefinition
    from wyrd.auth import BindingSubject

pytestmark = pytest.mark.integration

SQL = "SELECT max(wyrd_ingested_at) AS t, CAST($1 AS BIGINT) AS n FROM bifrost.drift.observations"
"""One aggregate read of a built-in table returning a temporal ``t`` and a numeric ``n``."""


def query(sql: str) -> AnalyticsDefinition:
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
    for base in range(2, 52):
        author.update(query_id, {"base_revision": base, "title": "v2", "definition": query(SQL)})
    first = author.revisions(query_id)
    assert [entry["revision"] for entry in first["revisions"]] == list(range(52, 2, -1))
    rest = author.revisions(query_id, after=first["next_cursor"])
    assert [entry["revision"] for entry in rest["revisions"]] == [2, 1]
    assert "next_cursor" not in rest
    referrers = author.references(query_id)
    assert [entry["from"]["id"] for entry in referrers["references"]] == [chart["summary"]["id"]]
    assert referrers["hidden"] == 0
    assert "next_cursor" not in referrers
    with pytest.raises(WyrdError) as foreign:
        author.references(query_id, after=first["next_cursor"])
    assert foreign.value.code == "WYRD_SPEC_400_VALIDATION"
    assert {asset["id"] for asset in author.list()["assets"]} >= {query_id, board_id}

    with pytest.raises(WyrdError) as hidden:
        teammate.get(board_id)
    assert hidden.value.code == "WYRD_ANALYTICS_404_ASSET_NOT_FOUND"
    subject: BindingSubject = {"principal": {"id": teammate_id, "kind": "service"}}
    with pytest.raises(WyrdError) as private:
        author.grant(board_id, {"subject": subject, "level": "read", "include_dependencies": False})
    assert private.value.code == "WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY"
    access = author.grant(
        board_id, {"subject": subject, "level": "read", "include_dependencies": True}
    )

    opened = teammate.get(board_id)
    assert opened["summary"]["access"] == {"read": True, "edit": False, "manage": False}
    ran = teammate.execute_dashboard(board_id, {"selections": {"variables": {}}})
    shared = ran["panels"][0]["outcome"]
    assert shared["state"] == "populated", ran
    assert ran["panels"][0]["executed"]["params"] == [7]
    definition = opened["definition"]
    assert definition["kind"] == "dashboard"
    unsaved = teammate.execute_dashboard_definition({"definition": definition["spec"]})
    assert "dashboard" not in unsaved
    drafted = unsaved["panels"][0]["outcome"]
    assert drafted["state"] == "populated", unsaved
    assert drafted["result"]["rows"] == shared["result"]["rows"]
    one = author.execute({"target": {"asset": {"id": chart["summary"]["id"], "revision": 1}}})
    assert one["outcome"]["state"] == "populated", one

    assert teammate.home() == {"dashboard": None}
    teammate.select_home(board_id)
    selected = teammate.home()["dashboard"]
    assert selected is not None
    assert selected["summary"]["id"] == board_id
    assert author.home() == {"dashboard": None}

    author.revoke(board_id, access["grants"][0]["binding_id"])
    with pytest.raises(WyrdError) as gone:
        teammate.get(board_id)
    assert gone.value.code == "WYRD_ANALYTICS_404_ASSET_NOT_FOUND"
    with pytest.raises(WyrdError) as denied:
        teammate.home()
    assert denied.value.code == "WYRD_ANALYTICS_404_ASSET_NOT_FOUND"
    teammate.reset_home()
    assert teammate.home() == {"dashboard": None}


def test_a_release_reader_lists_its_family_assets(wyrd_server: WyrdTestServer) -> None:
    admin = WyrdClient(credential=wyrd_server.api_key)
    cards = Cards(admin)
    one, two = (
        cards.declare(Service("py-analytics-release", version, service_type="api")).root.uid
        for version in ("1.0.0", "2.0.0")
    )
    assert one and two
    author = Analytics(admin)
    saved = author.create(
        {
            "title": "family",
            "definition": query(SQL),
            "association": {"service_family": {"name": "py-analytics-release"}},
        }
    )
    release_only: dict[str, object] = {
        "resource": "cards",
        "action": "read",
        "scope": {
            "card": {"version": {"kind": "Service", "name": "py-analytics-release", "uid": one}}
        },
    }
    reader = Analytics(
        WyrdClient(
            credential=wyrd_server.scoped_api_key(
                "py_analytics_release_reader", [release_only, "bifrost_query:read"]
            )
        )
    )

    assert saved["summary"]["id"] not in {asset["id"] for asset in reader.list()["assets"]}
    listed = reader.list(service_uid=one)["assets"]
    assert [asset["id"] for asset in listed] == [saved["summary"]["id"]]
    assert reader.list(service_uid=one, kind="chart")["assets"] == []
    with pytest.raises(WyrdError) as other:
        reader.list(service_uid=two)
    assert other.value.code == "WYRD_REGISTRY_404_CARD_NOT_FOUND"
