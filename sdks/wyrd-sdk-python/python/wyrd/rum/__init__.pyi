from typing import Literal, NotRequired, TypeAlias, TypedDict

from ..client import WyrdClient

RumMappingStatus: TypeAlias = Literal[
    "pending", "resolved", "unmatched", "unavailable", "not_applicable"
]
"""Whether an error's stack resolved against an uploaded source map."""

RumLoadingType: TypeAlias = Literal["initial", "route_change"]
RumInitiator: TypeAlias = Literal["fetch", "xhr"]
RumResourceOutcome: TypeAlias = Literal["ok", "error", "aborted"]
RumErrorSource: TypeAlias = Literal["error", "unhandled_rejection", "manual"]
RumVitalName: TypeAlias = Literal["LCP", "INP", "CLS"]
RumVitalUnit: TypeAlias = Literal["ms", "unitless"]

class RumApplicationWrite(TypedDict):
    """An application's Service name and the environments it may report."""

    service: str
    environments: list[str]

class RumApplication(TypedDict):
    """A registered application; timestamps are RFC 3339 UTC strings."""

    name: str
    application_id: str
    service: str
    environments: list[str]
    created_at: str
    updated_at: str

class RumApplicationList(TypedDict):
    """One page of the caller tenant's applications, by name."""

    applications: list[RumApplication]
    next_after: str | None

class RumApplicationPage(TypedDict, total=False):
    """One keyset page of the application listing."""

    after: str | None
    limit: int | None

class RumSdk(TypedDict):
    """The browser SDK that produced a batch."""

    name: str
    version: str

class RumVitalSupport(TypedDict):
    """Which Web Vitals the view's browser can measure."""

    lcp: bool
    inp: bool
    cls: bool

class RumView(TypedDict):
    """A page or route view."""

    name: str
    loading_type: RumLoadingType
    vital_support: RumVitalSupport

class RumResource(TypedDict):
    """One ``fetch`` or XHR request; trace ids are set for a traced origin."""

    initiator: RumInitiator
    method: str
    url: str
    status_code: NotRequired[int | None]
    duration_ms: float
    outcome: RumResourceOutcome
    trace_id: NotRequired[str | None]
    span_id: NotRequired[str | None]

class RumError(TypedDict):
    """A JavaScript error; ``debug_ids`` maps a bundle URL to its build debug id."""

    source: RumErrorSource
    type: str
    message: str
    stack: NotRequired[str | None]
    debug_ids: NotRequired[dict[str, str]]

class RumAction(TypedDict):
    """A named user action."""

    name: str
    duration_ms: NotRequired[float | None]

class RumLongTask(TypedDict):
    """A main-thread task over 50 ms."""

    duration_ms: float

class RumVital(TypedDict):
    """One Web Vitals sample; a later sample of ``metric_id`` replaces it."""

    name: RumVitalName
    value: float
    unit: RumVitalUnit
    metric_id: str

class _RumEventBase(TypedDict):
    event_id: str
    session_id: str
    view_id: NotRequired[str | None]
    sequence: int
    client_time: str
    user_id: NotRequired[str | None]

class RumViewEvent(_RumEventBase):
    """A view event."""

    kind: Literal["view"]
    view: RumView

class RumResourceEvent(_RumEventBase):
    """A request event."""

    kind: Literal["resource"]
    resource: RumResource

class RumErrorEvent(_RumEventBase):
    """An error event."""

    kind: Literal["error"]
    error: RumError

class RumActionEvent(_RumEventBase):
    """A user action event."""

    kind: Literal["action"]
    action: RumAction

class RumLongTaskEvent(_RumEventBase):
    """A long task event."""

    kind: Literal["long_task"]
    long_task: RumLongTask

class RumVitalEvent(_RumEventBase):
    """A Web Vitals sample event."""

    kind: Literal["vital"]
    vital: RumVital

RumEvent: TypeAlias = (
    RumViewEvent
    | RumResourceEvent
    | RumErrorEvent
    | RumActionEvent
    | RumLongTaskEvent
    | RumVitalEvent
)
"""One browser event, tagged by ``kind``."""

class RumBatch(TypedDict):
    """One batch as the browser SDK sends it to the relay."""

    batch_id: str
    release: str
    environment: str
    sample_rate: float
    sdk: RumSdk
    events: list[RumEvent]

class RumBatchReceipt(TypedDict):
    """How many events of a batch were stored now and how many already were."""

    batch_id: str
    accepted: int
    duplicates: int

