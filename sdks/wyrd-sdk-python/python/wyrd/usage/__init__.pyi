from typing import Literal, NotRequired, TypeAlias, TypedDict

from ..client import WyrdClient

UsageSource: TypeAlias = Literal[
    "traces",
    "logs",
    "metrics",
    "verification",
    "gateway",
    "custom_data",
    "other_managed",
]
"""The closed category every accepted byte is counted under."""

UsageGranularity: TypeAlias = Literal["hour", "day"]
"""The UTC bucket a report sums by."""

UsageQuery = TypedDict(
    "UsageQuery",
    {"from": str, "to": str, "granularity": NotRequired[UsageGranularity]},
)
"""A usage range: RFC 3339 ``from`` (inclusive) and ``to`` (exclusive).

The server widens the range to whole buckets. ``granularity`` defaults to
``day``; an hourly range covers at most 31 days and a daily one 400.
"""

class UsageBucket(TypedDict):
    """One source's counts in one bucket starting at ``start`` (RFC 3339 UTC)."""

    start: str
    source: UsageSource
    bytes: int
    rows: int
    objects: int

class UsageSourceTotal(TypedDict):
    """One source's counts over the whole range."""

    source: UsageSource
    bytes: int
    rows: int
    objects: int

class UsageFreshness(TypedDict):
    """How current the counts are.

    ``last_projected_at`` is when the tenant's counts were last recorded, or
    ``None`` before the first; ``pending_summaries`` counts accepted data not
    yet recorded, the oldest at ``oldest_pending_at``.
    """

    last_projected_at: str | None
    pending_summaries: int
    oldest_pending_at: str | None

class UsageStorage(TypedDict):
    """What the tenant's objects occupy in storage now, across every period.

    ``stored_bytes`` counts every stored object, Bifrost files included;
    ``standalone_bytes`` only Card, File, source-map, and Gateway capture
    content. Both are listed at ``measured_at``, hourly, and are
    ``provisional``: later writes and deletes appear in the next listing.
    Storage never derives ingress, nor ingress it.
    """

    stored_bytes: int
    standalone_bytes: int
    measured_at: str
    provisional: bool

UsageStoragePeriod = TypedDict(
    "UsageStoragePeriod",
    {
        "from": str,
        "to": str,
        "measured_through": str,
        "standalone_byte_microseconds": str,
        "complete": bool,
        "provisional": bool,
    },
)
"""Standalone object storage accrued over ``from``/``to``.

``standalone_byte_microseconds`` is an exact integer decimal string: each
completed standalone object's size times the part of its stored lifetime
inside the range, through ``measured_through``. ``complete`` is false while
a due hour is unproven, which makes the measure a partial sum rather than a
measured zero. ``provisional`` is true while accrual may still change.
"""

class UsageEstimate(TypedDict):
    """Estimated charges of one UTC calendar month under its pinned pricing.

    ``pricing_revision`` prices the whole month: a pricing change applies
    from the next month, without repricing or proration. Amounts are exact
    decimal strings in ``currency`` with at most 12 fractional digits,
    longer fractions truncated; display formatting is the reader's. An
    unpriced category is ``"0"``. A charge whose usage is not completely
    measured is ``None``, and then so is ``total_amount``. ``provisional``
    is true while an amount may still grow.
    """

    pricing_revision: str
    currency: str
    base_amount: str
    ingress_amount: str | None
    storage_amount: str | None
    total_amount: str | None
    provisional: bool

UsageReport = TypedDict(
    "UsageReport",
    {
        "meter_version": int,
        "accounting_start": str,
        "retained_from": str,
        "granularity": UsageGranularity,
        "from": str,
        "to": str,
        "buckets": list[UsageBucket],
        "totals": list[UsageSourceTotal],
        "total_bytes": int,
        "provisional": bool,
        "freshness": UsageFreshness,
        "storage": UsageStorage | None,
        "storage_period": UsageStoragePeriod,
        "estimate": UsageEstimate | None,
    },
)
"""Exact accepted ingress over the widened range ``from``/``to``.

``buckets`` lists nonzero buckets in start, then source order; ``totals``
lists every source. Intake before ``accounting_start`` or before
``retained_from`` is not counted. ``provisional`` is true while the totals
may still grow. ``storage`` reports retained storage apart from ingress,
``None`` before its first measurement, and
``storage_period`` the standalone storage accrued over the range.
``estimate`` is present only for a range of exactly one UTC calendar month
with pricing in effect at its start.
"""

class Usage:
    """Tenant-scoped usage handle.

    Every call blocks with the GIL released until the server answers and
    needs ``usage:read``.
    """

    def __init__(self, client: WyrdClient | None = None) -> None:
        """Build a handle; no IO or credential resolution happens here.

        The first server operation connects exactly as ``connect`` does, once
        per handle, and raises its errors.

        Args:
            client: the ``WyrdClient`` to act as, sharing its transport and
                token cache. Omitted, the ambient client resolves from
                ``[client]`` in the Wyrd ``config.toml``, then the
                environment, then the saved ``wyrd auth login``.

        """
        ...
    @staticmethod
    def connect(client: WyrdClient | None = None) -> Usage:
        """Build a handle and connect it now.

        Args:
            client: the ``WyrdClient`` to act as. Omitted, the ambient client
                resolves as for the constructor.

        Raises:
            WyrdError: ``WYRD_CLIENT_401_NO_CREDENTIALS`` when no credential
                resolves; the server's error for a refused credential
                exchange.

        """
        ...

    def read(self, query: UsageQuery) -> UsageReport:
        """Read the caller tenant's usage over ``query``.

        Args:
            query: the UTC range to sum, ``from`` inclusive and ``to``
                exclusive, widened to whole buckets; ``granularity`` is
                ``"day"`` (at most 400 days, the default when omitted) or
                ``"hour"`` (at most 31 days).

        Raises:
            WyrdError: ``WYRD_SPEC_400_VALIDATION`` for a malformed or
                over-long range; ``WYRD_PERMISSION_403_DENIED_RBAC`` without
                ``usage:read``; ``WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE``
                when accounting cannot be read.

        """
        ...

__all__ = ["Usage"]
