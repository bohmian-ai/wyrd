from typing import Any, Literal, NotRequired, TypeAlias, TypedDict

from ..auth import BindingSubject
from ..client import WyrdClient
from ..verify import CardRefWire

AnalyticsAssetKind: TypeAlias = Literal["query", "chart", "dashboard"]
"""What a saved asset is."""

AccessLevel: TypeAlias = Literal["read", "edit", "manage"]
"""An explicit grant's level on one asset."""

ScalarType: TypeAlias = Literal["string", "integer", "float", "boolean"]
"""A declared variable's scalar type."""

QueryParam: TypeAlias = bool | int | float | str | None
"""One positional SQL parameter value; ``None`` binds SQL ``NULL``."""

class AssetRevisionRef(TypedDict):
    """One exact revision of one asset."""

    id: str
    revision: int

class ContextBinding(TypedDict):
    """A parameter bound from the execution context."""

    binding: Literal["range_start", "range_end", "bucket", "environment", "service"]

class VariableBinding(TypedDict):
    """A parameter bound from one declared scalar variable."""

    binding: Literal["variable"]
    name: str
    value_type: ScalarType
    default: NotRequired[QueryParam]

ParameterBinding: TypeAlias = ContextBinding | VariableBinding
"""How one positional ``$n`` parameter is bound, keyed by ``binding``."""

class QueryDefinition(TypedDict):
    """One SQL read and its positional parameter bindings."""

    sql: str
    parameters: NotRequired[list[ParameterBinding]]

class TimeseriesVisualization(TypedDict):
    """Lines, or stacked bars, over a temporal ``x``, optionally split by ``series``."""

    type: Literal["timeseries"]
    x: str
    y: list[str]
    series: NotRequired[str]
    mark: NotRequired[Literal["line", "bar"]]

class BarVisualization(TypedDict):
    """Bars over a string ``x``."""

    type: Literal["bar"]
    x: str
    y: list[str]

class StatVisualization(TypedDict):
    """One number: ``y``, or the result's only column."""

    type: Literal["stat"]
    y: NotRequired[str]

class TableVisualization(TypedDict):
    """The result as a table."""

    type: Literal["table"]

Visualization: TypeAlias = (
    TimeseriesVisualization | BarVisualization | StatVisualization | TableVisualization
)
"""How a chart draws its result columns, keyed by ``type``."""

class InlineQuery(TypedDict):
    """A chart's own query."""

    inline: QueryDefinition

class SavedQuery(TypedDict):
    """A chart pinning one exact saved query revision."""

    saved: AssetRevisionRef

class ChartDefinition(TypedDict):
    """A visualization over one inline or pinned query."""

    visualization: Visualization
    unit: NotRequired[str]
    query: InlineQuery | SavedQuery

class PanelLayout(TypedDict):
    """A panel's grid position and size."""

    x: int
    y: int
    w: int
    h: int

class SavedChart(TypedDict):
    """A panel pinning one exact saved chart revision."""

    saved: AssetRevisionRef

class InlineChart(TypedDict):
    """A panel's own chart."""

    inline: ChartDefinition

class DashboardPanel(TypedDict):
    """One placed chart."""

    id: str
    title: NotRequired[str]
    layout: PanelLayout
    chart: SavedChart | InlineChart

class DashboardVariable(TypedDict):
    """One dashboard-wide scalar variable."""

    name: str
    value_type: ScalarType
    default: NotRequired[QueryParam]

AbsoluteRange = TypedDict("AbsoluteRange", {"from": str, "to": str})
"""Absolute RFC 3339 bounds; ``from`` precedes ``to``."""

class RelativeRange(TypedDict):
    """The last ``last`` before resolution, such as ``6h``."""

    last: str

RangeSpec: TypeAlias = AbsoluteRange | RelativeRange
"""A time range: absolute bounds, or relative to when it is resolved."""

class DashboardDefinition(TypedDict):
    """A default range, optional variables, and placed panels."""

    default_range: RangeSpec
    variables: NotRequired[list[DashboardVariable]]
    panels: list[DashboardPanel]

class QueryAnalyticsDefinition(TypedDict):
    """A saved query definition."""

    kind: Literal["query"]
    spec: QueryDefinition

class ChartAnalyticsDefinition(TypedDict):
    """A saved chart definition."""

    kind: Literal["chart"]
    spec: ChartDefinition

class DashboardAnalyticsDefinition(TypedDict):
    """A saved dashboard definition."""

    kind: Literal["dashboard"]
    spec: DashboardDefinition

