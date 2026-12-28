//! Saved analytics behavior for one verified caller.
//!
//! [`Analytics`] owns every rule that decides who may read, edit, share or
//! run a saved query, chart or dashboard. Definition access and data access
//! are separate: definition access comes from the asset's maintainer, its
//! explicit grants (role bindings at the asset's scope), tenant asset
//! management (`analytics:*` at tenant scope), or, for a Service-associated
//! asset, that Service family's Card authority. Execution never consults any
//! of those for data: it runs through the query service as the viewer, so
//! the viewer's own table grants, verification row visibility and, when
//! Service-scoped, the Oracle population restriction decide every row.
//!
//! Every decision is staged on the audit outbox with resource
//! `analytics/<id>`; SQL text and parameter values never enter audit.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use futures_util::{StreamExt as _, stream};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_runtime::{
    Action, CardPermissionScope, Permission, PermissionScope, PermissionSet, Resource,
};
use wyrd_spec::analytics::{
    AccessLevel, AnalyticsAsset, AnalyticsAssetKind, AnalyticsAssetList, AnalyticsAssetQuery,
    AnalyticsAssetSummary, AnalyticsAssociation, AnalyticsDefinition, AnalyticsExecution,
    AnalyticsHome, AssetAccess, AssetAccessGrant, AssetAccessList, AssetProvenance, AssetReference,
    AssetReferenceList, AssetRevisionList, AssetRevisionRef, AssetRevisionSummary, BindingContext,
    COLLECTION_PAGE_SIZE, ChartDefinition, ChartQuery, CopyAnalyticsAssetRequest,
    CreateAnalyticsAssetRequest, DashboardDefinition, DashboardExecution, DashboardPanel,
    DashboardPreset, DeclaredChart, DefinitionError, ExecuteAnalyticsRequest,
    ExecuteDashboardDefinitionRequest, ExecuteDashboardRequest, ExecutedQuery, ExecutionOutcome,
    ExecutionSelections, ExecutionTarget, GrantAssetAccessRequest, LIST_PAGE_SIZE,
    ListAnalyticsAssetsQuery, MAX_CONCURRENT_PANEL_READS, MAX_DASHBOARD_PANELS,
    MAX_EXECUTION_DEFINITIONS, MAX_RESULT_ROWS, PanelChart, PanelExecution, PanelLayout,
    ParameterBinding, QueryDefinition, RangeSpec, ResolvedPopulation, ResolvedRange,
    SelectAnalyticsHomeRequest, SetMaintainerRequest, TimeseriesMark, UpdateAnalyticsAssetRequest,
    Visualization, validate_text,
};
use wyrd_spec::auth::{BindingSubject, PrincipalId, PrincipalKindTag};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{AnalyticsAssetId, CardName, CardUid, RoleBindingId};
use wyrd_spec::reference::{CardRef, Ref};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::{AuditOutcome, QueryParam};
use wyrd_sql::TenantConn;
use wyrd_sql::queries::analytics::{
    AnalyticsAssetRow, AnalyticsPinRow, AnalyticsRevisionRow, AssetListFilter, NewAsset,
    NewRevision, ReadableReferrers, Visible, analytics_asset_at, analytics_asset_query,
    analytics_hidden_references, analytics_pins, analytics_references, analytics_revisions,
    append_revision, archive_analytics_asset, home_selection, insert_asset,
    latest_family_dashboard, list_analytics_assets, reset_home, select_home,
    set_analytics_maintainer,
};
use wyrd_sql::queries::auth::{
    ScopeBindingRow, SubjectColumns, advance_authorization_revision, delete_scope_binding,
    insert_role_bindings, list_scope_bindings, role_by_name, subject_scopes,
};
use wyrd_sql::queries::cards::get_card_by_uid;

use crate::query::collect::{BoundedQuery, DEFAULT_MAX_BYTES, QueryArguments};
use crate::query::executions::{ExecutionSelection, NAMED_OPERATIONS_PREDICATE};
use crate::state::AnalyticsState;
use wyrd_server_auth::Caller;
use wyrd_server_auth::audit;
use wyrd_server_auth::principals::{binding_view, subject_columns};
use wyrd_server_auth::principals::{require_assignable, tenant_conn};
use wyrd_server_http::error::{WyrdErrorResponse, internal_failure};

/// Deadline of one chart or panel read.
const READ_DEADLINE_MS: u32 = 30_000;

/// Range of an execution that names none and has no dashboard default.
const DEFAULT_RANGE: &str = "1h";

/// Default range of a family dashboard created to place its first chart,
/// the range a Service Charts tab reads.
const FAMILY_DASHBOARD_RANGE: &str = "24h";

/// The collection a revision cursor continues.
const REVISIONS_CURSOR: &str = "revisions";

/// The collection a reference cursor continues.
const REFERENCES_CURSOR: &str = "references";

/// Rows one collection page reads: one past the page, to know whether
/// another follows.
///
/// # Errors
/// Never in practice: the page size fits `i64`.
fn page_read() -> Result<i64, WyrdErrorResponse> {
    i64::try_from(COLLECTION_PAGE_SIZE + 1).map_err(internal)
}

/// The built-in roles whose bindings at an asset's scope are its grants.
const ANALYTICS_ROLES: [&str; 3] = [
    AccessLevel::Read.role(),
    AccessLevel::Edit.role(),
    AccessLevel::Manage.role(),
];

/// Map a store or projection failure onto the stable internal error.
fn internal(error: impl std::fmt::Display) -> WyrdErrorResponse {
    WyrdErrorResponse::from(internal_failure("saved analytics failed", &error))
}

/// The non-enumerating refusal of an asset the caller cannot read.
fn not_found(id: Uuid) -> WyrdErrorResponse {
    WyrdErrorResponse::from(WyrdError::AnalyticsAssetNotFound {
        message: format!("analytics asset {id} not found"),
        details: json!({ "id": id }),
    })
}

/// A readable asset the caller may not change this way.
fn denied(required: &Permission, id: Uuid) -> WyrdErrorResponse {
    WyrdErrorResponse::from(WyrdError::PermissionDeniedRbac {
        message: format!("{required} required on analytics asset {id}"),
        details: json!({ "required": required.to_string(), "id": id }),
    })
}

/// One revision number as stored.
///
/// # Errors
/// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` for a number no row can hold.
fn stored(revision: u32) -> Result<i32, WyrdErrorResponse> {
    i32::try_from(revision).map_err(|_| not_found(Uuid::nil()))
}

/// One stored revision number on the wire.
///
/// # Errors
/// An internal error for a negative stored number.
fn wire(revision: i32) -> Result<u32, WyrdErrorResponse> {
    u32::try_from(revision).map_err(internal)
}

/// Permission on one asset's scope.
///
/// # Errors
/// An internal error when `id` is not an asset id.
fn on_asset(action: Action, id: Uuid) -> Result<Permission, WyrdErrorResponse> {
    Ok(Permission {
        resource: Resource::Analytics,
        action,
        scope: asset_scope(id)?,
    })
}

/// One asset's permission scope.
///
/// # Errors
/// An internal error when `id` is not an asset id.
fn asset_scope(id: Uuid) -> Result<PermissionScope, WyrdErrorResponse> {
    Ok(PermissionScope::Analytics(
        AnalyticsAssetId::new(id).map_err(internal)?,
    ))
}

/// Card permission on one Service family or exact version.
fn on_card(action: Action, scope: CardPermissionScope) -> Permission {
    Permission {
        resource: Resource::Cards,
        action,
        scope: PermissionScope::Card(scope),
    }
}

/// The Service family scope of an association.
fn family(association: &AnalyticsAssociation) -> CardPermissionScope {
    let AnalyticsAssociation::ServiceFamily { name } = association;
    CardPermissionScope::family(CardKind::Service, name.clone())
}

/// The owned bindings of [`ReadableReferrers`] for one caller.
struct Referrers {
    /// The caller, as maintainer.
    maintainer: Uuid,
    /// Tenant-wide analytics authority.
    every_asset: bool,
    /// Assets an asset grant admits.
    assets: Vec<Uuid>,
    /// Tenant-wide Card authority over every Service family.
    every_family: bool,
    /// Service families a full-family Card grant admits.
    families: Vec<String>,
}

impl Referrers {
    /// Borrow as the reference reads' bindings.
    fn bind(&self) -> ReadableReferrers<'_> {
        ReadableReferrers {
            maintainer: self.maintainer,
            every_asset: self.every_asset,
            assets: &self.assets,
            every_family: self.every_family,
            families: &self.families,
        }
    }
}

/// One loaded asset with the caller's decided access.
struct Loaded {
    /// The stored asset.
    row: AnalyticsAssetRow,
    /// Decoded association.
    association: Option<AnalyticsAssociation>,
    /// The caller's access.
    access: AssetAccess,
}

/// One readable pinned asset and its pinned revision, `None` when the asset
/// has no such revision.
struct Pinned {
    /// The asset with the caller's access.
    loaded: Loaded,
    /// The pinned revision.
    revision: Option<AnalyticsRevisionRow>,
}

/// Each distinct pin read in one batch: the readable pin, or the read
/// refusal already recorded for it.
type Pins = HashMap<AssetRevisionRef, Result<Pinned, WyrdError>>;

/// Each saved chart a dashboard's panels pin, with its title, or why it cannot
/// be drawn.
type SavedCharts = HashMap<AssetRevisionRef, Result<(ChartDefinition, String), WyrdError>>;

/// The chart `panel` draws and its title, taken from `charts` when saved.
///
/// # Errors
/// The refusal recorded for its saved chart, or an internal error when that
/// chart was not read.
fn chart_of(
    panel: &DashboardPanel,
    charts: &SavedCharts,
) -> Result<(ChartDefinition, Option<String>), WyrdError> {
    match &panel.chart {
        PanelChart::Inline(chart) => Ok((chart.clone(), panel.title.clone())),
        PanelChart::Saved(reference) => charts
            .get(reference)
            .cloned()
            .unwrap_or_else(|| Err(internal("a panel's saved chart was not read").0))
            .map(|(definition, title)| (definition, panel.title.clone().or(Some(title)))),
    }
}

/// One chart or query read, before execution.
#[derive(Clone)]
struct PreparedRead {
    /// Chart drawn, if any.
    chart: Option<ChartDefinition>,
    /// Query run.
    executed: ExecutedQuery,
}

/// One dashboard definition run inside a combined execution.
struct Group<'d> {
    /// The definition.
    dashboard: &'d DashboardDefinition,
    /// Only these visible panels; every panel when `None`.
    visible: Option<&'d [String]>,
    /// Selected variables, validated against `dashboard`'s declarations.
    variables: BTreeMap<String, QueryParam>,
    /// Range every panel binds and is bounded to.
    range: ResolvedRange,
}

impl<'d> Group<'d> {
    /// The panels this group runs, in placement order.
    fn shown(&self) -> impl Iterator<Item = &'d DashboardPanel> + use<'d> {
        let visible = self.visible;
        self.dashboard
            .panels
            .iter()
            .filter(move |panel| visible.is_none_or(|ids| ids.contains(&panel.id)))
    }
}

/// One panel, prepared or refused, with its title.
type PreparedPanel = (
    String,
    Option<String>,
    Result<(PreparedRead, usize), WyrdError>,
);

/// The association a stored family name denotes.
///
/// # Errors
/// An internal error for a stored name outside the Card name contract.
fn association_of(
    row: &AnalyticsAssetRow,
) -> Result<Option<AnalyticsAssociation>, WyrdErrorResponse> {
    row.service_family
        .as_deref()
        .map(|name| CardName::new(name).map(|name| AnalyticsAssociation::ServiceFamily { name }))
        .transpose()
        .map_err(internal)
}

/// The list cursor naming the row a page ended on.
fn cursor_of(row: &AnalyticsAssetRow) -> String {
    format!("{}_{}", row.updated_at.timestamp_micros(), row.id)
}

/// The `(updated_at, id)` a list cursor names.
///
/// # Errors
/// `WYRD_SPEC_400_VALIDATION` for a cursor no page returned.
fn parse_cursor(cursor: &str) -> Result<(chrono::DateTime<chrono::Utc>, Uuid), WyrdErrorResponse> {
    cursor
        .split_once('_')
        .and_then(|(micros, id)| {
            Some((
                chrono::DateTime::from_timestamp_micros(micros.parse().ok()?)?,
                Uuid::parse_str(id).ok()?,
            ))
        })
        .ok_or_else(|| {
            WyrdErrorResponse::from(WyrdError::Validation {
                message: "after is not a next_cursor this list returned".to_owned(),
                details: json!({ "field": "after" }),
            })
        })
}

/// The definition-structure refusal for a pin of the wrong kind or a missing
/// revision.
fn not_a(kind: AnalyticsAssetKind, id: Uuid, revision: i32) -> WyrdErrorResponse {
    WyrdErrorResponse::from(WyrdError::AnalyticsInvalidDefinition {
        message: format!(
            "reference {id} revision {revision} is not a {} revision",
            kind.as_str()
        ),
        details: json!({ "field": "references", "id": id, "revision": revision }),
    })
}

/// A dashboard's definition with one more panel placing `chart` below every
/// existing panel, as the editor places it.
fn with_panel(dashboard: &DashboardDefinition, chart: AssetRevisionRef) -> DashboardDefinition {
    let taken: BTreeSet<&str> = dashboard
        .panels
        .iter()
        .map(|panel| panel.id.as_str())
        .collect();
    // `len` ids are taken, so one of the next `len + 1` names is free.
    let count = dashboard.panels.len();
    let id = (count + 1..=2 * count + 1)
        .map(|n| format!("panel-{n}"))
        .find(|id| !taken.contains(id.as_str()))
        .unwrap_or_default();
    let bottom = dashboard
        .panels
        .iter()
        .map(|panel| panel.layout.y + panel.layout.h)
        .max()
        .unwrap_or(0);
    let mut placed = dashboard.clone();
    placed.panels.push(DashboardPanel {
        id,
        title: None,
        layout: PanelLayout {
            x: 0,
            y: bottom,
            w: 6,
            h: 6,
        },
        chart: PanelChart::Saved(chart),
    });
    placed
}

/// Saved analytics for one verified caller.
pub struct Analytics<'a> {
    /// Server state.
    state: &'a AnalyticsState,
    /// The verified caller every decision is made for.
    caller: &'a Caller,
}

impl<'a> Analytics<'a> {
    /// Bind saved analytics to one caller.
    pub const fn new(state: &'a AnalyticsState, caller: &'a Caller) -> Self {
        Self { state, caller }
    }

    /// Whether the store publishes the lifecycle of every execution, whose
    /// results then hold winners alone.
    fn lifecycles(&self) -> bool {
        self.state.postgres.wyrd().selects_progress()
    }

    /// True when the caller's current authority covers `permission`.
    fn holds(&self, permission: &Permission) -> bool {
        self.state
            .auth
            .permission_check
            .check(&self.caller.principal, permission)
            .into_result()
            .is_ok()
    }

