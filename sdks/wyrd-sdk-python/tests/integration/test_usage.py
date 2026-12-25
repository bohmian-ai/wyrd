"""A tenant administrator reads the tenant's accepted ingress from Python."""

from __future__ import annotations

from datetime import UTC, datetime, timedelta
from typing import TYPE_CHECKING

import pytest
from pydantic import BaseModel
from wyrd import WyrdError
from wyrd.bifrost import Bifrost, TableConfig
from wyrd.client import WyrdClient
from wyrd.testing import WyrdTestServer
from wyrd.usage import Usage

if TYPE_CHECKING:
    from wyrd.usage import UsageQuery, UsageReport

pytestmark = pytest.mark.integration

SOURCES = [
    "traces",
    "logs",
    "metrics",
    "verification",
    "gateway",
    "custom_data",
    "other_managed",
]


class Label(BaseModel):
    label: str


LABELS = ["a", "bb", "ccc"]


def custom_data(report: UsageReport) -> tuple[int, int]:
    """The report's custom-data ``(bytes, rows)`` total."""
    [total] = [t for t in report["totals"] if t["source"] == "custom_data"]
    return total["bytes"], total["rows"]


def day_start(at: datetime) -> str:
    """The UTC day ``at`` falls in, as the wire spells a bucket start."""
    return at.replace(hour=0, minute=0, second=0, microsecond=0).isoformat().replace("+00:00", "Z")


def hours(span: int) -> UsageQuery:
    """An hourly query over the ``span`` hours ending now."""
    now = datetime.now(UTC)
    return {
        "from": (now - timedelta(hours=span)).isoformat(),
        "to": now.isoformat(),
        "granularity": "hour",
    }


def test_admin_reads_a_provisional_report_of_every_source(wyrd_server: WyrdTestServer) -> None:
    wyrd_server.project_usage()
    report = Usage().read(hours(2))

    assert report["meter_version"] == 1
    assert report["granularity"] == "hour"
    assert report["provisional"] is True
    assert [total["source"] for total in report["totals"]] == SOURCES
    assert report["total_bytes"] == sum(total["bytes"] for total in report["totals"])
    assert report["storage"] is not None, "current storage is measured"
    assert report["storage"]["stored_bytes"] >= report["storage"]["standalone_bytes"] >= 0
    assert report["storage"]["provisional"] is True
    assert report["storage_period"]["provisional"] is True
    assert int(report["storage_period"]["standalone_byte_microseconds"]) >= 0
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


def test_written_rows_read_back_as_exact_daily_usage_of_their_tenant(
    wyrd_server: WyrdTestServer,
) -> None:
    tenant = wyrd_server.seed_tenant("usage-writer")
    client = WyrdClient(
        credential=wyrd_server.bootstrap_service_in_tenant(tenant, ["admin"], name="usage-admin")
    )
    labels = Bifrost.connect(TableConfig(Label, "bifrost.datasets.usage_labels"), client)
    labels.register()
    before = datetime.now(UTC)
    for label in LABELS:
        labels.insert(Label(label=label))
    labels.flush()
    labels.shutdown()
    wyrd_server.project_usage()

    query: UsageQuery = {
        "from": (before - timedelta(days=1)).isoformat(),
        "to": datetime.now(UTC).isoformat(),
    }
    report = Usage(client).read(query)

    assert report["granularity"] == "day", "a query without granularity reads days"
    assert custom_data(report) == (6, 3), "each label counts once at its UTF-8 length"
    custom = [b for b in report["buckets"] if b["source"] == "custom_data"]
    assert [(b["bytes"], b["rows"]) for b in custom] == [(6, 3)]
    assert custom[0]["start"] in {day_start(before), day_start(datetime.now(UTC))}
    assert report["freshness"]["pending_summaries"] == 0
    assert report["freshness"]["last_projected_at"] is not None
    other = WyrdClient(
        credential=wyrd_server.bootstrap_service_in_tenant(
            wyrd_server.seed_tenant("usage-reader"), ["admin"], name="usage-reader"
        )
    )
    assert custom_data(Usage(other).read(query)) == (0, 0), "another tenant reads none of it"