AnalyticsDefinition: TypeAlias = (
    QueryAnalyticsDefinition | ChartAnalyticsDefinition | DashboardAnalyticsDefinition
)
"""One asset's definition, keyed by ``kind``."""

class ServiceFamilyName(TypedDict):
    """One Service Card family."""

    name: str

class AnalyticsAssociation(TypedDict):
    """Every version of one Service Card family; grants definition access, never data."""

    service_family: ServiceFamilyName

class DeclaredChart(TypedDict):
    """One chart declared in one exact Service Card version."""

    card: CardRefWire
    chart: str

class CopyProvenance(TypedDict):
    """Copied from one exact revision of another asset."""

    copy: AssetRevisionRef

class DeclarationProvenance(TypedDict):
    """Copied from one chart a Service Card declares."""

    declaration: DeclaredChart

AssetProvenance: TypeAlias = CopyProvenance | DeclarationProvenance
"""Where an asset's definition came from."""

class AssetAccess(TypedDict):
    """What the caller may do with an asset's definition."""

    read: bool
    edit: bool
    manage: bool

class AnalyticsAssetSummary(TypedDict):
    """An asset's identity, ownership and the caller's access."""

    id: str
    kind: AnalyticsAssetKind
    revision: int
    title: str
    description: NotRequired[str]
    association: NotRequired[AnalyticsAssociation]
    provenance: NotRequired[AssetProvenance]
    created_by: str
    maintainer: str
    created_at: str
    updated_at: str
    archived_at: NotRequired[str]
    access: AssetAccess

class AnalyticsAssetList(TypedDict):
    """One page of the assets the caller may read, most recently saved first.

    A page examines at most 100 assets and returns the readable ones, so it
    may hold fewer, even none, while ``next_cursor`` is present.
    """

    assets: list[AnalyticsAssetSummary]
    next_cursor: NotRequired[str]

class AnalyticsAsset(TypedDict):
    """One asset at one immutable revision."""

    summary: AnalyticsAssetSummary
    revision: int
    title: str
    description: NotRequired[str]
    definition: AnalyticsDefinition
    revision_created_by: str
    revision_created_at: str

class CreateAnalyticsAssetRequest(TypedDict):
    """Save a new asset; ``association`` needs that Service family's Card write."""

    title: str
    description: NotRequired[str]
    definition: AnalyticsDefinition
    association: NotRequired[AnalyticsAssociation]
    provenance: NotRequired[AssetProvenance]
    place_on_family_dashboard: NotRequired[bool]

class UpdateAnalyticsAssetRequest(TypedDict):
    """Save a new revision; a stale ``base_revision`` is refused with the current one."""

    base_revision: int
    title: str
    description: NotRequired[str]
    definition: AnalyticsDefinition

class ServiceScope(TypedDict):
    """Run against the population of one exact Service release."""

    service_uid: str

class ExecutionSelections(TypedDict, total=False):
    """The caller's selections; each omitted one falls back to the definition."""

    range: RangeSpec
    environment: str
    service: str
    variables: dict[str, QueryParam]
    scope: ServiceScope

class AssetTarget(TypedDict):
    """Run one exact saved revision."""

    asset: AssetRevisionRef

class DefinitionTarget(TypedDict):
    """Run one unsaved definition."""

    definition: AnalyticsDefinition

class ExecuteAnalyticsRequest(TypedDict):
    """Run one saved or draft query or chart."""

    target: AssetTarget | DefinitionTarget
    selections: NotRequired[ExecutionSelections]
    family: NotRequired[bool]

class ExecuteDashboardRequest(TypedDict, total=False):
    """Run a dashboard at ``revision`` (current when omitted), optionally only ``panels``."""

    revision: int
    panels: list[str]
    selections: ExecutionSelections
    variable_text: dict[str, str]

class ExecuteDashboardDefinitionRequest(TypedDict):
    """Run unsaved dashboard definitions, and with ``family`` the Service's family dashboard.

    With ``family`` and no ``selections.scope``, every read is restricted to the
    ``selections.service`` name across all its versions.
    """

    definition: DashboardDefinition
    batches: NotRequired[list[DashboardDefinition]]
    selections: NotRequired[ExecutionSelections]
    family: NotRequired[bool]

ResolvedRange = TypedDict("ResolvedRange", {"from": str, "to": str})
"""The absolute RFC 3339 range an execution read."""

class ExactPopulation(TypedDict):
    """The exact Service release and its direct components a scoped execution read."""

    mode: Literal["exact"]
    service: CardRefWire
    service_uid: str
    component_uids: list[str]