    /// Stage one decision on the audit outbox.
    fn record(&self, operation: &str, resource: &str, permission: &str, allowed: bool) {
        let outcome = if allowed {
            AuditOutcome::Allowed
        } else {
            AuditOutcome::Denied
        };
        self.state.bifrost.scribe_outbox().stage(
            self.caller.data_tenant_id,
            audit::audit_event(self.caller, operation, resource, permission, outcome),
        );
    }

    /// The caller's principal as stored.
    fn me(&self) -> Uuid {
        self.caller.principal.id.as_uuid()
    }

    /// Decide the caller's access to one stored asset.
    ///
    /// `version` is the exact Service version the asset is being viewed in;
    /// it lets an exact-version reader read an asset associated with that
    /// version's family without widening to other versions.
    ///
    /// # Errors
    /// The Service version refusal and an internal error.
    fn access(
        &self,
        id: Uuid,
        maintainer: Uuid,
        association: Option<&AnalyticsAssociation>,
        version: Option<&CardPermissionScope>,
    ) -> Result<AssetAccess, WyrdErrorResponse> {
        let grant = |action| on_asset(action, id).map(|required| self.holds(&required));
        let maintainer = maintainer == self.me();
        let (family_read, family_write) =
            association.map(family).map_or((false, false), |family| {
                let viewing = version.filter(|version| family.covers(version));
                (
                    self.holds(&on_card(Action::Read, family.clone()))
                        || viewing.is_some_and(|version| {
                            self.holds(&on_card(Action::Read, version.clone()))
                        }),
                    self.holds(&on_card(Action::Write, family)),
                )
            });
        let manage = (maintainer && association.is_none()) || grant(Action::ManageAccess)?;
        let edit = if association.is_some() {
            family_write || grant(Action::Write)?
        } else {
            maintainer || grant(Action::Write)?
        };
        Ok(AssetAccess {
            read: maintainer || family_read || edit || manage || grant(Action::Read)?,
            edit: edit || (manage && association.is_none()),
            manage,
        })
    }

    /// Decide the caller's read of one stored asset, or of an absent one,
    /// recording the decision.
    ///
    /// # Errors
    /// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` when it does not exist or is
    /// unreadable, and an internal error.
    fn admit(
        &self,
        id: Uuid,
        row: Option<AnalyticsAssetRow>,
        operation: &str,
        version: Option<&CardPermissionScope>,
    ) -> Result<Loaded, WyrdErrorResponse> {
        let resource = format!("analytics/{id}");
        let required = on_asset(Action::Read, id)?.to_string();
        let Some(row) = row else {
            self.record(operation, &resource, &required, false);
            return Err(not_found(id));
        };
        let association = association_of(&row)?;
        let access = self.access(row.id, row.maintainer, association.as_ref(), version)?;
        self.record(operation, &resource, &required, access.read);
        if !access.read {
            return Err(not_found(id));
        }
        Ok(Loaded {
            row,
            association,
            access,
        })
    }

    /// Load one asset the caller may read with its revision `revision`, the
    /// current one when `None`, in one statement, recording the read
    /// decision.
    ///
    /// # Errors
    /// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` when it does not exist, is
    /// unreadable or has no such revision, and an internal error.
    async fn load_at(
        &self,
        conn: &mut TenantConn<'_>,
        id: Uuid,
        revision: Option<u32>,
        operation: &str,
        version: Option<&CardPermissionScope>,
    ) -> Result<(Loaded, AnalyticsRevisionRow), WyrdErrorResponse> {
        let number = revision.map(stored).transpose()?;
        let row = analytics_asset_at(conn, id, number)
            .await
            .map_err(internal)?;
        let pinned = row.as_ref().and_then(AnalyticsPinRow::pinned);
        let loaded = self.admit(id, row.map(|row| row.asset), operation, version)?;
        Ok((loaded, pinned.ok_or_else(|| not_found(id))?))
    }

    /// Load one asset the caller may read, recording the read decision.
    ///
    /// # Errors
    /// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` when it does not exist or is
    /// unreadable, and an internal error when the read fails.
    async fn load(
        &self,
        conn: &mut TenantConn<'_>,
        id: Uuid,
        operation: &str,
        version: Option<&CardPermissionScope>,
    ) -> Result<Loaded, WyrdErrorResponse> {
        Ok(self.load_at(conn, id, None, operation, version).await?.0)
    }

    /// Read every distinct pin in one statement, deciding and recording the
    /// caller's read of each.
    ///
    /// # Errors
    /// An internal error when the read fails or a stored row is corrupt.
    async fn pins(
        &self,
        conn: &mut TenantConn<'_>,
        wanted: &BTreeSet<AssetRevisionRef>,
        operation: &str,
        version: Option<&CardPermissionScope>,
    ) -> Result<Pins, WyrdErrorResponse> {
        let keys = wanted
            .iter()
            .map(|pin| Ok((pin.id.as_uuid(), stored(pin.revision)?)))
            .collect::<Result<Vec<_>, WyrdErrorResponse>>()?;
        let mut rows: HashMap<(Uuid, i32), AnalyticsPinRow> = analytics_pins(conn, &keys)
            .await
            .map_err(internal)?
            .into_iter()
            .map(|row| ((row.asset.id, row.requested_revision), row))
            .collect();
        wanted
            .iter()
            .zip(keys)
            .map(|(pin, key)| {
                let row = rows.remove(&key);
                let revision = row.as_ref().and_then(AnalyticsPinRow::pinned);
                let admitted = self.admit(key.0, row.map(|row| row.asset), operation, version);
                Ok((
                    *pin,
                    match admitted {
                        Ok(loaded) => Ok(Pinned { loaded, revision }),
                        Err(refused) => Err(refused.0),
                    },
                ))
            })
            .collect()
    }

    /// Require one more level on a loaded asset, recording the decision.
    ///
    /// # Errors
    /// `WYRD_PERMISSION_403_DENIED_RBAC` when the caller lacks the level.
    fn require(
        &self,
        loaded: &Loaded,
        action: Action,
        operation: &str,
    ) -> Result<(), WyrdErrorResponse> {
        let id = loaded.row.id;
        let required = on_asset(action.clone(), id)?;
        let held = match action {
            Action::Write => loaded.access.edit,
            Action::ManageAccess => loaded.access.manage,
            _ => loaded.access.read,
        };
        self.record(
            operation,
            &format!("analytics/{id}"),
            &required.to_string(),
            held,
        );
        if held {
            Ok(())
        } else {
            Err(denied(&required, id))
        }
    }

    /// Project one loaded asset onto its summary.
    ///
    /// # Errors
    /// An internal error for a stored value outside the wire contract.
    fn summary(&self, loaded: &Loaded) -> Result<AnalyticsAssetSummary, WyrdErrorResponse> {
        let row = &loaded.row;
        Ok(AnalyticsAssetSummary {
            id: AnalyticsAssetId::new(row.id).map_err(internal)?,
            kind: kind_of(&row.kind)?,
            revision: wire(row.current_revision)?,
            title: row.title.clone(),
            description: row.description.clone(),
            association: loaded.association.clone(),
            provenance: row
                .provenance
                .clone()
                .map(serde_json::from_value)
                .transpose()
                .map_err(internal)?,
            created_by: PrincipalId::new(row.created_by),
            maintainer: PrincipalId::new(row.maintainer),
            created_at: row.created_at,
            updated_at: row.updated_at,
            archived_at: row.archived_at,
            access: loaded.access,
        })
    }

    /// Project one loaded asset and one of its revisions.
    ///
    /// # Errors
    /// An internal error for a stored value outside the wire contract.
    fn asset(
        &self,
        loaded: &Loaded,
        revision: AnalyticsRevisionRow,
    ) -> Result<AnalyticsAsset, WyrdErrorResponse> {
        Ok(AnalyticsAsset {
            summary: self.summary(loaded)?,
            revision: wire(revision.revision)?,
            title: revision.title,
            description: revision.description,
            definition: serde_json::from_value(revision.definition).map_err(internal)?,
            revision_created_by: PrincipalId::new(revision.created_by),
            revision_created_at: revision.created_at,
        })
    }

    /// Refuse an association the caller cannot edit, recording the decision.
    ///
    /// # Errors
    /// `WYRD_PERMISSION_403_DENIED_RBAC` when the caller cannot edit the
    /// family.
    fn require_family_write(
        &self,
        association: &AnalyticsAssociation,
        operation: &str,
    ) -> Result<(), WyrdErrorResponse> {
        let required = on_card(Action::Write, family(association));
        let held = self.holds(&required);
        self.record(operation, "analytics", &required.to_string(), held);
        if held {
            Ok(())
        } else {
            Err(WyrdErrorResponse::from(WyrdError::PermissionDeniedRbac {
                message: format!(
                    "{required} required to associate an asset with the Service family"
                ),
                details: json!({ "required": required.to_string() }),
            }))
        }
    }

    /// Validate a definition's references: each names an existing revision
    /// of the right kind the caller may read, is not newly placed while
    /// archived, and for an associated asset follows the same association.
    ///
    /// Every distinct pin is read in one statement however many panels place
    /// it. `kept` counts the placements of each archived revision the base
    /// revision already holds; an update may keep that many, a create or
    /// copy passes it empty. Returns the distinct pins to record and the
    /// pins read, for the population check to reuse.
    ///
    /// # Errors
    /// `WYRD_ANALYTICS_409_ASSET_ARCHIVED` for an archived revision placed
    /// beyond `kept`, the definition refusal for a missing or wrong-kind
    /// revision or a crossed association, the read refusal, and an internal
    /// error.
    async fn check_references(
        &self,
        conn: &mut TenantConn<'_>,
        definition: &AnalyticsDefinition,
        association: Option<&AnalyticsAssociation>,
        mut kept: BTreeMap<(Uuid, i32), usize>,
    ) -> Result<(Vec<(Uuid, i32)>, Pins), WyrdErrorResponse> {
        let placements = definition.references();
        let wanted = placements.iter().map(|(pin, _)| *pin).collect();
        let pins = self
            .pins(conn, &wanted, "analytics.asset.reference", None)
            .await?;
        let mut distinct = BTreeSet::new();
        for (reference, kind) in &placements {
            let id = reference.id.as_uuid();
            let revision = stored(reference.revision)?;
            let target = match &pins[reference] {
                Ok(target) => target,
                Err(refused) => return Err(WyrdErrorResponse::from(refused.clone())),
            };
            if kind_of(&target.loaded.row.kind)? != *kind || target.revision.is_none() {
                return Err(not_a(*kind, id, revision));
            }
            // Each existing placement of an archived pin is retained once; a further one is new.
            let retained = kept
                .get_mut(&(id, revision))
                .filter(|count| **count > 0)
                .map(|count| *count -= 1)
                .is_some();
            if target.loaded.row.archived_at.is_some() && !retained {
                return Err(WyrdErrorResponse::from(WyrdError::AnalyticsAssetArchived {
                    message: format!("analytics asset {id} is archived"),
                    details: json!({ "id": id }),
                }));
            }
            if association.is_some() && target.loaded.association.as_ref() != association {
                return Err(WyrdErrorResponse::from(WyrdError::AnalyticsPrivateDependency {
                    message: "a Service-associated asset can reference only assets of the same Service family".to_owned(),
                    details: json!({ "dependencies": [id] }),
                }));
            }
            distinct.insert((id, revision));
        }
        Ok((distinct.into_iter().collect(), pins))
    }

    /// Refuse a Service-associated definition whose query reads a source the
    /// Service population cannot restrict.
    ///
    /// Each distinct inline query, and a chart's pinned saved query read by
    /// [`Self::check_references`], is planned once as an `EXPLAIN` under a
    /// Service population, as the caller and without reading any row. Only
    /// the population refusal blocks the save: a query the caller cannot
    /// plan for another reason (unbound variable, missing table authority)
    /// is still saved structurally, and its Service-scoped execution refuses
    /// an unrestrictable scan in the same planner.
    ///
    /// # Errors
    /// `WYRD_VALA_400_QUERY_POPULATION_UNSUPPORTED` for a scan with no
    /// population column, and an internal error.
    async fn check_population_support(
        &self,
        definition: &AnalyticsDefinition,
        association: Option<&AnalyticsAssociation>,
        pins: &Pins,
    ) -> Result<(), WyrdErrorResponse> {
        let Some(AnalyticsAssociation::ServiceFamily { name }) = association else {
            return Ok(());
        };
        let queries = match definition {
            AnalyticsDefinition::Query(query) => vec![query.clone()],
            AnalyticsDefinition::Chart(chart) => vec![Self::chart_query(chart, pins)?],
            // Saved panels pin charts of the same family, each checked when saved.
            AnalyticsDefinition::Dashboard(dashboard) => dashboard
                .panels
                .iter()
                .filter_map(|panel| match &panel.chart {
                    PanelChart::Inline(ChartDefinition {
                        query: ChartQuery::Inline(query),
                        ..
                    }) => Some(query.clone()),
                    _ => None,
                })
                .collect(),
        };
        // A family asset runs under its family's name population.
        let population = ResolvedPopulation::Family {
            service_name: name.as_str().to_owned(),
        };
        let range = RangeSpec::Relative {
            last: DEFAULT_RANGE.to_owned(),
        }
        .resolve(chrono::Utc::now())
        .map_err(WyrdError::from)?;
        let variables = BTreeMap::new();
        let context = BindingContext {
            range,
            environment: None,
            service: Some(name.as_str()),
            variables: &variables,
            defaults: BTreeMap::new(),
        };
        let mut planned = BTreeSet::new();
        for query in queries {
            let Ok(params) = query.bind(&context) else {
                continue;
            };
            let explained = ExecutedQuery {
                sql: format!("EXPLAIN {}", query.sql),
                params,
                population: Some(population.clone()),
            };
            if !planned.insert(serde_json::to_string(&explained).map_err(internal)?) {
                continue;
            }
            let outcome = Self::run(
                self.state.clone(),
                self.caller.clone(),
                explained,
                CancellationToken::new(),
            )
            .await;
            if let ExecutionOutcome::Failed { problem } = &outcome
                && problem.code == "WYRD_VALA_400_QUERY_POPULATION_UNSUPPORTED"
            {
                return Err(WyrdErrorResponse::from(WyrdError::from(
                    wyrd_spec::vala::error::BifrostError::QueryPopulationUnsupported,
                )));
            }
        }
        Ok(())
    }

    /// The assets the caller may possibly read, as list predicates: `None`
    /// when tenant-wide authority reads every asset. A superset: each row is
    /// still decided by [`Self::access`].
    fn visible(
        &self,
        viewed: Option<&CardPermissionScope>,
    ) -> Option<(Vec<Uuid>, Option<Vec<String>>)> {
        let all = |action: Action| Permission {
            resource: Resource::Analytics,
            action,
            scope: PermissionScope::All,
        };
        if [Action::Read, Action::Write, Action::ManageAccess]
            .into_iter()
            .any(|action| self.holds(&all(action)))
        {
            return None;
        }
        let authority = &self.caller.principal.effective_permissions;
        let flat = authority.flatten().ok()?;
        let granted = flat
            .iter()
            .filter(|granted| granted.resource.covers(&Resource::Analytics))
            .filter_map(|granted| match &granted.scope {
                PermissionScope::Analytics(id) => Some(id.as_uuid()),
                _ => None,
            })
            .collect();
        let mut families = Vec::new();
        for action in [Action::Read, Action::Write] {
            let Some(scopes) = authority.card_objects(&Resource::Cards, &action) else {
                return Some((granted, None));
            };
            families.extend(
                scopes
                    .iter()
                    .filter(|scope| *scope.kind() == CardKind::Service)
                    .map(|scope| scope.name().as_str().to_owned()),
            );
        }
        families.extend(viewed.map(|viewed| viewed.name().as_str().to_owned()));
        families.sort();
        families.dedup();
        Some((granted, Some(families)))
    }

