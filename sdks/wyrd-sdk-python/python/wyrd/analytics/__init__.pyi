from typing import Any, Literal, TypeAlias, TypedDict

from ..client import WyrdClient

AnalyticsAssetKind: TypeAlias = Literal["query", "chart", "dashboard"]
"""What a saved asset is."""

AccessLevel: TypeAlias = Literal["read", "edit", "manage"]
"""An explicit grant's level on one asset."""

AnalyticsDefinition: TypeAlias = dict[str, Any]
"""``{"kind": "query" | "chart" | "dashboard", "spec": {...}}``, as the wire contract defines it."""

class AssetAccess(TypedDict):
    """What the caller may do with an asset's definition."""

    read: bool
    edit: bool
    manage: bool

class AnalyticsAssetSummary(TypedDict, total=False):
    """An asset's identity, ownership and the caller's access."""

    id: str
    kind: AnalyticsAssetKind
    revision: int
    title: str
    description: str
    association: dict[str, Any]
    provenance: dict[str, Any]
    created_by: str
    maintainer: str
    created_at: str
    updated_at: str
    archived_at: str
    access: AssetAccess

class AnalyticsAsset(TypedDict, total=False):
    """One asset at one immutable revision."""

    summary: AnalyticsAssetSummary
    revision: int
    title: str
    description: str
    definition: AnalyticsDefinition
    revision_created_by: str
    revision_created_at: str

class CreateAnalyticsAssetRequest(TypedDict, total=False):
    """Save a new asset; ``association`` needs that Service family's Card write."""

    title: str
    description: str
    definition: AnalyticsDefinition
    association: dict[str, Any]
    provenance: dict[str, Any]

class UpdateAnalyticsAssetRequest(TypedDict, total=False):
    """Save a new revision; a stale ``base_revision`` is refused with the current one."""

    base_revision: int
    title: str
    description: str
    definition: AnalyticsDefinition

class GrantAssetAccessRequest(TypedDict, total=False):
    """Grant an account or group access; ``include_dependencies`` also shares private references."""

    subject: dict[str, Any]
    level: AccessLevel
    include_dependencies: bool

class Analytics:
    """Saved analytics handle; every call blocks with the GIL released and raises ``WyrdError``."""

    def __init__(self, client: WyrdClient | None = None) -> None:
        """Build a handle that connects on first use.

        Args:
            client: the ``WyrdClient`` to act as. Omitted, the ambient client
                resolves from the environment and ``config.toml``.

        """
        ...

    def list(self, include_archived: bool = False) -> dict[str, Any]:
        """List the assets the caller may read as ``{"assets": [...]}``.

        Args:
            include_archived: whether archived assets are listed too.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def create(self, request: CreateAnalyticsAssetRequest) -> AnalyticsAsset:
        """Save one new asset at revision 1.

        Args:
            request: the request body, as the wire contract defines it.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def get(self, id: str) -> AnalyticsAsset:
        """Read one asset at its current revision.

        Args:
            id: the asset id.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def revision(self, id: str, revision: int) -> AnalyticsAsset:
        """Read one asset at one exact revision.

        Args:
            id: the asset id.
            revision: the exact revision to read.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def revisions(self, id: str) -> dict[str, Any]:
        """List one asset's revisions, newest first.

        Args:
            id: the asset id.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def update(self, id: str, request: UpdateAnalyticsAssetRequest) -> AnalyticsAsset:
        """Save a new revision from ``base_revision``.

        A stale base raises ``WYRD_ANALYTICS_409_REVISION_CONFLICT``.

        Args:
            id: the asset id.
            request: the request body, as the wire contract defines it.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def copy(self, id: str, request: dict[str, Any]) -> AnalyticsAsset:
        """Copy one readable revision into a new asset the caller maintains.

        Args:
            id: the asset id.
            request: the request body, as the wire contract defines it.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def archive(self, id: str) -> AnalyticsAssetSummary:
        """Archive one asset; existing pins keep working.

        Args:
            id: the asset id.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def references(self, id: str) -> dict[str, Any]:
        """List the readable assets pinning one asset and how many are hidden.

        Args:
            id: the asset id.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def access(self, id: str) -> dict[str, Any]:
        """Show the maintainer, association and explicit grants.

        Args:
            id: the asset id.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def grant(self, id: str, request: GrantAssetAccessRequest) -> dict[str, Any]:
        """Grant access and return the asset's access after it.

        A private dependency without ``include_dependencies`` raises
        ``WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY``.

        Args:
            id: the asset id.
            request: the request body, as the wire contract defines it.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def revoke(self, id: str, binding_id: str) -> dict[str, Any]:
        """Revoke one explicit grant.

        Args:
            id: the asset id.
            binding_id: the grant binding id from ``access``.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def set_maintainer(self, id: str, request: dict[str, Any]) -> AnalyticsAssetSummary:
        """Reassign who maintains one asset.

        Args:
            id: the asset id.
            request: the request body, as the wire contract defines it.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def execute(self, request: dict[str, Any]) -> dict[str, Any]:
        """Run one saved or draft query or chart as the caller.

        A refusal or failure is the returned ``outcome``.

        Args:
            request: the request body, as the wire contract defines it.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def execute_dashboard(self, id: str, request: dict[str, Any]) -> dict[str, Any]:
        """Run one dashboard's visible panels as the caller, each with its own outcome.

        Args:
            id: the asset id.
            request: the request body, as the wire contract defines it.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def execute_dashboard_definition(self, request: dict[str, Any]) -> dict[str, Any]:
        """Run one unsaved dashboard definition's panels as the caller; nothing is stored.

        Args:
            request: the request body, as the wire contract defines it.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_400_INVALID_DEFINITION`` for an invalid
                definition; the server's stable code otherwise.

        """
        ...

__all__ = ["Analytics"]