class FamilyPopulation(TypedDict):
    """Every version recorded under one Service name a family execution read."""

    mode: Literal["family"]
    service_name: str

ResolvedPopulation = ExactPopulation | FamilyPopulation
"""The Service population an execution read."""

class AnalyticsHome(TypedDict):
    """The caller's personal Home: the selected dashboard, or ``None`` for the defaults."""

    dashboard: AnalyticsAsset | None

class ExecutedQuery(TypedDict):
    """The SQL and bound parameters an execution ran."""

    sql: str
    params: list[QueryParam]
    population: NotRequired[ResolvedPopulation]

class Problem(TypedDict):
    """A stable RFC 9457 problem."""

    type: str
    title: str
    status: int
    detail: str
    code: str
    details: Any
    remediation: str

class PopulatedOutcome(TypedDict):
    """The bounded result ``{columns, rows, terminal}``."""

    state: Literal["populated"]
    result: dict[str, Any]

class SchemaMismatchOutcome(TypedDict):
    """The result no longer fits the chart's columns."""

    state: Literal["schema_mismatch"]
    problems: list[str]

class DeniedOutcome(TypedDict):
    """The viewer lacks definition or data authority."""

    state: Literal["denied"]
    problem: Problem

class FailedOutcome(TypedDict):
    """The read failed or was refused as invalid."""

    state: Literal["failed"]
    problem: Problem

ExecutionOutcome: TypeAlias = (
    PopulatedOutcome | SchemaMismatchOutcome | DeniedOutcome | FailedOutcome
)
"""How one chart or panel execution ended, keyed by ``state``."""

class AnalyticsExecution(TypedDict):
    """One chart or query execution."""

    range: ResolvedRange
    bucket: str
    chart: NotRequired[ChartDefinition]
    executed: NotRequired[ExecutedQuery]
    outcome: ExecutionOutcome

class PanelExecution(TypedDict):
    """One dashboard panel's execution."""

    id: str
    title: NotRequired[str]
    chart: NotRequired[ChartDefinition]
    executed: NotRequired[ExecutedQuery]
    outcome: ExecutionOutcome

class DashboardExecution(TypedDict):
    """A dashboard's panel executions; ``dashboard`` is absent for an unsaved definition."""

    dashboard: NotRequired[AssetRevisionRef]
    asset: NotRequired[AnalyticsAsset]
    family: NotRequired[DashboardExecution]
    range: ResolvedRange
    bucket: str
    panels: list[PanelExecution]

class GrantAssetAccessRequest(TypedDict):
    """Grant an account or group access; ``include_dependencies`` also shares private references."""

    subject: BindingSubject
    level: AccessLevel
    include_dependencies: NotRequired[bool]

class CopyAnalyticsAssetRequest(TypedDict, total=False):
    """Copy one revision: the current one, under the source title, private, unless given."""

    revision: int
    title: str
    association: AnalyticsAssociation

class SetMaintainerRequest(TypedDict):
    """The new maintainer: a User or Service account of the tenant."""

    maintainer: str

class AssetRevisionSummary(TypedDict):
    """One revision without its definition."""

    revision: int
    title: str
    created_by: str
    created_at: str

class AssetRevisionList(TypedDict):
    """One page of at most 50 of an asset's revisions, newest first."""

    revisions: list[AssetRevisionSummary]
    next_cursor: NotRequired[str]

AssetReference = TypedDict(
    "AssetReference",
    {
        "from": AssetRevisionRef,
        "kind": AnalyticsAssetKind,
        "title": str,
        "pinned": AssetRevisionRef,
    },
)
"""One readable asset's current revision (``from``) and the revision of the requested asset it pins."""

class AssetReferenceList(TypedDict):
    """One page of at most 50 readable references, and how many references in assets the caller cannot read are hidden across every page."""

    references: list[AssetReference]
    hidden: int
    next_cursor: NotRequired[str]

class AssetAccessGrant(TypedDict):
    """One explicit grant: a role binding at the asset's scope."""

    binding_id: str
    subject: BindingSubject
    level: AccessLevel

class AssetAccessList(TypedDict):
    """Who may use one asset's definition, with one page of at most 100 grants, oldest first."""

    maintainer: str
    association: NotRequired[AnalyticsAssociation]
    grants: list[AssetAccessGrant]
    next_cursor: NotRequired[str]