    /// The referencing assets the caller may read: exactly the assets
    /// [`Self::access`] admits with no viewed version, as the bindings of
    /// the reference reads.
    ///
    /// Candidate asset ids and Service families are those any grant or
    /// ceiling names; each is kept only when [`Self::holds`] admits it, so
    /// every ceiling applies. An exact-version Card grant covers no family,
    /// so it admits nothing here.
    fn readable_referrers(&self) -> Referrers {
        let all = |resource: Resource, action: &Action| Permission {
            resource,
            action: action.clone(),
            scope: PermissionScope::All,
        };
        let asset_actions = [Action::Read, Action::Write, Action::ManageAccess];
        let card_actions = [Action::Read, Action::Write];
        let authority = &self.caller.principal.effective_permissions;
        let named = || {
            std::iter::once(authority.grants())
                .chain(authority.ceilings().iter().map(|ceiling| &**ceiling))
                .flat_map(PermissionSet::iter)
        };
        let assets: BTreeSet<AnalyticsAssetId> = named()
            .filter_map(|granted| match &granted.scope {
                PermissionScope::Analytics(id) => Some(*id),
                _ => None,
            })
            .collect();
        let families: BTreeSet<CardName> = named()
            .filter_map(|granted| match &granted.scope {
                PermissionScope::Card(scope @ CardPermissionScope::Family { .. })
                    if *scope.kind() == CardKind::Service =>
                {
                    Some(scope.name().clone())
                }
                _ => None,
            })
            .collect();
        Referrers {
            maintainer: self.me(),
            every_asset: asset_actions
                .iter()
                .any(|action| self.holds(&all(Resource::Analytics, action))),
            assets: assets
                .into_iter()
                .filter(|id| {
                    asset_actions.iter().any(|action| {
                        self.holds(&Permission {
                            resource: Resource::Analytics,
                            action: action.clone(),
                            scope: PermissionScope::Analytics(*id),
                        })
                    })
                })
                .map(|id| id.as_uuid())
                .collect(),
            every_family: card_actions
                .iter()
                .any(|action| self.holds(&all(Resource::Cards, action))),
            families: families
                .into_iter()
                .filter(|name| {
                    let family = CardPermissionScope::family(CardKind::Service, name.clone());
                    card_actions
                        .iter()
                        .any(|action| self.holds(&on_card(action.clone(), family.clone())))
                })
                .map(|name| name.as_str().to_owned())
                .collect(),
        }
    }

    /// List one page of assets the caller may read.
    ///
    /// The caller's possible reads are predicates of the one listing
    /// statement, so a page walks only candidate rows, in index order, from
    /// the cursor on.
    ///
    /// # Errors
    /// `WYRD_SPEC_400_VALIDATION` for a foreign cursor, the Service refusal,
    /// and an internal error when the read fails.
    pub async fn list(
        &self,
        query: &ListAnalyticsAssetsQuery,
    ) -> Result<AnalyticsAssetList, WyrdErrorResponse> {
        let after = query.after.as_deref().map(parse_cursor).transpose()?;
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let viewed = match &query.service_uid {
            Some(uid) => {
                let (_, service) = self.service(&mut conn, uid, "analytics.asset.list").await?;
                if query
                    .service_family
                    .as_ref()
                    .is_some_and(|family| *family != service.name)
                {
                    return Err(WyrdErrorResponse::from(WyrdError::Validation {
                        message: "service_uid names another Service family than service_family"
                            .to_owned(),
                        details: json!({ "field": "service_uid" }),
                    }));
                }
                Some(CardPermissionScope::exact(&service, uid.clone()))
            }
            None => None,
        };
        let family = viewed
            .as_ref()
            .map(CardPermissionScope::name)
            .or(query.service_family.as_ref());
        let visible = self.visible(viewed.as_ref());
        let mut rows = list_analytics_assets(
            &mut conn,
            AssetListFilter {
                kind: query.kind.map(AnalyticsAssetKind::as_str),
                service_family: family.map(CardName::as_str),
                include_archived: query.include_archived,
                after,
                visible: visible.as_ref().map(|(granted, families)| Visible {
                    maintainer: self.me(),
                    granted,
                    families: families.as_deref(),
                }),
                limit: i64::try_from(LIST_PAGE_SIZE + 1).map_err(internal)?,
            },
        )
        .await
        .map_err(internal)?;
        conn.commit().await.map_err(internal)?;
        let next_cursor = (rows.len() > LIST_PAGE_SIZE).then(|| {
            rows.truncate(LIST_PAGE_SIZE);
            rows.last().map(cursor_of)
        });
        let mut assets = Vec::new();
        for row in rows {
            let association = association_of(&row)?;
            let access = self.access(
                row.id,
                row.maintainer,
                association.as_ref(),
                viewed.as_ref(),
            )?;
            if access.read {
                assets.push(self.summary(&Loaded {
                    row,
                    association,
                    access,
                })?);
            }
        }
        self.record("analytics.asset.list", "analytics", "analytics:read", true);
        Ok(AnalyticsAssetList {
            assets,
            next_cursor: next_cursor.flatten(),
        })
    }

    /// Create one asset at revision 1, private to its creator unless
    /// associated with a Service family.
    ///
    /// With `place_on_family_dashboard`, the new chart is also placed on its
    /// family's most recently saved dashboard, or on a new family dashboard,
    /// in the same transaction, so both are saved or neither is.
    ///
    /// # Errors
    /// The definition, reference and authorization refusals, a stale family
    /// dashboard, and an internal error.
    pub async fn create(
        &self,
        request: CreateAnalyticsAssetRequest,
    ) -> Result<AnalyticsAsset, WyrdErrorResponse> {
        self.state.authorize(
            self.caller,
            &Permission::bifrost_query_read(),
            "analytics.asset.create",
            "analytics",
        )?;
        validate_text(&request.title, request.description.as_deref()).map_err(WyrdError::from)?;
        request.definition.validate().map_err(WyrdError::from)?;
        if let Some(association) = &request.association {
            self.require_family_write(association, "analytics.asset.create")?;
        }
        let placed_on = if request.place_on_family_dashboard {
            match (&request.association, &request.definition) {
                (Some(association), AnalyticsDefinition::Chart(_)) => Some(association),
                _ => {
                    return Err(WyrdErrorResponse::from(WyrdError::Validation {
                        message:
                            "only a Service-associated chart is placed on its family dashboard"
                                .to_owned(),
                        details: json!({ "field": "place_on_family_dashboard" }),
                    }));
                }
            }
        } else {
            None
        };
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        if let Some(AssetProvenance::Declaration { card, chart }) = &request.provenance {
            self.check_declaration(&mut conn, card, chart, &request.definition)
                .await?;
        }
        if let Some(AssetProvenance::Copy(_)) = &request.provenance {
            return Err(WyrdErrorResponse::from(WyrdError::Validation {
                message: "copy provenance is set by POST /analytics/assets/{id}/copy".to_owned(),
                details: json!({ "field": "provenance" }),
            }));
        }
        let (references, pins) = self
            .check_references(
                &mut conn,
                &request.definition,
                request.association.as_ref(),
                BTreeMap::new(),
            )
            .await?;
        self.check_population_support(&request.definition, request.association.as_ref(), &pins)
            .await?;
        let id = Uuid::now_v7();
        let created = self
            .insert(
                &mut conn,
                id,
                &request,
                &references,
                "analytics.asset.create",
            )
            .await?;
        if let Some(association) = placed_on {
            self.place(
                &mut conn,
                association,
                AssetRevisionRef {
                    id: AnalyticsAssetId::new(id).map_err(internal)?,
                    revision: 1,
                },
            )
            .await?;
        }
        conn.commit().await.map_err(internal)?;
        Ok(created)
    }

    /// Store one new asset row with its first revision in one statement,
    /// answering the stored asset as the caller reads it, recording that
    /// read.
    ///
    /// # Errors
    /// An internal error when the write fails.
    async fn insert(
        &self,
        conn: &mut TenantConn<'_>,
        id: Uuid,
        request: &CreateAnalyticsAssetRequest,
        references: &[(Uuid, i32)],
        operation: &str,
    ) -> Result<AnalyticsAsset, WyrdErrorResponse> {
        let definition = serde_json::to_value(&request.definition).map_err(internal)?;
        let provenance = request
            .provenance
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(internal)?;
        let family = request.association.as_ref().map(|association| {
            let AnalyticsAssociation::ServiceFamily { name } = association;
            name.as_str()
        });
        let title = request.title.trim();
        let kind = request.definition.kind().as_str();
        let created_at = insert_asset(
            conn,
            NewAsset {
                id,
                kind,
                service_family: family,
                provenance: provenance.as_ref(),
            },
            NewRevision {
                title,
                description: request.description.as_deref(),
                definition: &definition,
                references,
                created_by: self.me(),
            },
        )
        .await
        .map_err(internal)?;
        let row = AnalyticsAssetRow {
            id,
            kind: kind.to_owned(),
            current_revision: 1,
            service_family: family.map(str::to_owned),
            provenance,
            created_by: self.me(),
            maintainer: self.me(),
            created_at,
            updated_at: created_at,
            archived_at: None,
            title: title.to_owned(),
            description: request.description.clone(),
        };
        let loaded = self.admit(id, Some(row), operation, None)?;
        self.asset(
            &loaded,
            AnalyticsRevisionRow {
                revision: 1,
                title: title.to_owned(),
                description: request.description.clone(),
                definition,
                created_by: self.me(),
                created_at,
            },
        )
    }

