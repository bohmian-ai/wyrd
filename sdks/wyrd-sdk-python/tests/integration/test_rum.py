"""A team registers a browser application, relays batches, and reads readable errors from Python.

The server stores each event once, refuses a relay that does not run as the
application's Service, and resolves an error stack against an uploaded private source map only for a
caller who may read source.
"""

from __future__ import annotations

import os
import time
import uuid
from collections.abc import Iterator
from datetime import UTC, datetime, timedelta
from typing import TYPE_CHECKING, cast

import pytest
from wyrd import WyrdError
from wyrd.client import WyrdClient
from wyrd.rum import Rum
from wyrd.testing import WyrdTestServer

from .support import runtime_account

if TYPE_CHECKING:
    from wyrd.rum import RumBatch, RumErrorEvent, RumEvent, RumRange

pytestmark = pytest.mark.integration

ASSET = "https://shop.example/assets/app.js"
"""The minified asset the error stack runs in."""

MAP = (
    b'{"version":3,"sources":["src/math.ts"],"sourceRoot":"webpack://",'
    b'"names":["add"],"mappings":"AAAA,UAAAA,iBACE;","sourcesContent":["secret source"]}'
)
"""``function add(a,b){return a+b}`` minified onto line 1; column 11 is ``add``."""


@pytest.fixture(scope="module")
def server() -> Iterator[WyrdTestServer]:
    """A deployment of its own."""
    with WyrdTestServer(mutate_env=False) as server:
        yield server


def client(server: WyrdTestServer, key: str) -> WyrdClient:
    """A client of ``server`` acting as ``key``."""
    return WyrdClient(server_url=server.base_url, credential=key, grpc_url=server.grpc_url)


def handle(server: WyrdTestServer, key: str) -> Rum:
    """A RUM handle acting as ``key``."""
    return Rum(client(server, key))


def uuid7() -> str:
    """A fresh UUIDv7, the identity the server requires of batches and events."""
    random = int.from_bytes(os.urandom(10))
    value = (time.time_ns() // 1_000_000) << 80 | 0x7 << 76 | (random >> 68) << 64
    return str(uuid.UUID(int=value | 0b10 << 62 | random & (1 << 62) - 1))


def window() -> RumRange:
    """The hour around now."""
    now = datetime.now(UTC)
    return {
        "from": (now - timedelta(hours=1)).isoformat(),
        "to": (now + timedelta(hours=1)).isoformat(),
    }


def batch(events: list[RumEvent], batch_id: str | None = None) -> RumBatch:
    """A production batch of ``events`` from the bootstrapped Service's release."""
    return {
        "batch_id": batch_id or uuid7(),
        "release": "1.0.0",
        "environment": "production",
        "sample_rate": 1.0,
        "sdk": {"name": "wyrd-browser", "version": "0.1.0"},
        "events": events,
    }


def type_error(event_id: str | None = None) -> RumErrorEvent:
    """An uncaught ``TypeError`` event ``event_id`` thrown at ``ASSET`` line 1, column 11."""
    return {
        "event_id": event_id or uuid7(),
        "session_id": uuid7(),
        "view_id": None,
        "sequence": 1,
        "client_time": datetime.now(UTC).isoformat(),
        "user_id": None,
        "kind": "error",
        "error": {
            "source": "error",
            "type": "TypeError",
            "message": "b is undefined",
            "stack": f"TypeError: b is undefined\n    at add ({ASSET}:1:11)",
        },
    }


def test_batches_land_once_and_stacks_resolve_for_source_readers(server: WyrdTestServer) -> None:
    key = server.bootstrap_service(["admin"], name="rum-admin")
    rum = handle(server, key)
    application = rum.put_application(
        "storefront", {"service": "rum-admin", "environments": ["production"]}
    )
    assert application["service"] == "rum-admin"
    assert [app["name"] for app in rum.applications()["applications"]] == ["storefront"]

    event_id = uuid7()
    error = type_error(event_id)
    first = batch([error])
    assert rum.ingest("storefront", first)["accepted"] == 1
    retried = rum.ingest("storefront", first)
    assert (retried["accepted"], retried["duplicates"]) == (1, 0)
    replayed = rum.ingest("storefront", batch([error]))
    assert (replayed["accepted"], replayed["duplicates"]) == (0, 1)
    server.flush_bifrost()

    groups = rum.errors("storefront", window())
    assert [(group["type"], group["count"]) for group in groups["groups"]] == [("TypeError", 1)]
    assert rum.error("storefront", event_id, window())["mapping"]["status"] == "unmatched"

    artifact = rum.upload_source(
        "storefront", {"release": "1.0.0", "minified_path": "/assets/app.js"}, MAP
    )
    assert [a["artifact_id"] for a in rum.sources("storefront")["artifacts"]] == [
        artifact["artifact_id"]
    ]
    detail = rum.error("storefront", event_id, window())
    assert detail["mapping"]["status"] == "resolved"
    frames = detail["mapping"].get("frames")
    assert frames is not None
    original = frames[0].get("original")
    assert original is not None
    assert original["file"] == "webpack://src/math.ts"
    assert "secret source" not in repr(detail)

    reader = handle(
        server, server.scoped_api_key("rum_reader", ["cards:read", "bifrost_query:read"])
    )
    hidden = reader.error("storefront", event_id, window())["mapping"]
    assert (hidden["status"], hidden["source_access"], hidden.get("frames")) == (
        "resolved",
        False,
        None,
    )

    rum.delete_source("storefront", artifact["artifact_id"])
    assert rum.error("storefront", event_id, window())["mapping"]["status"] == "unavailable"


def test_foreign_relays_and_invalid_input_are_refused(server: WyrdTestServer) -> None:
    key = server.bootstrap_service(["admin"], name="rum-owner")
    rum = handle(server, key)
    rum.put_application("checkout", {"service": "rum-owner", "environments": ["production"]})

    _, runtime_key = runtime_account("rum-owner", client(server, key))
    with pytest.raises(WyrdError) as rootless:
        handle(server, runtime_key).ingest("checkout", batch([type_error()]))
    assert rootless.value.code == "WYRD_AUTH_403_WORKLOAD_CONTEXT_REQUIRED"

    with pytest.raises(WyrdError) as invalid:
        rum.ingest("checkout", batch([type_error()]) | {"environment": "staging"})
    assert invalid.value.code == "WYRD_RUM_400_INVALID_REQUEST"

    with pytest.raises(WyrdError) as malformed:
        rum.ingest("checkout", cast("RumBatch", {"batch_id": "not-a-uuid"}))
    assert malformed.value.code == "WYRD_SPEC_400_VALIDATION"
    assert malformed.value.details["field"] == "batch"

    with pytest.raises(WyrdError) as missing:
        rum.application("absent")
    assert missing.value.code == "WYRD_RUM_404_NOT_FOUND"