class Analytics:
    """Saved analytics handle; every call blocks with the GIL released and raises ``WyrdError``."""

    def __init__(self, client: WyrdClient | None = None) -> None:
        """Build a handle that connects on first use.

        Args:
            client: the ``WyrdClient`` to act as. Omitted, the ambient client
                resolves from the environment and ``config.toml``.

        """
        ...

    def list(
        self,
        include_archived: bool = False,
        *,
        kind: AnalyticsAssetKind | None = None,
        service_family: str | None = None,
        service_uid: str | None = None,
        after: str | None = None,
    ) -> AnalyticsAssetList:
        """List one page of the assets the caller may read as ``{"assets": [...]}``.

        Args:
            include_archived: whether archived assets are listed too.
            kind: only assets of this kind.
            service_family: only assets associated with this Service family.
            service_uid: only assets associated with this exact Service
                release's family; a reader of just that release sees them.
            after: the previous page's ``next_cursor``; the first page when omitted.

        Raises:
            WyrdError: ``WYRD_SPEC_400_VALIDATION`` for a malformed filter or a
                ``service_uid`` outside ``service_family``;
                ``WYRD_REGISTRY_404_CARD_NOT_FOUND`` when ``service_uid`` names
                no Service the caller may read; the server's stable code otherwise.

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

    def revisions(self, id: str, *, after: str | None = None) -> AssetRevisionList:
        """List one page of an asset's revisions, newest first.

        Args:
            id: the asset id.
            after: the previous page's ``next_cursor``; the first page when absent.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read, ``WYRD_SPEC_400_VALIDATION`` for an ``after``
                no page of these revisions returned; the server's stable code otherwise.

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

    def copy(self, id: str, request: CopyAnalyticsAssetRequest) -> AnalyticsAsset:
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

    def references(self, id: str, *, after: str | None = None) -> AssetReferenceList:
        """List one page of readable references to an asset and how many are hidden.

        Args:
            id: the asset id.
            after: the previous page's ``next_cursor``; the first page when absent.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read, ``WYRD_SPEC_400_VALIDATION`` for an ``after``
                no page of these references returned; the server's stable code otherwise.

        """
        ...

    def access(self, id: str, *, after: str | None = None) -> AssetAccessList:
        """Show the maintainer, association and one page of explicit grants.

        Args:
            id: the asset id.
            after: the previous page's ``next_cursor``; the first page when absent.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read, ``WYRD_SPEC_400_VALIDATION`` for an ``after``
                no page returned; the server's stable code otherwise.

        """
        ...

    def grant(self, id: str, request: GrantAssetAccessRequest) -> AssetAccessList:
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

    def revoke(self, id: str, binding_id: str) -> AssetAccessList:
        """Revoke one explicit grant.

        Args:
            id: the asset id.
            binding_id: the grant binding id from ``access``.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def set_maintainer(self, id: str, request: SetMaintainerRequest) -> AnalyticsAssetSummary:
        """Reassign who maintains one asset.

        Args:
            id: the asset id.
            request: the request body, as the wire contract defines it.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def execute(self, request: ExecuteAnalyticsRequest) -> AnalyticsExecution:
        """Run one saved or draft query or chart as the caller.

        A refusal or failure is the returned ``outcome``.

        Args:
            request: the request body, as the wire contract defines it.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def execute_dashboard(self, id: str, request: ExecuteDashboardRequest) -> DashboardExecution:
        """Run one dashboard's visible panels as the caller, each with its own outcome.

        Args:
            id: the asset id.
            request: the request body, as the wire contract defines it.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read; the server's stable code otherwise.

        """
        ...

    def execute_dashboard_definition(
        self, request: ExecuteDashboardDefinitionRequest
    ) -> DashboardExecution:
        """Run one unsaved dashboard definition's panels as the caller; nothing is stored.

        Args:
            request: the request body, as the wire contract defines it.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_400_INVALID_DEFINITION`` for an invalid
                definition; the server's stable code otherwise.

        """
        ...

    def home(self) -> AnalyticsHome:
        """Read the caller's personal Home selection; never writes.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` when the selected
                dashboard no longer exists or is unreadable; the server's
                stable code otherwise.

        """
        ...

    def select_home(self, dashboard_id: str) -> None:
        """Select one readable, unassociated, unarchived dashboard as Home.

        Selecting the current dashboard again changes nothing.

        Args:
            dashboard_id: the dashboard asset id.

        Raises:
            WyrdError: ``WYRD_ANALYTICS_404_ASSET_NOT_FOUND`` for an asset the
                caller cannot read, ``WYRD_ANALYTICS_409_ASSET_ARCHIVED`` for
                an archived one; the server's stable code otherwise.

        """
        ...

    def reset_home(self) -> None:
        """Clear the caller's Home selection; no dashboard is deleted."""
        ...

__all__ = ["Analytics"]