    /// Place `chart` below every panel of the family's most recently saved
    /// dashboard as one new revision, or on a new family dashboard when the
    /// family has none.
    ///
    /// The dashboard's existing pins were checked when they were saved and
    /// are kept as they are; `chart` was checked by the caller.
    ///
    /// # Errors
    /// The dashboard's read and edit refusals,
    /// `WYRD_ANALYTICS_409_REVISION_CONFLICT` when it changed meanwhile, the
    /// definition refusal for a full dashboard, and an internal error.
    async fn place(
        &self,
        conn: &mut TenantConn<'_>,
        association: &AnalyticsAssociation,
        chart: AssetRevisionRef,
    ) -> Result<(), WyrdErrorResponse> {
        let AnalyticsAssociation::ServiceFamily { name } = association;
        let pinned = (chart.id.as_uuid(), stored(chart.revision)?);
        let Some(row) = latest_family_dashboard(conn, name.as_str())
            .await
            .map_err(internal)?
        else {
            let dashboard = DashboardDefinition {
                default_range: RangeSpec::Relative {
                    last: FAMILY_DASHBOARD_RANGE.to_owned(),
                },
                variables: Vec::new(),
                panels: Vec::new(),
            };
            let created = CreateAnalyticsAssetRequest {
                title: format!("{name} charts"),
                description: None,
                definition: AnalyticsDefinition::Dashboard(with_panel(&dashboard, chart)),
                association: Some(association.clone()),
                provenance: None,
                place_on_family_dashboard: false,
            };
            self.insert(
                conn,
                Uuid::now_v7(),
                &created,
                &[pinned],
                "analytics.asset.create",
            )
            .await?;
            return Ok(());
        };
        let current = row
            .pinned()
            .ok_or_else(|| internal("a dashboard has no current revision"))?;
        let id = row.asset.id;
        let loaded = self.admit(id, Some(row.asset), "analytics.asset.update", None)?;
        self.require(&loaded, Action::Write, "analytics.asset.update")?;
        let existing: AnalyticsDefinition =
            serde_json::from_value(current.definition).map_err(internal)?;
        let AnalyticsDefinition::Dashboard(dashboard) = &existing else {
            return Err(internal("a dashboard row holds another definition"));
        };
        let placed = AnalyticsDefinition::Dashboard(with_panel(dashboard, chart));
        placed.validate().map_err(WyrdError::from)?;
        let mut references = existing
            .references()
            .into_iter()
            .map(|(reference, _)| Ok((reference.id.as_uuid(), stored(reference.revision)?)))
            .collect::<Result<BTreeSet<_>, WyrdErrorResponse>>()?;
        references.insert(pinned);
        let definition = serde_json::to_value(&placed).map_err(internal)?;
        append_revision(
            conn,
            id,
            current.revision,
            NewRevision {
                title: &current.title,
                description: current.description.as_deref(),
                definition: &definition,
                references: &references.into_iter().collect::<Vec<_>>(),
                created_by: self.me(),
            },
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            WyrdErrorResponse::from(WyrdError::AnalyticsRevisionConflict {
                message: format!(
                    "the {name} family dashboard changed while the chart was placed; nothing was saved"
                ),
                details: json!({ "id": id, "base_revision": current.revision }),
            })
        })?;
        Ok(())
    }

    /// Refuse a declared-chart provenance whose exact Service version the
    /// caller cannot read or whose declaration differs from the definition.
    ///
    /// # Errors
    /// The Service version refusal and `WYRD_ANALYTICS_400_INVALID_DEFINITION`
    /// for a definition that differs from the declaration.
    async fn check_declaration(
        &self,
        conn: &mut TenantConn<'_>,
        card: &CardRef,
        chart: &str,
        definition: &AnalyticsDefinition,
    ) -> Result<(), WyrdErrorResponse> {
        let uid = card.uid.as_ref().ok_or_else(|| {
            WyrdErrorResponse::from(WyrdError::Validation {
                message: "a declared-chart provenance names the Service version's uid".to_owned(),
                details: json!({ "field": "provenance.declaration.card.uid" }),
            })
        })?;
        let (service, _) = self.service(conn, uid, "analytics.asset.create").await?;
        let declared = service
            .charts
            .iter()
            .find(|declared| declared.name == chart)
            .ok_or_else(|| {
                WyrdErrorResponse::from(WyrdError::Validation {
                    message: format!("the Service version declares no chart {chart:?}"),
                    details: json!({ "field": "provenance.declaration.chart" }),
                })
            })?;
        if *definition != AnalyticsDefinition::Chart(declared.chart.clone()) {
            return Err(WyrdErrorResponse::from(WyrdError::Validation {
                message: "the definition differs from the declared chart it was copied from"
                    .to_owned(),
                details: json!({ "field": "definition" }),
            }));
        }
        Ok(())
    }

    /// Read one exact Service version the caller may read, recording the
    /// decision, with its exact version scope.
    ///
    /// # Errors
    /// `WYRD_REGISTRY_404_CARD_NOT_FOUND` for a version the caller cannot
    /// read and an internal error.
    async fn service(
        &self,
        conn: &mut TenantConn<'_>,
        uid: &CardUid,
        operation: &str,
    ) -> Result<(wyrd_spec::card::service::ServiceSpec, CardRef), WyrdErrorResponse> {
        let missing = || {
            WyrdErrorResponse::from(WyrdError::RegistryCardNotFound {
                message: format!("no Service with uid {uid}"),
                details: json!({ "uid": uid.as_str() }),
            })
        };
        let card = get_card_by_uid(conn, uid).await.map_err(|_| missing())?;
        let wyrd_spec::envelope::Spec::Service(spec) = card.spec else {
            return Err(missing());
        };
        let reference = CardRef {
            kind: CardKind::Service,
            name: card.name.clone(),
            version: card.version.clone(),
            uid: Some(card.card_uid.clone()),
        };
        self.state
            .authorize(
                self.caller,
                &on_card(
                    Action::Read,
                    CardPermissionScope::exact(&reference, card.card_uid.clone()),
                ),
                operation,
                &format!("card:{}", card.card_uid.as_str()),
            )
            .map_err(|_| missing())?;
        Ok((spec, reference))
    }

    /// Read one asset at its current or a named revision.
    ///
    /// # Errors
    /// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` and an internal error.
    pub async fn get(
        &self,
        id: Uuid,
        revision: Option<u32>,
    ) -> Result<AnalyticsAsset, WyrdErrorResponse> {
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let (loaded, row) = self
            .load_at(&mut conn, id, revision, "analytics.asset.get", None)
            .await?;
        conn.commit().await.map_err(internal)?;
        self.asset(&loaded, row)
    }

    /// Read one saved query or chart at its current revision with the query
    /// it runs, in one statement.
    ///
    /// A chart pinning a saved query revision reads that exact revision in
    /// the same statement; the caller's read of the chart and of the pinned
    /// query are decided and audited separately, as reading each would.
    ///
    /// # Errors
    /// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` when the asset or the query it
    /// pins does not exist or is unreadable,
    /// `WYRD_ANALYTICS_400_INVALID_DEFINITION` for a dashboard, which runs
    /// no single query, and an internal error.
    pub async fn query_of(&self, id: Uuid) -> Result<AnalyticsAssetQuery, WyrdErrorResponse> {
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let mut rows = analytics_asset_query(&mut conn, id)
            .await
            .map_err(internal)?;
        conn.commit().await.map_err(internal)?;
        let at = rows.iter().position(|row| row.opened);
        let (row, revision) = at
            .map(|at| {
                let opened = rows.swap_remove(at);
                let revision = AnalyticsRevisionRow {
                    revision: opened.revision,
                    title: opened.revision_title,
                    description: opened.revision_description,
                    definition: opened.definition,
                    created_by: opened.revision_created_by,
                    created_at: opened.revision_created_at,
                };
                (opened.asset, revision)
            })
            .unzip();
        let loaded = self.admit(id, row, "analytics.asset.get", None)?;
        let revision = revision.ok_or_else(|| not_found(id))?;
        let asset = self.asset(&loaded, revision)?;
        let query = match &asset.definition {
            AnalyticsDefinition::Query(query)
            | AnalyticsDefinition::Chart(ChartDefinition {
                query: ChartQuery::Inline(query),
                ..
            }) => query.clone(),
            AnalyticsDefinition::Chart(ChartDefinition {
                query: ChartQuery::Saved(reference),
                ..
            }) => {
                let target = reference.id.as_uuid();
                let pinned = stored(reference.revision)?;
                let row = rows
                    .into_iter()
                    .find(|row| row.asset.id == target && row.revision == pinned);
                let (asset_row, definition) = row.map(|row| (row.asset, row.definition)).unzip();
                self.admit(target, asset_row, "analytics.asset.reference", None)?;
                let definition = definition.ok_or_else(|| not_found(target))?;
                match serde_json::from_value(definition).map_err(internal)? {
                    AnalyticsDefinition::Query(query) => query,
                    _ => return Err(internal("a chart pins a revision that is not a query")),
                }
            }
            AnalyticsDefinition::Dashboard(_) => {
                return Err(WyrdError::from(DefinitionError::new(
                    "definition.kind",
                    "a dashboard runs no single query",
                ))
                .into());
            }
        };
        Ok(AnalyticsAssetQuery { asset, query })
    }

    /// Save one new revision from the editor's base.
    ///
    /// Saving needs the same data authority as creating, checked and audited
    /// first; editing alone is not enough. The base revision's archived
    /// placements may be kept, never added to. The response is built from
    /// the saved content and the stored instants.
    ///
    /// # Errors
    /// `WYRD_PERMISSION_403_DENIED_RBAC` without `bifrost_query:read`,
    /// `WYRD_ANALYTICS_409_REVISION_CONFLICT` for a stale base with the
    /// current revision in `details.current_revision`, the archive,
    /// definition, reference and authorization refusals, and an internal
    /// error.
    pub async fn update(
        &self,
        id: Uuid,
        request: UpdateAnalyticsAssetRequest,
    ) -> Result<AnalyticsAsset, WyrdErrorResponse> {
        self.state.authorize(
            self.caller,
            &Permission::bifrost_query_read(),
            "analytics.asset.update",
            "analytics",
        )?;
        validate_text(&request.title, request.description.as_deref()).map_err(WyrdError::from)?;
        request.definition.validate().map_err(WyrdError::from)?;
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let (loaded, base) = self
            .load_at(&mut conn, id, None, "analytics.asset.update", None)
            .await?;
        self.require(&loaded, Action::Write, "analytics.asset.update")?;
        if request.definition.kind() != kind_of(&loaded.row.kind)? {
            return Err(WyrdErrorResponse::from(
                WyrdError::AnalyticsInvalidDefinition {
                    message: "a revision keeps its asset's kind".to_owned(),
                    details: json!({ "field": "definition.kind" }),
                },
            ));
        }
        if loaded.row.archived_at.is_some() {
            return Err(WyrdErrorResponse::from(WyrdError::AnalyticsAssetArchived {
                message: format!("analytics asset {id} is archived"),
                details: json!({ "id": id }),
            }));
        }
        let mut kept = BTreeMap::<(Uuid, i32), usize>::new();
        for (reference, _) in serde_json::from_value::<AnalyticsDefinition>(base.definition)
            .map_err(internal)?
            .references()
        {
            *kept
                .entry((reference.id.as_uuid(), stored(reference.revision)?))
                .or_default() += 1;
        }
        let (references, pins) = self
            .check_references(
                &mut conn,
                &request.definition,
                loaded.association.as_ref(),
                kept,
            )
            .await?;
        self.check_population_support(&request.definition, loaded.association.as_ref(), &pins)
            .await?;
        let definition = serde_json::to_value(&request.definition).map_err(internal)?;
        let title = request.title.trim();
        let Some(saved) = append_revision(
            &mut conn,
            id,
            stored(request.base_revision)?,
            NewRevision {
                title,
                description: request.description.as_deref(),
                definition: &definition,
                references: &references,
                created_by: self.me(),
            },
        )
        .await
        .map_err(internal)?
        else {
            return Err(WyrdErrorResponse::from(
                WyrdError::AnalyticsRevisionConflict {
                    message: format!(
                        "revision {} is not current; nothing was saved",
                        request.base_revision
                    ),
                    details: json!({
                        "id": id,
                        "base_revision": request.base_revision,
                        "current_revision": loaded.row.current_revision,
                    }),
                },
            ));
        };
        conn.commit().await.map_err(internal)?;
        let loaded = Loaded {
            row: AnalyticsAssetRow {
                current_revision: saved.revision,
                updated_at: saved.updated_at,
                title: title.to_owned(),
                description: request.description.clone(),
                ..loaded.row
            },
            ..loaded
        };
        self.asset(
            &loaded,
            AnalyticsRevisionRow {
                revision: saved.revision,
                title: title.to_owned(),
                description: request.description,
                definition,
                created_by: self.me(),
                created_at: saved.created_at,
            },
        )
    }

    /// Copy one readable revision into a new independent asset.
    ///
    /// # Errors
    /// The read, association and reference refusals, and an internal error.
    pub async fn copy(
        &self,
        id: Uuid,
        request: CopyAnalyticsAssetRequest,
    ) -> Result<AnalyticsAsset, WyrdErrorResponse> {
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let (_, revision) = self
            .load_at(
                &mut conn,
                id,
                request.revision,
                "analytics.asset.copy",
                None,
            )
            .await?;
        let pinned = AssetRevisionRef {
            id: AnalyticsAssetId::new(id).map_err(internal)?,
            revision: wire(revision.revision)?,
        };
        let created = CreateAnalyticsAssetRequest {
            title: request.title.unwrap_or(revision.title),
            description: revision.description,
            definition: serde_json::from_value(revision.definition).map_err(internal)?,
            association: request.association,
            provenance: Some(AssetProvenance::Copy(pinned)),
            place_on_family_dashboard: false,
        };
        self.state.authorize(
            self.caller,
            &Permission::bifrost_query_read(),
            "analytics.asset.copy",
            &format!("analytics/{id}"),
        )?;
        validate_text(&created.title, created.description.as_deref()).map_err(WyrdError::from)?;
        if let Some(association) = &created.association {
            self.require_family_write(association, "analytics.asset.copy")?;
        }
        let (references, pins) = self
            .check_references(
                &mut conn,
                &created.definition,
                created.association.as_ref(),
                BTreeMap::new(),
            )
            .await?;
        self.check_population_support(&created.definition, created.association.as_ref(), &pins)
            .await?;
        let copy = self
            .insert(
                &mut conn,
                Uuid::now_v7(),
                &created,
                &references,
                "analytics.asset.copy",
            )
            .await?;
        conn.commit().await.map_err(internal)?;
        Ok(copy)
    }

    /// Archive one asset: no new placements, existing pins keep working.
    ///
    /// # Errors
    /// The read and edit refusals, and an internal error.
    pub async fn archive(&self, id: Uuid) -> Result<AnalyticsAssetSummary, WyrdErrorResponse> {
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let loaded = self
            .load(&mut conn, id, "analytics.asset.archive", None)
            .await?;
        self.require(&loaded, Action::Write, "analytics.asset.archive")?;
        let archived_at = archive_analytics_asset(&mut conn, id)
            .await
            .map_err(internal)?;
        conn.commit().await.map_err(internal)?;
        self.summary(&Loaded {
            row: AnalyticsAssetRow {
                archived_at,
                ..loaded.row
            },
            ..loaded
        })
    }

    /// Read the caller's personal Home: the dashboard their selection points
    /// at, at its current revision, or `None` when nothing is selected.
    /// Never writes; a selected asset that is missing or unreadable is
    /// refused, never replaced by Home's defaults.
    ///
    /// # Errors
    /// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` for an unreadable selected asset
    /// and an internal error.
    pub async fn home(&self) -> Result<AnalyticsHome, WyrdErrorResponse> {
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let Some(id) = home_selection(&mut conn, self.me())
            .await
            .map_err(internal)?
        else {
            conn.commit().await.map_err(internal)?;
            return Ok(AnalyticsHome { dashboard: None });
        };
        let (loaded, row) = self
            .load_at(&mut conn, id, None, "analytics.home.get", None)
            .await?;
        conn.commit().await.map_err(internal)?;
        Ok(AnalyticsHome {
            dashboard: Some(Box::new(self.asset(&loaded, row)?)),
        })
    }

    /// Point the caller's personal Home at one readable, unassociated,
    /// unarchived dashboard. Selecting grants nothing on the dashboard;
    /// selecting the current one again changes nothing.
    ///
    /// # Errors
    /// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` for an unreadable asset,
    /// `WYRD_ANALYTICS_400_INVALID_DEFINITION` for an asset that is not a
    /// dashboard, `WYRD_SPEC_400_VALIDATION` for a Service-associated
    /// dashboard, `WYRD_ANALYTICS_409_ASSET_ARCHIVED` for an archived one,
    /// and an internal error.
    pub async fn select_home(
        &self,
        request: SelectAnalyticsHomeRequest,
    ) -> Result<(), WyrdErrorResponse> {
        let id = request.dashboard_id.as_uuid();
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let loaded = self
            .load(&mut conn, id, "analytics.home.select", None)
            .await?;
        if kind_of(&loaded.row.kind)? != AnalyticsAssetKind::Dashboard {
            return Err(WyrdErrorResponse::from(
                WyrdError::AnalyticsInvalidDefinition {
                    message: format!("analytics asset {id} is not a dashboard"),
                    details: json!({ "field": "dashboard_id" }),
                },
            ));
        }
        if loaded.association.is_some() {
            return Err(WyrdErrorResponse::from(WyrdError::Validation {
                message: "a Service family dashboard is not a personal Home; copy it first"
                    .to_owned(),
                details: json!({ "field": "dashboard_id" }),
            }));
        }
        if loaded.row.archived_at.is_some() {
            return Err(WyrdErrorResponse::from(WyrdError::AnalyticsAssetArchived {
                message: format!("analytics asset {id} is archived"),
                details: json!({ "id": id }),
            }));
        }
        select_home(&mut conn, self.me(), id)
            .await
            .map_err(internal)?;
        conn.commit().await.map_err(internal)
    }

    /// Clear the caller's personal Home selection so Home shows its
    /// defaults. Deletes no dashboard, revision or grant, needs no access to
    /// the dashboard and succeeds when nothing is selected.
    ///
    /// # Errors
    /// An internal error.
    pub async fn reset_home(&self) -> Result<(), WyrdErrorResponse> {
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        reset_home(&mut conn, self.me()).await.map_err(internal)?;
        conn.commit().await.map_err(internal)
    }

    /// The cursor continuing `collection` of asset `id` after `position`,
    /// bound to the caller's tenant.
    fn page_cursor(&self, collection: &str, id: Uuid, position: &str) -> String {
        format!(
            "{collection}.{}.{id}.{position}",
            self.caller.data_tenant_id
        )
    }

    /// The position a cursor of `collection` of asset `id` names.
    ///
    /// # Errors
    /// `WYRD_SPEC_400_VALIDATION` for a cursor no page of that collection of
    /// that asset in this tenant returned.
    fn page_position<T>(
        &self,
        cursor: &str,
        collection: &str,
        id: Uuid,
        parse: impl FnOnce(&str) -> Option<T>,
    ) -> Result<T, WyrdErrorResponse> {
        cursor
            .strip_prefix(&self.page_cursor(collection, id, ""))
            .and_then(parse)
            .ok_or_else(|| {
                WyrdErrorResponse::from(WyrdError::Validation {
                    message: "after is not a next_cursor this list returned".to_owned(),
                    details: json!({ "field": "after" }),
                })
            })
    }

    /// One page of at most [`COLLECTION_PAGE_SIZE`] of the asset's
    /// revisions, newest first, before the revision `after` names.
    ///
    /// # Errors
    /// `WYRD_SPEC_400_VALIDATION` for an `after` no page returned, the read
    /// refusal and an internal error.
    pub async fn revisions(
        &self,
        id: Uuid,
        after: Option<&str>,
    ) -> Result<AssetRevisionList, WyrdErrorResponse> {
        let before = after
            .map(|cursor| {
                self.page_position(cursor, REVISIONS_CURSOR, id, |position| {
                    position.parse::<u32>().ok()
                })
            })
            .transpose()?
            .map(stored)
            .transpose()?;
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        self.load(&mut conn, id, "analytics.asset.revisions", None)
            .await?;
        let mut rows = analytics_revisions(&mut conn, id, before, page_read()?)
            .await
            .map_err(internal)?;
        conn.commit().await.map_err(internal)?;
        let more = rows.len() > COLLECTION_PAGE_SIZE;
        rows.truncate(COLLECTION_PAGE_SIZE);
        let next_cursor = more
            .then(|| rows.last())
            .flatten()
            .map(|row| self.page_cursor(REVISIONS_CURSOR, id, &row.revision.to_string()));
        let revisions = rows
            .into_iter()
            .map(|row| {
                Ok(AssetRevisionSummary {
                    revision: wire(row.revision)?,
                    title: row.title,
                    created_by: PrincipalId::new(row.created_by),
                    created_at: row.created_at,
                })
            })
            .collect::<Result<_, WyrdErrorResponse>>()?;
        Ok(AssetRevisionList {
            revisions,
            next_cursor,
        })
    }

    /// One page of at most [`COLLECTION_PAGE_SIZE`] readable references to
    /// the asset from current revisions, by referencing asset id and pinned
    /// revision after the pair `after` names, with the count of every
    /// reference from assets the caller cannot read.
    ///
    /// Readability is decided before the page is read, so unreadable
    /// references never shorten it; each returned row is still checked
    /// against [`Self::access`].
    ///
    /// # Errors
    /// `WYRD_SPEC_400_VALIDATION` for an `after` no page returned, the read
    /// refusal, and an internal error, including a returned row the caller
    /// cannot read.
    pub async fn references(
        &self,
        id: Uuid,
        after: Option<&str>,
    ) -> Result<AssetReferenceList, WyrdErrorResponse> {
        let after = after
            .map(|cursor| {
                self.page_position(cursor, REFERENCES_CURSOR, id, |position| {
                    let (from, revision) = position.split_once('.')?;
                    Some((
                        Uuid::parse_str(from).ok()?,
                        i32::try_from(revision.parse::<u32>().ok()?).ok()?,
                    ))
                })
            })
            .transpose()?;
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        self.load(&mut conn, id, "analytics.asset.references", None)
            .await?;
        let readable = self.readable_referrers();
        let mut rows = analytics_references(&mut conn, id, readable.bind(), after, page_read()?)
            .await
            .map_err(internal)?;
        let hidden = analytics_hidden_references(&mut conn, id, readable.bind())
            .await
            .map_err(internal)?;
        conn.commit().await.map_err(internal)?;
        let more = rows.len() > COLLECTION_PAGE_SIZE;
        rows.truncate(COLLECTION_PAGE_SIZE);
        let next_cursor = more.then(|| rows.last()).flatten().map(|row| {
            self.page_cursor(
                REFERENCES_CURSOR,
                id,
                &format!("{}.{}", row.id, row.target_revision),
            )
        });
        let references = rows
            .into_iter()
            .map(|row| {
                let association = row
                    .service_family
                    .as_deref()
                    .map(|name| {
                        CardName::new(name).map(|name| AnalyticsAssociation::ServiceFamily { name })
                    })
                    .transpose()
                    .map_err(internal)?;
                if !self
                    .access(row.id, row.maintainer, association.as_ref(), None)?
                    .read
                {
                    return Err(internal("a reference page returned an unreadable asset"));
                }
                Ok(AssetReference {
                    from: AssetRevisionRef {
                        id: AnalyticsAssetId::new(row.id).map_err(internal)?,
                        revision: wire(row.current_revision)?,
                    },
                    kind: kind_of(&row.kind)?,
                    title: row.title,
                    pinned: AssetRevisionRef {
                        id: AnalyticsAssetId::new(id).map_err(internal)?,
                        revision: wire(row.target_revision)?,
                    },
                })
            })
            .collect::<Result<_, WyrdErrorResponse>>()?;
        Ok(AssetReferenceList {
            references,
            hidden: u32::try_from(hidden).map_err(internal)?,
            next_cursor,
        })
    }

    /// The access list of one loaded asset with one page of its grants, at
    /// most [`LIST_PAGE_SIZE`] after `after`, joined to their accounts in one
    /// statement that fetches one row past the page.
    ///
    /// # Errors
    /// An internal error when the read fails or a stored binding is corrupt.
    async fn access_of(
        conn: &mut TenantConn<'_>,
        loaded: Loaded,
        after: Option<Uuid>,
    ) -> Result<AssetAccessList, WyrdErrorResponse> {
        let scope = serde_json::to_value(asset_scope(loaded.row.id)?).map_err(internal)?;
        let mut rows = list_scope_bindings(
            conn,
            &scope,
            &ANALYTICS_ROLES,
            after,
            i64::try_from(LIST_PAGE_SIZE + 1).map_err(internal)?,
        )
        .await
        .map_err(internal)?;
        let more = rows.len() > LIST_PAGE_SIZE;
        rows.truncate(LIST_PAGE_SIZE);
        let next_cursor = more
            .then(|| rows.last().map(|row| row.binding.id.to_string()))
            .flatten();
        let grants = rows
            .into_iter()
            .map(
                |ScopeBindingRow {
                     binding,
                     account_kind,
                 }| {
                    let level = AccessLevel::of_role(&binding.role_name)
                        .ok_or_else(|| internal("a grant names no analytics role"))?;
                    let kinds = [
                        binding
                            .subject
                            .user_id
                            .map(|id| (id, PrincipalKindTag::User)),
                        binding.subject.service_account_id.map(|id| {
                            let kind = if account_kind.as_deref() == Some("tenant_admin") {
                                PrincipalKindTag::TenantAdmin
                            } else {
                                PrincipalKindTag::Service
                            };
                            (id, kind)
                        }),
                    ];
                    let view =
                        binding_view(binding, &kinds.into_iter().flatten().collect::<Vec<_>>())?;
                    Ok(AssetAccessGrant {
                        binding_id: view.id,
                        subject: view.subject,
                        level,
                    })
                },
            )
            .collect::<Result<_, WyrdErrorResponse>>()?;
        Ok(AssetAccessList {
            maintainer: PrincipalId::new(loaded.row.maintainer),
            association: loaded.association,
            grants,
            next_cursor,
        })
    }

    /// Who may use one asset's definition, one page of grants after `after`.
    ///
    /// # Errors
    /// `WYRD_SPEC_400_VALIDATION` for an `after` no page returned, the read
    /// refusal and an internal error.
    pub async fn access_list(
        &self,
        id: Uuid,
        after: Option<&str>,
    ) -> Result<AssetAccessList, WyrdErrorResponse> {
        let after = after
            .map(|cursor| {
                Uuid::parse_str(cursor).map_err(|_| {
                    WyrdErrorResponse::from(WyrdError::Validation {
                        message: "after is not a next_cursor this list returned".to_owned(),
                        details: json!({ "field": "after" }),
                    })
                })
            })
            .transpose()?;
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let loaded = self
            .load(&mut conn, id, "analytics.access.list", None)
            .await?;
        let access = Self::access_of(&mut conn, loaded, after).await?;
        conn.commit().await.map_err(internal)?;
        Ok(access)
    }

    /// Grant one account or group access to one library asset.
    ///
    /// A private dependency the subject cannot already read refuses the
    /// grant unless `include_dependencies` grants read on it too, which
    /// needs manage-access on that dependency. Dependencies are walked one
    /// pin layer at a time, each layer's pins and existing grants read in
    /// one statement each, and every grant is written in one statement.
    ///
    /// # Errors
    /// `WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY`, the manage refusal, the
    /// subject refusal, and an internal error.
    pub async fn grant(
        &self,
        id: Uuid,
        request: GrantAssetAccessRequest,
    ) -> Result<AssetAccessList, WyrdErrorResponse> {
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let (loaded, current) = self
            .load_at(&mut conn, id, None, "analytics.access.grant", None)
            .await?;
        self.require(&loaded, Action::ManageAccess, "analytics.access.grant")?;
        if loaded.association.is_some() {
            return Err(WyrdErrorResponse::from(WyrdError::Validation {
                message: "a Service-associated asset follows its Service family's access"
                    .to_owned(),
                details: json!({ "id": id }),
            }));
        }
        let subject = subject_columns(&mut conn, &request.subject).await?;
        let pinned_by = |definition: Value| {
            serde_json::from_value::<AnalyticsDefinition>(definition)
                .map(|definition| {
                    definition
                        .references()
                        .into_iter()
                        .map(|(reference, _)| reference)
                        .collect::<BTreeSet<_>>()
                })
                .map_err(internal)
        };
        // Every exact pinned revision reachable from the asset, so a
        // dashboard's chart's saved query is shared or reported with the
        // chart, and two revisions of one chart contribute both query trees.
        // A grant written for one revision makes later revisions of that
        // asset shared, so no asset is decided twice.
        let mut layer = pinned_by(current.definition)?;
        let mut seen = BTreeSet::new();
        let mut decided = BTreeSet::new();
        let mut private = Vec::new();
        let mut granted = Vec::new();
        while !layer.is_empty() {
            seen.extend(layer.iter().copied());
            let pins = self
                .pins(&mut conn, &layer, "analytics.access.grant", None)
                .await?;
            let mut next = BTreeSet::new();
            let mut undecided = Vec::new();
            for reference in &layer {
                let target = pins[reference].as_ref().map_err(Clone::clone)?;
                let pinned = target
                    .revision
                    .as_ref()
                    .ok_or_else(|| not_found(reference.id.as_uuid()))?;
                next.extend(
                    pinned_by(pinned.definition.clone())?
                        .into_iter()
                        .filter(|reference| !seen.contains(reference)),
                );
                let dependency = target.loaded.row.id;
                let shared = target.loaded.association.is_some()
                    || matches!(&request.subject, BindingSubject::Principal { id, .. } if id.as_uuid() == target.loaded.row.maintainer);
                if !shared && decided.insert(dependency) {
                    undecided.push((dependency, &target.loaded));
                }
            }
            let held = Self::held(&mut conn, subject, &undecided).await?;
            for (dependency, target) in undecided {
                if held.contains(&dependency) {
                    continue;
                }
                if request.include_dependencies {
                    self.require(target, Action::ManageAccess, "analytics.access.grant")?;
                    granted.push(dependency);
                } else {
                    private.push(dependency);
                }
            }
            layer = next;
        }
        if !private.is_empty() {
            return Err(WyrdErrorResponse::from(
                WyrdError::AnalyticsPrivateDependency {
                    message:
                        "the recipient cannot read assets this one references; nothing was granted"
                            .to_owned(),
                    details: json!({ "dependencies": private }),
                },
            ));
        }
        let level_role = Self::role(&mut conn, request.level).await?;
        let read_role = if granted.is_empty() || request.level == AccessLevel::Read {
            level_role
        } else {
            Self::role(&mut conn, AccessLevel::Read).await?
        };
        let scopes = granted
            .iter()
            .chain([&id])
            .map(|asset| asset_scope(*asset))
            .collect::<Result<Vec<_>, WyrdErrorResponse>>()?;
        let bindings = scopes
            .iter()
            .enumerate()
            .map(|(index, scope)| {
                let role = if index == granted.len() {
                    level_role
                } else {
                    read_role
                };
                (Uuid::now_v7(), role, scope)
            })
            .collect::<Vec<_>>();
        insert_role_bindings(&mut conn, subject, &bindings)
            .await
            .map_err(internal)?;
        let access = Self::access_of(&mut conn, loaded, None).await?;
        self.commit_access(conn).await?;
        Ok(access)
    }

    /// Advance the tenant's authorization revision, commit one access write,
    /// and have this process's authority cache observe the revision, so the
    /// write is visible to the next request this server answers.
    ///
    /// # Errors
    /// Returns an internal error when either statement fails.
    async fn commit_access(&self, mut conn: TenantConn<'_>) -> Result<(), WyrdErrorResponse> {
        let revision = advance_authorization_revision(&mut conn)
            .await
            .map_err(internal)?;
        conn.commit().await.map_err(internal)?;
        self.state
            .auth
            .authority
            .observe(self.caller.data_tenant_id, revision);
        Ok(())
    }

    /// The assets among `assets` the subject already holds a grant on,
    /// read in one statement bounded by their count; no statement when there
    /// are none.
    ///
    /// # Errors
    /// An internal error when the read fails or a stored scope is corrupt.
    async fn held(
        conn: &mut TenantConn<'_>,
        subject: SubjectColumns,
        assets: &[(Uuid, &Loaded)],
    ) -> Result<BTreeSet<Uuid>, WyrdErrorResponse> {
        let scopes = assets
            .iter()
            .map(|(id, _)| serde_json::to_value(asset_scope(*id)?).map_err(internal))
            .collect::<Result<Vec<_>, WyrdErrorResponse>>()?;
        subject_scopes(conn, subject, &scopes, &ANALYTICS_ROLES)
            .await
            .map_err(internal)?
            .into_iter()
            .map(
                |scope| match serde_json::from_value(scope).map_err(internal)? {
                    PermissionScope::Analytics(asset) => Ok(asset.as_uuid()),
                    _ => Err(internal("a grant is not at an asset scope")),
                },
            )
            .collect()
    }

    /// The id of the built-in role conferring `level`.
    ///
    /// # Errors
    /// An internal error when the role is not seeded or the read fails.
    async fn role(
        conn: &mut TenantConn<'_>,
        level: AccessLevel,
    ) -> Result<Uuid, WyrdErrorResponse> {
        Ok(role_by_name(conn, level.role())
            .await
            .map_err(internal)?
            .ok_or_else(|| internal("built-in analytics role is not seeded"))?
            .id)
    }

    /// Revoke one explicit grant on one asset.
    ///
    /// # Errors
    /// The manage refusal, `WYRD_SPEC_404_NOT_FOUND` for a binding that is
    /// not a grant on this asset, and an internal error.
    pub async fn revoke(
        &self,
        id: Uuid,
        binding: RoleBindingId,
    ) -> Result<AssetAccessList, WyrdErrorResponse> {
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let loaded = self
            .load(&mut conn, id, "analytics.access.revoke", None)
            .await?;
        self.require(&loaded, Action::ManageAccess, "analytics.access.revoke")?;
        let scope = serde_json::to_value(asset_scope(id)?).map_err(internal)?;
        if !delete_scope_binding(&mut conn, binding.as_uuid(), &scope, &ANALYTICS_ROLES)
            .await
            .map_err(internal)?
        {
            return Err(WyrdErrorResponse::from(WyrdError::NotFound {
                message: format!("binding {binding} is not a grant on analytics asset {id}"),
                details: json!({ "binding_id": binding.to_string() }),
            }));
        }
        let access = Self::access_of(&mut conn, loaded, None).await?;
        self.commit_access(conn).await?;
        Ok(access)
    }

    /// Reassign maintenance of one asset to an account of the tenant.
    ///
    /// # Errors
    /// The manage refusal, `WYRD_AUTH_404_PRINCIPAL_NOT_FOUND`, and an
    /// internal error.
    pub async fn set_maintainer(
        &self,
        id: Uuid,
        request: SetMaintainerRequest,
    ) -> Result<AnalyticsAssetSummary, WyrdErrorResponse> {
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let loaded = self
            .load(&mut conn, id, "analytics.maintainer.set", None)
            .await?;
        self.require(&loaded, Action::ManageAccess, "analytics.maintainer.set")?;
        require_assignable(&mut conn, request.maintainer.as_uuid()).await?;
        set_analytics_maintainer(&mut conn, id, request.maintainer.as_uuid())
            .await
            .map_err(internal)?;
        let loaded = self
            .load(&mut conn, id, "analytics.maintainer.set", None)
            .await?;
        conn.commit().await.map_err(internal)?;
        self.summary(&loaded)
    }

    /// Resolve the range at `now`, defaulting to `fallback`.
    ///
    /// # Errors
    /// The validation error for a malformed or out-of-bounds range.
    fn range(
        selections: &ExecutionSelections,
        fallback: &RangeSpec,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<ResolvedRange, WyrdErrorResponse> {
        Ok(selections
            .range
            .as_ref()
            .unwrap_or(fallback)
            .resolve(now)
            .map_err(WyrdError::from)?)
    }

    /// The variables one dashboard runs with: the typed selections, each
    /// declared with a matching type, then each declared variable's text
    /// that parses as its type and has no typed selection.
    ///
    /// # Errors
    /// `WYRD_SPEC_400_VALIDATION` for an undeclared or mistyped typed
    /// selection.
    fn variables(
        dashboard: &DashboardDefinition,
        selections: &ExecutionSelections,
        text: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, QueryParam>, WyrdErrorResponse> {
        for (name, value) in &selections.variables {
            let declared = dashboard
                .variables
                .iter()
                .find(|variable| variable.name.as_str() == name)
                .ok_or_else(|| {
                    WyrdErrorResponse::from(WyrdError::Validation {
                        message: format!("the dashboard declares no variable {name:?}"),
                        details: json!({ "field": "selections.variables", "name": name }),
                    })
                })?;
            if !declared.value_type.accepts(value) {
                return Err(WyrdErrorResponse::from(WyrdError::Validation {
                    message: format!("variable {name:?} is not a {:?}", declared.value_type),
                    details: json!({ "field": "selections.variables", "name": name }),
                }));
            }
        }
        let mut variables = selections.variables.clone();
        for declared in &dashboard.variables {
            let name = declared.name.as_str();
            if variables.contains_key(name) {
                continue;
            }
            if let Some(value) = text
                .get(name)
                .and_then(|text| declared.value_type.parse(text))
            {
                variables.insert(name.to_owned(), value);
            }
        }
        Ok(variables)
    }

    /// Resolve the Service population of a scoped execution: the exact
    /// version and its direct components for `selections.scope`, or, with
    /// `family` and no scope, every version recorded under
    /// `selections.service`. A family read needs Card read on the whole
    /// family; an exact-version grant does not widen to it.
    ///
    /// # Errors
    /// `WYRD_SPEC_400_VALIDATION` for `family` together with
    /// `selections.scope` or without a valid `selections.service`,
    /// `WYRD_REGISTRY_404_CARD_NOT_FOUND` for a Service
    /// version or family the caller cannot read, and an internal error.
    async fn population(
        &self,
        conn: &mut TenantConn<'_>,
        selections: &ExecutionSelections,
        family: bool,
    ) -> Result<Option<(ResolvedPopulation, CardPermissionScope)>, WyrdErrorResponse> {
        if family && selections.scope.is_some() {
            return Err(WyrdErrorResponse::from(WyrdError::Validation {
                message: "family reads a Service name across versions and cannot be combined with selections.scope".to_owned(),
                details: json!({ "field": "family" }),
            }));
        }
        let Some(scope) = &selections.scope else {
            return if family {
                self.family_population(selections).map(Some)
            } else {
                Ok(None)
            };
        };
        let (spec, service) = self
            .service(conn, &scope.service_uid, "analytics.execute")
            .await?;
        let component_uids = spec
            .components
            .iter()
            .filter_map(|component| match &component.card_ref {
                Ref::Ref(reference) => reference.uid.clone(),
                Ref::Sibling { .. } | Ref::Path(_) => None,
            })
            .collect();
        let version = CardPermissionScope::exact(&service, scope.service_uid.clone());
        Ok(Some((
            ResolvedPopulation::Exact {
                service,
                service_uid: scope.service_uid.clone(),
                component_uids,
            },
            version,
        )))
    }

    /// Resolve the name population of a family execution with no exact
    /// scope, recording the caller's Card read of the family.
    ///
    /// # Errors
    /// `WYRD_SPEC_400_VALIDATION` without a valid `selections.service` and
    /// `WYRD_REGISTRY_404_CARD_NOT_FOUND` when the caller cannot read the
    /// family.
    fn family_population(
        &self,
        selections: &ExecutionSelections,
    ) -> Result<(ResolvedPopulation, CardPermissionScope), WyrdErrorResponse> {
        let name = selections
            .service
            .as_deref()
            .and_then(|name| CardName::new(name).ok())
            .ok_or_else(|| {
                WyrdErrorResponse::from(WyrdError::Validation {
                    message:
                        "family without selections.scope names its Service in selections.service"
                            .to_owned(),
                    details: json!({ "field": "selections.service" }),
                })
            })?;
        let scope = CardPermissionScope::family(CardKind::Service, name.clone());
        self.state
            .authorize(
                self.caller,
                &on_card(Action::Read, scope.clone()),
                "analytics.execute",
                &format!("card:Service/{name}"),
            )
            .map_err(|_| {
                WyrdErrorResponse::from(WyrdError::RegistryCardNotFound {
                    message: format!("no readable Service family {name}"),
                    details: json!({ "name": name.as_str() }),
                })
            })?;
        Ok((
            ResolvedPopulation::Family {
                service_name: name.as_str().to_owned(),
            },
            scope,
        ))
    }

    /// Resolve one chart's query to a definition from the saved query pins
    /// already read.
    ///
    /// # Errors
    /// The saved query's read refusal, `WYRD_ANALYTICS_404_ASSET_NOT_FOUND`
    /// for a missing pinned revision, and an internal error.
    fn chart_query(
        chart: &ChartDefinition,
        pins: &Pins,
    ) -> Result<QueryDefinition, WyrdErrorResponse> {
        let reference = match &chart.query {
            ChartQuery::Inline(query) => return Ok(query.clone()),
            ChartQuery::Saved(reference) => reference,
        };
        let pinned = pins
            .get(reference)
            .ok_or_else(|| internal("a chart's saved query was not read"))?
            .as_ref()
            .map_err(|refused| WyrdErrorResponse::from(refused.clone()))?;
        let revision = pinned
            .revision
            .as_ref()
            .ok_or_else(|| not_found(reference.id.as_uuid()))?;
        match serde_json::from_value(revision.definition.clone()).map_err(internal)? {
            AnalyticsDefinition::Query(query) => Ok(query),
            _ => Err(internal("a chart pins a revision that is not a query")),
        }
    }

    /// Bind one query against the resolved execution context. The selected
    /// range reaches the read only through the query's declared range and
    /// bucket bindings; the executor adds no scan predicate of its own.
    ///
    /// # Errors
    /// The validation error for a missing, undeclared or mistyped binding.
    fn prepare(
        query: &QueryDefinition,
        chart: Option<ChartDefinition>,
        context: &BindingContext<'_>,
        population: Option<&ResolvedPopulation>,
    ) -> Result<PreparedRead, WyrdError> {
        Ok(PreparedRead {
            executed: ExecutedQuery {
                sql: query.sql.clone(),
                params: query.bind(context)?,
                population: population.cloned(),
            },
            chart,
        })
    }

    /// Execute one prepared read as the caller under a fresh request id.
    async fn run(
        state: AnalyticsState,
        caller: Caller,
        read: ExecutedQuery,
        cancel: CancellationToken,
    ) -> ExecutionOutcome {
        let arguments = QueryArguments {
            sql: read.sql,
            params: read.params,
            deadline_ms: Some(READ_DEADLINE_MS),
            max_rows: MAX_RESULT_ROWS,
            max_bytes: DEFAULT_MAX_BYTES,
            population: read.population,
            profile: false,
        };
        let caller = Caller {
            request_id: RequestId::now_v7(),
            ..caller
        };
        match BoundedQuery::new(state)
            .run(caller, &arguments, &cancel)
            .await
        {
            Ok(result) => ExecutionOutcome::Populated { result },
            Err(error) => outcome_of(&error),
        }
    }

    /// Execute one query or chart. The resolved range binds only the
    /// query's declared range and bucket parameters.
    ///
    /// # Errors
    /// The read refusal for a saved target, `WYRD_ANALYTICS_400_INVALID_DEFINITION`
    /// for an invalid or dashboard target, and an internal error. Data
    /// refusals and failures are the execution's outcome, not an error.
    pub async fn execute(
        &self,
        request: ExecuteAnalyticsRequest,
    ) -> Result<AnalyticsExecution, WyrdErrorResponse> {
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let population = self
            .population(&mut conn, &request.selections, request.family)
            .await?;
        let version = population.as_ref().map(|(_, version)| version);
        let definition = match &request.target {
            ExecutionTarget::Definition(definition) => {
                definition.validate().map_err(WyrdError::from)?;
                definition.clone()
            }
            ExecutionTarget::Asset(reference) => {
                let (_, revision) = self
                    .load_at(
                        &mut conn,
                        reference.id.as_uuid(),
                        Some(reference.revision),
                        "analytics.execute",
                        version,
                    )
                    .await?;
                serde_json::from_value(revision.definition).map_err(internal)?
            }
        };
        let (query, chart) = match definition {
            AnalyticsDefinition::Query(query) => (query, None),
            AnalyticsDefinition::Chart(chart) => {
                let wanted = match &chart.query {
                    ChartQuery::Saved(reference) => BTreeSet::from([*reference]),
                    ChartQuery::Inline(_) => BTreeSet::new(),
                };
                let pins = self
                    .pins(&mut conn, &wanted, "analytics.execute", version)
                    .await?;
                (Self::chart_query(&chart, &pins)?, Some(chart))
            }
            AnalyticsDefinition::Dashboard(_) => {
                return Err(WyrdErrorResponse::from(
                    WyrdError::AnalyticsInvalidDefinition {
                        message: "run a dashboard through POST /analytics/dashboards/{id}/execute"
                            .to_owned(),
                        details: json!({ "field": "target" }),
                    },
                ));
            }
        };
        conn.commit().await.map_err(internal)?;
        let range = Self::range(
            &request.selections,
            &RangeSpec::Relative {
                last: DEFAULT_RANGE.to_owned(),
            },
            chrono::Utc::now(),
        )?;
        let context = BindingContext {
            range,
            environment: request.selections.environment.as_deref(),
            service: request.selections.service.as_deref(),
            variables: &request.selections.variables,
            defaults: BTreeMap::new(),
        };
        let population = population.map(|(population, _)| population);
        let prepared = Self::prepare(&query, chart, &context, population.as_ref());
        let (chart, executed, outcome) = match prepared {
            Ok(read) => {
                let cancel = CancellationToken::new();
                let _cancel_on_drop = cancel.clone().drop_guard();
                let outcome = Self::run(
                    self.state.clone(),
                    self.caller.clone(),
                    read.executed.clone(),
                    cancel,
                )
                .await;
                let outcome = conform(read.chart.as_ref(), outcome);
                (read.chart, Some(read.executed), outcome)
            }
            Err(error) => (
                None,
                None,
                ExecutionOutcome::Failed {
                    problem: error.problem(),
                },
            ),
        };
        Ok(AnalyticsExecution {
            range,
            bucket: range.bucket().to_owned(),
            chart,
            executed,
            outcome,
        })
    }

    /// Execute one dashboard revision's visible panels, answering the
    /// revision with its definition beside the panel outcomes.
    ///
    /// The revision is read once; see [`Self::run_groups`] for the reads.
    /// URL `variable_text` is typed by the revision's declarations here, so
    /// a page needs no separate definition read to type it.
    ///
    /// # Errors
    /// The dashboard read refusal, an undeclared or mistyped variable, and an
    /// internal error.
    pub async fn execute_dashboard(
        &self,
        id: Uuid,
        request: ExecuteDashboardRequest,
    ) -> Result<DashboardExecution, WyrdErrorResponse> {
        let now = chrono::Utc::now();
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let population = self
            .population(&mut conn, &request.selections, false)
            .await?;
        let version = population.as_ref().map(|(_, version)| version);
        let (loaded, revision) = self
            .load_at(
                &mut conn,
                id,
                request.revision,
                "analytics.dashboard.execute",
                version,
            )
            .await?;
        let asset = self.asset(&loaded, revision)?;
        let AnalyticsDefinition::Dashboard(dashboard) = &asset.definition else {
            return Err(WyrdErrorResponse::from(
                WyrdError::AnalyticsInvalidDefinition {
                    message: format!("analytics asset {id} is not a dashboard"),
                    details: json!({ "field": "id" }),
                },
            ));
        };
        let range = Self::range(&request.selections, &dashboard.default_range, now)?;
        let group = Group {
            dashboard,
            visible: request.panels.as_deref(),
            variables: Self::variables(dashboard, &request.selections, &request.variable_text)?,
            range,
        };
        let panels = self
            .run_groups(
                conn,
                &[group],
                &request.selections,
                population.as_ref().map(|(population, _)| population),
                version,
            )
            .await?
            .pop()
            .unwrap_or_default();
        Ok(DashboardExecution {
            dashboard: Some(AssetRevisionRef {
                id: asset.summary.id,
                revision: asset.revision,
            }),
            asset: Some(Box::new(asset)),
            family: None,
            range,
            bucket: range.bucket().to_owned(),
            panels,
        })
    }

    /// Execute unsaved dashboard definitions' panels together, as a page
    /// runs its built-in or Card-declared charts, with the Service family's
    /// most recently saved dashboard when `family` asks for it.
    ///
    /// Each definition is validated structurally and never stored; their
    /// panels run exactly as a saved dashboard's do, as the caller, with
    /// every saved chart they pin read-checked for the caller, under
    /// `definition`'s range. With `family` and no scope, every read is
    /// restricted to the `selections.service` name across versions. The
    /// family dashboard runs under its own default range unless the
    /// selections name one; it is absent when the family has none and
    /// refused, never omitted, when the caller cannot read it. Every read of
    /// the request shares one deduplication and concurrency bound.
    ///
    /// A Service preset reads that exact version once for its declared
    /// charts, then runs them as a family run of its name, with
    /// [`service_starters_definition`] when the family has no dashboard.
    ///
    /// # Errors
    /// `WYRD_ANALYTICS_400_INVALID_DEFINITION` for an invalid definition,
    /// `WYRD_SPEC_400_VALIDATION` for too many definitions, a panel id used
    /// twice, a preset with `batches`, `family` or a scope, a Service preset
    /// with another Service selected or more declared charts than one
    /// execution runs, or `family` without a scope or Service name, the
    /// Service read
    /// refusal of a scoped or family run, `WYRD_ANALYTICS_404_ASSET_NOT_FOUND`
    /// for an unreadable family dashboard, an undeclared or mistyped
    /// variable, and an internal error.
    pub async fn execute_dashboard_definition(
        &self,
        request: ExecuteDashboardDefinitionRequest,
    ) -> Result<DashboardExecution, WyrdErrorResponse> {
        let refused = |message: &str, field: &str| {
            WyrdErrorResponse::from(WyrdError::Validation {
                message: message.to_owned(),
                details: json!({ "field": field }),
            })
        };
        let mut service = None;
        let primary = match (request.definition, &request.preset) {
            (Some(def), None) => Some(def),
            (None, Some(DashboardPreset::HomeStarters)) => {
                Some(home_starters_definition(self.lifecycles()))
            }
            (None, Some(DashboardPreset::Service(scope))) => {
                service = Some(&scope.service_uid);
                None
            }
            (Some(_), Some(_)) => {
                return Err(refused(
                    "specify either `definition` or `preset`, not both",
                    "preset",
                ));
            }
            (None, None) => {
                return Err(refused(
                    "either `definition` or `preset` is required",
                    "definition",
                ));
            }
        };
        if request.preset.is_some()
            && let Some(field) = [
                (!request.batches.is_empty(), "batches"),
                (request.family, "family"),
                (request.selections.scope.is_some(), "selections.scope"),
                (
                    service.is_some() && request.selections.service.is_some(),
                    "selections.service",
                ),
            ]
            .into_iter()
            .find_map(|(given, field)| given.then_some(field))
        {
            return Err(refused(
                "a preset runs alone and chooses its own Service population",
                field,
            ));
        }
        let mut definitions = primary
            .into_iter()
            .chain(request.batches)
            .collect::<Vec<_>>();
        if definitions.len() > MAX_EXECUTION_DEFINITIONS {
            return Err(refused(
                "an execution runs at most 8 definitions, batches included",
                "batches",
            ));
        }
        let mut ids = BTreeSet::new();
        for definition in &definitions {
            definition.validate().map_err(WyrdError::from)?;
            if !definition
                .panels
                .iter()
                .all(|panel| ids.insert(panel.id.as_str()))
            {
                return Err(refused(
                    "panel ids are unique across the definition and its batches",
                    "batches",
                ));
            }
        }
        let now = chrono::Utc::now();
        let mut selections = request.selections;
        if let Some(DashboardPreset::HomeStarters) = request.preset {
            // Its charts are built in and it names no Service, so nothing it
            // runs is stored in PostgreSQL.
            let dashboard = &definitions[0];
            let range = Self::range(&selections, &dashboard.default_range, now)?;
            let group = Group {
                dashboard,
                visible: None,
                variables: Self::variables(dashboard, &selections, &BTreeMap::new())?,
                range,
            };
            let (charts, queries) = (SavedCharts::new(), Pins::new());
            let runs = self
                .run_panels(&[group], &selections, None, &charts, &queries)
                .await?;
            return Ok(DashboardExecution {
                dashboard: None,
                asset: None,
                family: None,
                range,
                bucket: range.bucket().to_owned(),
                panels: runs.into_iter().flatten().collect(),
            });
        }
        let mut conn = tenant_conn(&self.state.postgres, self.caller).await?;
        let mut starters = None;
        if let Some(uid) = service {
            let (spec, reference) = self
                .service(&mut conn, uid, "analytics.dashboard.execute")
                .await?;
            definitions = declared_definitions(spec.charts);
            if definitions.len() > MAX_EXECUTION_DEFINITIONS {
                return Err(refused(
                    "a Service execution runs at most 192 declared charts",
                    "preset",
                ));
            }
            selections.service = Some(reference.name.as_str().to_owned());
            selections.range.get_or_insert_with(|| RangeSpec::Relative {
                last: FAMILY_DASHBOARD_RANGE.to_owned(),
            });
            starters = Some(service_starters_definition(self.lifecycles()));
        }
        let in_family = request.family || service.is_some();
        let population = self.population(&mut conn, &selections, in_family).await?;
        let version = population.as_ref().map(|(_, version)| version);
        let family = match population.as_ref().filter(|_| in_family) {
            Some((population, version)) => {
                let name = match population {
                    ResolvedPopulation::Exact { service, .. } => service.name.as_str(),
                    ResolvedPopulation::Family { service_name } => service_name.as_str(),
                };
                match latest_family_dashboard(&mut conn, name)
                    .await
                    .map_err(internal)?
                {
                    // An unreadable family dashboard is refused, never
                    // replaced by the starters it customizes.
                    Some(row) => {
                        let revision = row
                            .pinned()
                            .ok_or_else(|| internal("a dashboard has no current revision"))?;
                        let loaded = self.admit(
                            row.asset.id,
                            Some(row.asset),
                            "analytics.dashboard.execute",
                            Some(version),
                        )?;
                        Some(self.asset(&loaded, revision)?)
                    }
                    None => None,
                }
            }
            None => None,
        };
        let range = Self::range(&selections, &definitions[0].default_range, now)?;
        let mut groups = definitions
            .iter()
            .map(|dashboard| {
                Ok(Group {
                    dashboard,
                    visible: None,
                    variables: Self::variables(dashboard, &selections, &BTreeMap::new())?,
                    range,
                })
            })
            .collect::<Result<Vec<_>, WyrdErrorResponse>>()?;
        let family_dashboard = match family.as_ref().map(|asset| &asset.definition) {
            Some(AnalyticsDefinition::Dashboard(dashboard)) => Some(dashboard),
            Some(_) => return Err(internal("a dashboard row holds another definition")),
            None => starters.as_ref(),
        };
        let family_range = family_dashboard
            .map(|dashboard| Self::range(&selections, &dashboard.default_range, now))
            .transpose()?;
        if let (Some(dashboard), Some(range)) = (family_dashboard, family_range) {
            groups.push(Group {
                dashboard,
                visible: None,
                variables: Self::variables(dashboard, &selections, &BTreeMap::new())?,
                range,
            });
        }
        let mut runs = self
            .run_groups(
                conn,
                &groups,
                &selections,
                population.as_ref().map(|(population, _)| population),
                version,
            )
            .await?;
        let family = family_range.map(|range| {
            Box::new(DashboardExecution {
                dashboard: family.as_ref().map(|asset| AssetRevisionRef {
                    id: asset.summary.id,
                    revision: asset.revision,
                }),
                asset: family.map(Box::new),
                family: None,
                range,
                bucket: range.bucket().to_owned(),
                panels: runs.pop().unwrap_or_default(),
            })
        });
        Ok(DashboardExecution {
            dashboard: None,
            asset: None,
            family,
            range,
            bucket: range.bucket().to_owned(),
            panels: runs.into_iter().flatten().collect(),
        })
    }

    /// Run each group's panels (only its `visible` ones when given) and
    /// commit `conn` before any read starts, answering each group's panel
    /// executions in group order.
    ///
    /// Every distinct saved chart pin across the groups is read in one
    /// statement and every distinct saved query those charts pin in one
    /// more; at most [`MAX_CONCURRENT_PANEL_READS`] reads run at once across
    /// every group; identical reads run once; each panel's refusal or
    /// failure is its own outcome. Dropping the future cancels every read
    /// still running.
    ///
    /// # Errors
    /// An internal error when the pins cannot be read or a read produced no
    /// outcome. A pin that cannot be drawn fails only the panels using it.
    async fn run_groups(
        &self,
        mut conn: TenantConn<'_>,
        groups: &[Group<'_>],
        selections: &ExecutionSelections,
        population: Option<&ResolvedPopulation>,
        version: Option<&CardPermissionScope>,
    ) -> Result<Vec<Vec<PanelExecution>>, WyrdErrorResponse> {
        let wanted = groups
            .iter()
            .flat_map(Group::shown)
            .filter_map(|panel| match &panel.chart {
                PanelChart::Saved(reference) => Some(*reference),
                PanelChart::Inline(_) => None,
            })
            .collect();
        let pins = self
            .pins(&mut conn, &wanted, "analytics.dashboard.execute", version)
            .await?;
        let mut charts = SavedCharts::new();
        for (reference, pin) in pins {
            let chart = pin.and_then(|Pinned { revision, .. }| {
                let revision = revision.ok_or_else(|| not_found(reference.id.as_uuid()).0)?;
                match serde_json::from_value(revision.definition)
                    .map_err(|error| internal(error).0)?
                {
                    AnalyticsDefinition::Chart(definition) => Ok((definition, revision.title)),
                    _ => Err(internal("a panel pins a revision that is not a chart").0),
                }
            });
            charts.insert(reference, chart);
        }
        let queried = groups
            .iter()
            .flat_map(Group::shown)
            .filter_map(|panel| chart_of(panel, &charts).ok())
            .filter_map(|(chart, _)| match chart.query {
                ChartQuery::Saved(reference) => Some(reference),
                ChartQuery::Inline(_) => None,
            })
            .collect();
        let queries = self
            .pins(&mut conn, &queried, "analytics.dashboard.execute", version)
            .await?;
        conn.commit().await.map_err(internal)?;
        self.run_panels(groups, selections, population, &charts, &queries)
            .await
    }

    /// Run each group's panels over the saved `charts` and `queries` they pin,
    /// answering each group's panel executions in group order. It reads
    /// nothing from PostgreSQL itself.
    ///
    /// # Errors
    /// An internal error when a read produced no outcome. A panel whose chart
    /// or query was refused fails alone.
    async fn run_panels(
        &self,
        groups: &[Group<'_>],
        selections: &ExecutionSelections,
        population: Option<&ResolvedPopulation>,
        charts: &SavedCharts,
        queries: &Pins,
    ) -> Result<Vec<Vec<PanelExecution>>, WyrdErrorResponse> {
        // Identical reads share one slot of `unique`, and each panel keeps its
        // read's slot.
        let mut unique: Vec<ExecutedQuery> = Vec::new();
        let mut slot_of: HashMap<String, usize> = HashMap::new();
        let mut prepared: Vec<Vec<PreparedPanel>> = Vec::new();
        for group in groups {
            let context = BindingContext {
                range: group.range,
                environment: selections.environment.as_deref(),
                service: selections.service.as_deref(),
                variables: &group.variables,
                defaults: group
                    .dashboard
                    .variables
                    .iter()
                    .map(|variable| (variable.name.as_str(), variable.default.as_ref()))
                    .collect(),
            };
            prepared.push(
                group
                    .shown()
                    .map(|panel| match chart_of(panel, charts) {
                        Ok((chart, title)) => {
                            let read = Self::chart_query(&chart, queries)
                                .map_err(|refused| refused.0)
                                .and_then(|query| {
                                    Self::prepare(&query, Some(chart), &context, population)
                                })
                                .and_then(|read| {
                                    let key = serde_json::to_string(&read.executed)
                                        .map_err(|error| internal(error).0)?;
                                    let slot = *slot_of.entry(key).or_insert_with(|| {
                                        unique.push(read.executed.clone());
                                        unique.len() - 1
                                    });
                                    Ok((read, slot))
                                });
                            (panel.id.clone(), title, read)
                        }
                        Err(refused) => (panel.id.clone(), panel.title.clone(), Err(refused)),
                    })
                    .collect(),
            );
        }

        let cancel = CancellationToken::new();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let outcomes = run_bounded(unique, |read| {
            Self::run(
                self.state.clone(),
                self.caller.clone(),
                read,
                cancel.clone(),
            )
        })
        .await;
        prepared
            .into_iter()
            .map(|panels| {
                panels
                    .into_iter()
                    .map(|(id, title, read)| {
                        Ok(match read {
                            Ok((read, slot)) => {
                                let outcome = outcomes[slot]
                                    .clone()
                                    .ok_or_else(|| internal("a panel read produced no outcome"))?;
                                PanelExecution {
                                    id,
                                    title,
                                    outcome: conform(read.chart.as_ref(), outcome),
                                    chart: read.chart,
                                    executed: Some(read.executed),
                                }
                            }
                            Err(error) => PanelExecution {
                                id,
                                title,
                                chart: None,
                                executed: None,
                                outcome: outcome_of(&error),
                            },
                        })
                    })
                    .collect()
            })
            .collect()
    }
}

/// Built-in Home starter dashboard: operations across all named Services, and
/// completed verifications by verdict, each execution counted once by the
/// result its lineage selected, read from the store's published `lifecycles`
/// when it has them.
fn home_starters_definition(lifecycles: bool) -> DashboardDefinition {
    let range_params = || {
        vec![
            ParameterBinding::RangeStart,
            ParameterBinding::RangeEnd,
            ParameterBinding::Bucket,
        ]
    };
    let ops_sql = format!(
        "SELECT date_bin($3::interval, start_time_unix_nano, $1::timestamptz) AS at, \
                count(*) AS operations \
         FROM bifrost.traces.spans \
         WHERE start_time_unix_nano >= $1::timestamptz \
           AND start_time_unix_nano < $2::timestamptz \
           AND {NAMED_OPERATIONS_PREDICATE} \
         GROUP BY 1 ORDER BY at"
    );
    let outcomes_sql = format!(
        "{} SELECT date_bin($3::interval, ended_at, $1::timestamptz) AS at, \
                verdict, count(*) AS executions \
         FROM selected_results GROUP BY 1, 2 ORDER BY at, verdict",
        ExecutionSelection::completed_range("$1", "$2")
            .over_lifecycles(lifecycles)
            .cte_sql()
    );
    DashboardDefinition {
        default_range: RangeSpec::Relative {
            last: "6h".to_owned(),
        },
        variables: Vec::new(),
        panels: vec![
            DashboardPanel {
                id: "operations".to_owned(),
                title: Some("Service operations · per bucket".to_owned()),
                layout: PanelLayout {
                    x: 0,
                    y: 0,
                    w: 6,
                    h: 6,
                },
                chart: PanelChart::Inline(ChartDefinition {
                    visualization: Visualization::Timeseries {
                        x: "at".to_owned(),
                        y: vec!["operations".to_owned()],
                        series: None,
                        mark: None,
                    },
                    unit: None,
                    query: ChartQuery::Inline(QueryDefinition {
                        sql: ops_sql,
                        parameters: range_params(),
                    }),
                }),
            },
            DashboardPanel {
                id: "outcomes".to_owned(),
                title: Some("Completed verifications · by verdict".to_owned()),
                layout: PanelLayout {
                    x: 6,
                    y: 0,
                    w: 6,
                    h: 6,
                },
                chart: PanelChart::Inline(ChartDefinition {
                    visualization: Visualization::Timeseries {
                        x: "at".to_owned(),
                        y: vec!["executions".to_owned()],
                        series: Some("verdict".to_owned()),
                        mark: Some(TimeseriesMark::Bar),
                    },
                    unit: None,
                    query: ChartQuery::Inline(QueryDefinition {
                        sql: outcomes_sql,
                        parameters: range_params(),
                    }),
                }),
            },
        ],
    }
}

/// Panel `index` of a two-column grid of half-width charts.
fn half_width(index: usize) -> PanelLayout {
    // A definition holds at most 24 panels, so the row always fits.
    let row = u32::try_from(index / 2).unwrap_or(u32::MAX / 6);
    PanelLayout {
        x: if index.is_multiple_of(2) { 0 } else { 6 },
        y: row * 6,
        w: 6,
        h: 6,
    }
}

/// The definitions that run every chart a Service version declares, in order,
/// at most [`MAX_DASHBOARD_PANELS`] panels each; one empty definition when it
/// declares none.
fn declared_definitions(charts: Vec<DeclaredChart>) -> Vec<DashboardDefinition> {
    let mut definitions = vec![Vec::new()];
    for (index, declared) in charts.into_iter().enumerate() {
        let place = index % MAX_DASHBOARD_PANELS;
        if index > 0 && place == 0 {
            definitions.push(Vec::new());
        }
        if let Some(panels) = definitions.last_mut() {
            panels.push(DashboardPanel {
                id: declared.name,
                title: Some(declared.title),
                layout: half_width(place),
                chart: PanelChart::Inline(declared.chart),
            });
        }
    }
    definitions.into_iter().map(service_dashboard).collect()
}

/// `panels` as one unsaved dashboard on the Service charts' default range.
fn service_dashboard(panels: Vec<DashboardPanel>) -> DashboardDefinition {
    DashboardDefinition {
        default_range: RangeSpec::Relative {
            last: FAMILY_DASHBOARD_RANGE.to_owned(),
        },
        variables: Vec::new(),
        panels,
    }
}

/// The four charts a Service family starts with until it saves its own
/// dashboard: operation rate, ERROR share and duration over one operation
/// population (server and consumer spans, and roots), and selected
/// verification results by verdict and completion time. The execution's
/// family population restricts every scan to the Service name, and an empty
/// bucket has no row, so a missing percentile is never zero. Results are read
/// from the store's published `lifecycles` when it has them.
fn service_starters_definition(lifecycles: bool) -> DashboardDefinition {
    let operations = |columns: &str| {
        format!(
            "SELECT date_bin($3::interval, start_time_unix_nano, $1::timestamptz) AS at, \
                    {columns} \
             FROM bifrost.traces.spans \
             WHERE start_time_unix_nano >= $1::timestamptz \
               AND start_time_unix_nano < $2::timestamptz \
               AND (kind IN (2, 5) OR parent_span_id IS NULL) \
             GROUP BY 1 ORDER BY at"
        )
    };
    let outcomes = format!(
        "{} SELECT date_bin($3::interval, ended_at, $1::timestamptz) AS at, \
                verdict, count(*) AS executions \
         FROM selected_results GROUP BY 1, 2 ORDER BY at, verdict",
        ExecutionSelection::completed_range("$1", "$2")
            .over_lifecycles(lifecycles)
            .cte_sql()
    );
    let panel = |index: usize, id: &str, title: &str, sql: String, y: &[&str], unit: &str| {
        let by_verdict = unit.is_empty();
        DashboardPanel {
            id: id.to_owned(),
            title: Some(title.to_owned()),
            layout: half_width(index),
            chart: PanelChart::Inline(ChartDefinition {
                visualization: Visualization::Timeseries {
                    x: "at".to_owned(),
                    y: y.iter().map(|&column| column.to_owned()).collect(),
                    series: by_verdict.then(|| "verdict".to_owned()),
                    mark: by_verdict.then_some(TimeseriesMark::Bar),
                },
                unit: (!unit.is_empty()).then(|| unit.to_owned()),
                query: ChartQuery::Inline(QueryDefinition {
                    sql,
                    parameters: vec![
                        ParameterBinding::RangeStart,
                        ParameterBinding::RangeEnd,
                        ParameterBinding::Bucket,
                    ],
                }),
            }),
        }
    };
    service_dashboard(vec![
        panel(
            0,
            "operations",
            "Operations · per second",
            operations("count(*) / EXTRACT(EPOCH FROM $3::interval) AS operations_per_second"),
            &["operations_per_second"],
            "ops/s",
        ),
        panel(
            1,
            "errors",
            "Errors · % of operations",
            operations(
                "100.0 * count(*) FILTER (WHERE status_code = 2) / count(*) AS error_rate_percent",
            ),
            &["error_rate_percent"],
            "%",
        ),
        panel(
            2,
            "duration",
            "Duration · p50, p95, p99",
            operations(
                "approx_percentile_cont(duration_nano, 0.50) / 1e6 AS p50_ms, \
                 approx_percentile_cont(duration_nano, 0.95) / 1e6 AS p95_ms, \
                 approx_percentile_cont(duration_nano, 0.99) / 1e6 AS p99_ms",
            ),
            &["p50_ms", "p95_ms", "p99_ms"],
            "ms",
        ),
        // The one panel drawn as bars by verdict; a count has no unit.
        panel(
            3,
            "verification",
            "Verification outcomes · by completion",
            outcomes,
            &["executions"],
            "",
        ),
    ])
}

/// Run every read with at most [`MAX_CONCURRENT_PANEL_READS`] in flight,
/// returning each outcome in its read's slot.
async fn run_bounded<R, F, Fut>(reads: Vec<R>, run: F) -> Vec<Option<ExecutionOutcome>>
where
    F: Fn(R) -> Fut,
    Fut: Future<Output = ExecutionOutcome>,
{
    let mut outcomes = vec![None; reads.len()];
    let mut running = stream::iter(reads.into_iter().enumerate().map(|(slot, read)| {
        let outcome = run(read);
        async move { (slot, outcome.await) }
    }))
    .buffer_unordered(MAX_CONCURRENT_PANEL_READS);
    while let Some((slot, outcome)) = running.next().await {
        outcomes[slot] = Some(outcome);
    }
    outcomes
}

/// The asset kind a stored row names.
///
/// # Errors
/// An internal error for a kind outside the wire contract.
fn kind_of(kind: &str) -> Result<AnalyticsAssetKind, WyrdErrorResponse> {
    serde_json::from_value(Value::String(kind.to_owned())).map_err(internal)
}

/// Classify one read error: authorization refusals are `denied`, every
/// other error `failed`.
fn outcome_of(error: &WyrdError) -> ExecutionOutcome {
    let problem = error.problem();
    if matches!(problem.status, 401 | 403 | 404)
        && problem.code != "WYRD_REGISTRY_404_CARD_NOT_FOUND"
    {
        ExecutionOutcome::Denied { problem }
    } else {
        ExecutionOutcome::Failed { problem }
    }
}

/// Report a populated result that no longer fits the chart's shape as schema
/// drift, keeping the stored definition. The rules are the shared chart
/// renderer's: a time-series `x` is temporal, every `y` numeric, a `series`
/// or bar `x` text, and a stat reads one numeric value from at most one row
/// (its only column when it names no `y`). A missing column is drift too.
fn conform(chart: Option<&ChartDefinition>, outcome: ExecutionOutcome) -> ExecutionOutcome {
    use wyrd_spec::analytics::Visualization;

    let (Some(chart), ExecutionOutcome::Populated { result }) = (chart, &outcome) else {
        return outcome;
    };
    let columns = result
        .get("columns")
        .and_then(Value::as_array)
        .map(|columns| {
            columns
                .iter()
                .filter_map(|column| {
                    let name = column.get("name").and_then(Value::as_str)?;
                    Some((
                        name,
                        column
                            .get("data_type")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                    ))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let rows = result
        .get("rows")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let temporal = |kind: &str| kind.starts_with("Timestamp") || kind.starts_with("Date");
    let numeric = |kind: &str| {
        ["Int", "UInt", "Float", "Decimal"]
            .iter()
            .any(|prefix| kind.starts_with(prefix))
    };
    let text = |kind: &str| matches!(kind, "Utf8" | "LargeUtf8" | "Utf8View");
    let mut problems = Vec::new();
    // The first column of a name is the one the chart draws.
    let mut need = |name: &str, fits: &dyn Fn(&str) -> bool, role: &str| match columns
        .iter()
        .find(|(column, _)| *column == name)
    {
        None => problems.push(format!("{role} column {name:?} is not in the result")),
        Some((_, kind)) if !fits(kind) => {
            problems.push(format!("{role} column {name:?} is {kind}"));
        }
        Some(_) => {}
    };
    match &chart.visualization {
        Visualization::Timeseries { x, y, series, .. } => {
            need(x, &temporal, "x");
            for y in y {
                need(y, &numeric, "y");
            }
            if let Some(series) = series {
                need(series, &text, "series");
            }
        }
        Visualization::Bar { x, y } => {
            need(x, &text, "x");
            for y in y {
                need(y, &numeric, "y");
            }
        }
        Visualization::Stat { y } => {
            match (y, columns.as_slice()) {
                (Some(y), _) => need(y, &numeric, "y"),
                (None, [(only, _)]) => need(only, &numeric, "y"),
                (None, all) => problems.push(format!(
                    "a stat reads one numeric column; the result has {}",
                    all.len()
                )),
            }
            if rows > 1 {
                problems.push(format!("a stat reads one row; the result has {rows}"));
            }
        }
        Visualization::Table => {}
    }
    if problems.is_empty() {
        outcome
    } else {
        ExecutionOutcome::SchemaMismatch { problems }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Proves every built-in starter statement passes the checks every saved
    /// query passes.
    ///
    /// # Panics
    /// Panics when a starter definition or its SQL is refused.
    #[test]
    fn built_in_starters_are_valid_dashboards() {
        let built_in = [false, true].map(|lifecycles| {
            [
                home_starters_definition(lifecycles),
                service_starters_definition(lifecycles),
            ]
        });
        let built_in = built_in.concat();
        for starters in &built_in {
            starters.validate().expect("valid definition");
        }
        for panel in built_in.iter().flat_map(|starters| &starters.panels) {
            let PanelChart::Inline(chart) = &panel.chart else {
                panic!("a starter panel is inline");
            };
            let ChartQuery::Inline(query) = &chart.query else {
                panic!("a starter query is inline");
            };
            crate::query::floor::validate_query_sql(&query.sql).expect("admitted SQL");
        }
    }

    /// A timeseries chart over `t` drawing `y`.
    fn chart(y: &str) -> ChartDefinition {
        ChartDefinition {
            visualization: wyrd_spec::analytics::Visualization::Timeseries {
                x: "t".into(),
                y: vec![y.into()],
                series: None,
                mark: None,
            },
            unit: None,
            query: ChartQuery::Inline(QueryDefinition {
                sql: "SELECT 1".into(),
                parameters: vec![],
            }),
        }
    }

    /// Builds a populated outcome with `columns` as `(name, data_type)` and
    /// `rows` empty rows.
    fn populated(columns: &[(&str, &str)], rows: usize) -> ExecutionOutcome {
        let columns: Vec<Value> = columns
            .iter()
            .map(|(name, kind)| json!({"name": name, "data_type": kind}))
            .collect();
        ExecutionOutcome::Populated {
            result: json!({"columns": columns, "rows": vec![json!([]); rows], "terminal": {}}),
        }
    }

    /// Returns the drift problems `conform` reports, or none when the result
    /// still fits.
    fn drift(chart: &ChartDefinition, outcome: ExecutionOutcome) -> Vec<String> {
        match conform(Some(chart), outcome) {
            ExecutionOutcome::SchemaMismatch { problems } => problems,
            _ => Vec::new(),
        }
    }

    /// Proves a result missing a chart column, or holding a same-name column
    /// of the wrong type, is drift; a multirow stat is drift; a fitting result
    /// stays populated; and a query without a chart is never checked.
    ///
    /// # Panics
    /// Panics when the classification differs.
    #[test]
    fn schema_drift_is_reported_without_touching_the_definition() {
        const AT: &str = "Timestamp(Microsecond, Some(\"UTC\"))";
        assert!(drift(&chart("n"), populated(&[("t", AT), ("n", "Int64")], 2)).is_empty());
        assert_eq!(
            drift(&chart("p95"), populated(&[("t", AT), ("n", "Int64")], 0)),
            vec!["y column \"p95\" is not in the result"]
        );
        assert_eq!(
            drift(&chart("n"), populated(&[("t", "Utf8"), ("n", "Utf8")], 1)),
            vec!["x column \"t\" is Utf8", "y column \"n\" is Utf8"]
        );
        let stat = |y: Option<&str>| ChartDefinition {
            visualization: wyrd_spec::analytics::Visualization::Stat {
                y: y.map(Into::into),
            },
            ..chart("n")
        };
        assert!(drift(&stat(None), populated(&[("n", "Float64")], 1)).is_empty());
        assert_eq!(
            drift(&stat(Some("n")), populated(&[("n", "Int64")], 3)),
            vec!["a stat reads one row; the result has 3"]
        );
        assert_eq!(
            drift(&stat(None), populated(&[("n", "Utf8")], 1)),
            vec!["y column \"n\" is Utf8"]
        );
        assert!(matches!(
            conform(None, populated(&[("t", "Utf8")], 1)),
            ExecutionOutcome::Populated { .. }
        ));
    }

    /// Proves data refusals are `denied` and other failures `failed`.
    ///
    /// # Panics
    /// Panics when the classification differs.
    #[test]
    fn read_errors_classify_by_status() {
        let forbidden: WyrdError = wyrd_spec::vala::BifrostError::QueryForbidden.into();
        assert!(matches!(
            outcome_of(&forbidden),
            ExecutionOutcome::Denied { .. }
        ));
        let unsupported: WyrdError =
            wyrd_spec::vala::BifrostError::QueryPopulationUnsupported.into();
        assert!(matches!(
            outcome_of(&unsupported),
            ExecutionOutcome::Failed { .. }
        ));
    }

    /// Proves a dashboard never has more than
    /// [`MAX_CONCURRENT_PANEL_READS`] reads in flight, still runs every read,
    /// and returns each outcome in its own slot.
    ///
    /// # Panics
    /// Panics when more reads overlap, a read is skipped, or an outcome lands
    /// in another slot.
    #[tokio::test(flavor = "current_thread")]
    async fn panel_reads_never_exceed_the_concurrency_cap() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let in_flight = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let reads: Vec<usize> = (0..MAX_CONCURRENT_PANEL_READS * 3).collect();
        let outcomes = run_bounded(reads, |read| {
            let (in_flight, peak) = (&in_flight, &peak);
            async move {
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                in_flight.fetch_sub(1, Ordering::SeqCst);
                ExecutionOutcome::Populated {
                    result: json!({ "read": read }),
                }
            }
        })
        .await;
        assert_eq!(peak.load(Ordering::SeqCst), MAX_CONCURRENT_PANEL_READS);
        for (slot, outcome) in outcomes.iter().enumerate() {
            assert!(
                matches!(outcome, Some(ExecutionOutcome::Populated { result }) if result["read"] == slot),
                "slot {slot}: {outcome:?}"
            );
        }
    }
}