class RumSourceArtifactIdentity(TypedDict):
    """The build a source map belongs to: ``release`` plus a minified path, a debug id, or both."""

    release: str
    minified_path: NotRequired[str | None]
    debug_id: NotRequired[str | None]

class RumSourceArtifact(TypedDict):
    """One stored private source map; its contents are never returned."""

    artifact_id: str
    release: str
    minified_path: NotRequired[str | None]
    debug_id: NotRequired[str | None]
    size_bytes: int
    sha256: str
    uploaded_at: str

class RumSourceArtifactList(TypedDict):
    """An application's live source maps."""

    artifacts: list[RumSourceArtifact]

RumRange = TypedDict("RumRange", {"from": str, "to": str, "limit": NotRequired[int | None]})
"""A read window: ``from`` before ``to`` (RFC 3339), and ``limit`` from 1 to 500 (default 100)."""

class RumStoredEvent(TypedDict):
    """An event with the batch context and ingestion time the server stored."""

    event: RumEvent
    release: str
    environment: str
    sample_rate: float
    ingested_at: str

class RumSessionSummary(TypedDict):
    """One session's span, counts, release and sampling."""

    session_id: str
    started_at: str
    ended_at: str
    events: int
    views: int
    errors: int
    release: str
    environment: str
    sample_rate: float

class RumSessionList(TypedDict):
    """Sessions, most recent first."""

    sessions: list[RumSessionSummary]

class RumSessionTimeline(TypedDict):
    """One session's events in order."""

    session_id: str
    events: list[RumStoredEvent]

class RumErrorGroup(TypedDict):
    """Errors grouped by type and message."""

    type: str
    message: str
    count: int
    sessions: int
    last_seen: str
    latest_event_id: str

class RumErrorGroupList(TypedDict):
    """Error groups, most frequent first."""

    groups: list[RumErrorGroup]

class RumStackFrame(TypedDict):
    """One stack frame; ``line`` and ``column`` are 1-based."""

    function: NotRequired[str | None]
    file: str
    line: int
    column: int

class RumResolvedFrame(TypedDict):
    """A minified frame and its original location, when the map has one."""

    minified: RumStackFrame
    original: NotRequired[RumStackFrame | None]

class RumStackMapping(TypedDict):
    """An error's mapping; ``frames`` is set only for a ``rum_source:read`` caller."""

    status: RumMappingStatus
    source_access: bool
    frames: NotRequired[list[RumResolvedFrame] | None]

class RumErrorDetail(TypedDict):
    """One error event with its stack mapping."""

    event: RumStoredEvent
    mapping: RumStackMapping

class RumVitalSummary(TypedDict):
    """A vital's p75 over each view's final sample, with browser coverage."""

    name: RumVitalName
    unit: RumVitalUnit
    p75: NotRequired[float | None]
    views: int
    supported_views: int
    total_views: int

class RumResourceSummary(TypedDict):
    """Request latency and failures by method and URL."""

    method: str
    url: str
    count: int
    failures: int
    p75_ms: float

class RumPerformance(TypedDict):
    """Vitals, slowest requests, and the sampling rates in range."""

    vitals: list[RumVitalSummary]
    resources: list[RumResourceSummary]
    sample_rates: list[float]
    sample_rate_count: int

