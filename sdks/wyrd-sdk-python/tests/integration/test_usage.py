"""A tenant administrator reads the tenant's accepted ingress from Python."""

from __future__ import annotations

from datetime import UTC, datetime, timedelta
from typing import TYPE_CHECKING

import pytest
from wyrd import WyrdError
from wyrd.client import WyrdClient
from wyrd.testing import WyrdTestServer
from wyrd.usage import Usage

if TYPE_CHECKING:
    from wyrd.usage import UsageQuery

pytestmark = pytest.mark.integration

SOURCES = [
    "traces",
    "logs",
    "metrics",
    "verification",
    "gateway",
    "custom_data",
    "object_content",
    "other_managed",
]


def hours(span: int) -> UsageQuery:
    """An hourly query over the ``span`` hours ending now."""
    now = datetime.now(UTC)
    return {
        "from": (now - timedelta(hours=span)).isoformat(),
        "to": now.isoformat(),
        "granularity": "hour",
    }


def test_admin_reads_a_provisional_report_of_every_source(wyrd_server: WyrdTestServer) -> None:
    report = Usage().read(hours(2))

    assert report["meter_version"] == 1
    assert report["granularity"] == "hour"
    assert report["provisional"] is True
    assert [total["source"] for total in report["totals"]] == SOURCES
    assert report["total_bytes"] == sum(total["bytes"] for total in report["totals"])
    assert report["storage"]["stored_bytes"] >= 0
    assert report["retained_from"] < report["from"]


def test_an_over_long_hourly_range_is_refused(wyrd_server: WyrdTestServer) -> None:
    with pytest.raises(WyrdError) as raised:
        Usage().read(hours(24 * 40))
    assert raised.value.code == "WYRD_SPEC_400_VALIDATION"


def test_a_caller_without_usage_read_is_refused(wyrd_server: WyrdTestServer) -> None:
    writer = Usage(
        WyrdClient(
            credential=wyrd_server.scoped_api_key("usage_writer", ["cards:read", "cards:write"])
        )
    )
    with pytest.raises(WyrdError) as raised:
        writer.read(hours(2))
    assert raised.value.code == "WYRD_PERMISSION_403_DENIED_RBAC"
