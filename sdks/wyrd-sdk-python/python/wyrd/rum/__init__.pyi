from collections.abc import Mapping
from typing import Any, Literal, NotRequired, TypeAlias, TypedDict

from ..client import WyrdClient

JsonDict: TypeAlias = dict[str, Any]
"""A wire document in its ``wyrd_spec::rum`` JSON shape."""

RumMappingStatus: TypeAlias = Literal[
    "pending", "resolved", "unmatched", "unavailable", "not_applicable"
]
"""Whether an error's stack resolved against an uploaded source map."""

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
    """The caller tenant's applications."""

    applications: list[RumApplication]

class RumBatchReceipt(TypedDict):
    """How many events of a batch were stored now and how many already were."""

    batch_id: str
    accepted: int
    duplicates: int

class RumSourceArtifactIdentity(TypedDict, total=False):
    """The build a source map belongs to: ``release`` plus a minified path, a debug id, or both."""

    release: str
    minified_path: str | None
    debug_id: str | None

class RumSourceArtifact(TypedDict):
    """One stored private source map; its contents are never returned."""

    artifact_id: str
    release: str
    minified_path: str | None
    debug_id: str | None
    size_bytes: int
    sha256: str
    uploaded_at: str

class RumSourceArtifactList(TypedDict):
    """An application's live source maps."""

    artifacts: list[RumSourceArtifact]

RumRange = TypedDict("RumRange", {"from": str, "to": str, "limit": NotRequired[int | None]})
"""A read window: ``from`` before ``to`` (RFC 3339), and ``limit`` from 1 to 500 (default 100)."""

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
    def put_application(
        self, name: str, application: RumApplicationWrite | Mapping[str, Any]
    ) -> RumApplication:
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
    def applications(self) -> RumApplicationList:
        """List the caller tenant's applications."""
        ...
    def delete_application(self, name: str) -> None:
        """Delete application ``name``.

        Args:
            name: the application's name.

        Raises:
            WyrdError: ``WYRD_RUM_404_NOT_FOUND`` when it does not exist.

        """
        ...
    def ingest(self, name: str, batch: Mapping[str, Any]) -> RumBatchReceipt:
        """Relay one browser batch to application ``name``.

        A retried batch, or its events under another batch id, are counted as
        duplicates and stored once.

        Args:
            name: the application's name.
            batch: a ``RumBatch`` as the browser SDK sent it.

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
        identity: RumSourceArtifactIdentity | Mapping[str, Any],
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
    def sessions(self, name: str, range: RumRange | Mapping[str, Any]) -> JsonDict:
        """List sessions as a ``RumSessionList``.

        Args:
            name: the application's name.
            range: the read window.

        """
        ...
    def session(self, name: str, session_id: str, range: RumRange | Mapping[str, Any]) -> JsonDict:
        """Read one session's ordered timeline as a ``RumSessionTimeline``.

        Args:
            name: the application's name.
            session_id: the browser session id.
            range: the read window.

        Raises:
            WyrdError: ``WYRD_RUM_404_NOT_FOUND`` when no event of it is in range.

        """
        ...
    def errors(self, name: str, range: RumRange | Mapping[str, Any]) -> JsonDict:
        """List error groups as a ``RumErrorGroupList``.

        Args:
            name: the application's name.
            range: the read window.

        """
        ...
    def error(self, name: str, event_id: str, range: RumRange | Mapping[str, Any]) -> JsonDict:
        """Read one error as a ``RumErrorDetail``.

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
    def performance(self, name: str, range: RumRange | Mapping[str, Any]) -> JsonDict:
        """Summarize view vitals and resources as a ``RumPerformance``.

        Args:
            name: the application's name.
            range: the read window.

        """
        ...

__all__ = ["Rum"]