class Rum:
    """Tenant-scoped browser RUM handle.

    Every call blocks with the GIL released until the server answers.
    Application writes need ``cards:write`` on the application's Service
    family; ingest needs ``bifrost_record:write`` and a caller running as the
    application's Service; uploads need ``rum_source:write``; reads need
    ``cards:read`` on the Service family and ``bifrost_query:read``, and
    original error frames also need ``rum_source:read``.
    """

    def __init__(self, client: WyrdClient | None = None) -> None:
        """Build a handle; no IO or credential resolution happens here.

        Args:
            client: the ``WyrdClient`` to act as. Omitted, the ambient client
                resolves on the first call.

        """
        ...
    @staticmethod
    def connect(client: WyrdClient | None = None) -> Rum:
        """Build a handle and connect it now.

        Args:
            client: the ``WyrdClient`` to act as. Omitted, the ambient client
                resolves now.

        Raises:
            WyrdError: ``WYRD_CLIENT_401_NO_CREDENTIALS`` when no credential
                resolves; the server's error for a refused exchange.

        """
        ...
    def put_application(self, name: str, application: RumApplicationWrite) -> RumApplication:
        """Create or replace application ``name``.

        Args:
            name: the application's name.
            application: its Service and allowed environments.

        Raises:
            WyrdError: ``WYRD_SPEC_400_VALIDATION`` for an invalid name or
                document; ``WYRD_RUM_400_INVALID_REQUEST`` for an unknown
                Service; ``WYRD_PERMISSION_403_DENIED_RBAC`` without permission.

        """
        ...
    def application(self, name: str) -> RumApplication:
        """Read application ``name``.

        Args:
            name: the application's name.

        Raises:
            WyrdError: ``WYRD_RUM_404_NOT_FOUND`` when it does not exist in the
                caller's tenant.

        """
        ...
    def applications(self, page: RumApplicationPage | None = None) -> RumApplicationList:
        """List one page of the caller tenant's applications, by name.

        Pass the answer's ``next_after`` as ``page["after"]`` for the next page.

        Args:
            page: the cursor and page size; omitted, the first 100 names.

        Raises:
            WyrdError: ``WYRD_RUM_400_INVALID_REQUEST`` when ``limit`` is outside 1..=500.
        """
        ...
    def delete_application(self, name: str) -> None:
        """Delete application ``name``.

        Args:
            name: the application's name.

        Raises:
            WyrdError: ``WYRD_RUM_404_NOT_FOUND`` when it does not exist.

        """
        ...
    def ingest(self, name: str, batch: RumBatch) -> RumBatchReceipt:
        """Relay one browser batch to application ``name``.

        A retried batch, or its events under another batch id, are counted as
        duplicates and stored once.

        Args:
            name: the application's name.
            batch: the batch as the browser SDK sent it.

        Raises:
            WyrdError: ``WYRD_RUM_400_INVALID_REQUEST`` for an invalid batch or
                an unregistered release or environment;
                ``WYRD_VALA_403_BIFROST_CARD_SCOPE`` when the caller runs as
                another Service; ``WYRD_AUTH_403_WORKLOAD_CONTEXT_REQUIRED``
                when it runs as no Service.

        """
        ...
    def upload_source(
        self,
        name: str,
        identity: RumSourceArtifactIdentity,
        source_map: bytes,
    ) -> RumSourceArtifact:
        """Upload one private source map of application ``name``.

        Args:
            name: the application's name.
            identity: the release plus minified path, debug id, or both.
            source_map: the map's bytes.

        Raises:
            WyrdError: ``WYRD_RUM_400_INVALID_REQUEST`` for an invalid map or a
                debug id the map does not declare.

        """
        ...
    def sources(self, name: str) -> RumSourceArtifactList:
        """List application ``name``'s live source maps.

        Args:
            name: the application's name.

        """
        ...
    def delete_source(self, name: str, artifact_id: str) -> None:
        """Delete one source map; errors it resolved report ``unavailable``.

        Args:
            name: the application's name.
            artifact_id: the map's ``artifact_id``.

        Raises:
            WyrdError: ``WYRD_RUM_404_NOT_FOUND`` when it does not exist.

        """
        ...
    def sessions(self, name: str, range: RumRange) -> RumSessionList:
        """List sessions, most recent first.

        Args:
            name: the application's name.
            range: the read window.

        """
        ...
    def session(self, name: str, session_id: str, range: RumRange) -> RumSessionTimeline:
        """Read one session's ordered timeline.

        Args:
            name: the application's name.
            session_id: the browser session id.
            range: the read window.

        Raises:
            WyrdError: ``WYRD_RUM_404_NOT_FOUND`` when no event of it is in range.

        """
        ...
    def errors(self, name: str, range: RumRange) -> RumErrorGroupList:
        """List error groups.

        Args:
            name: the application's name.
            range: the read window.

        """
        ...
    def error(self, name: str, event_id: str, range: RumRange) -> RumErrorDetail:
        """Read one error with its stack mapping.

        ``mapping["frames"]`` is ``None`` unless the caller may read private
        source; ``mapping["status"]`` is a ``RumMappingStatus``.

        Args:
            name: the application's name.
            event_id: the error event's id.
            range: the read window.

        Raises:
            WyrdError: ``WYRD_RUM_404_NOT_FOUND`` when the event is not in range.

        """
        ...
    def performance(self, name: str, range: RumRange) -> RumPerformance:
        """Summarize view vitals and resources.

        Args:
            name: the application's name.
            range: the read window.

        """
        ...

__all__ = ["Rum"]
