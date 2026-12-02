from typing import Literal, NotRequired, TypeAlias, TypedDict

from ..client import WyrdClient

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

class Rum:
    """Tenant-scoped browser RUM handle.

    Every call blocks with the GIL released until the server answers.
    Application writes need ``cards:write`` on the application's Service
    family; ingest needs ``bifrost_record:write`` and a caller running as the
    application's Service; uploads need ``rum_source:write``. Collected
    events are explored over HTTP in the Wyrd UI.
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

__all__ = ["Rum"]
