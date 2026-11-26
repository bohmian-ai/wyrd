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
use wyrd_runtime::{Action, CardPermissionScope, Permission, PermissionScope, Resource};
use wyrd_spec::analytics::{
    AccessLevel, AnalyticsAsset, AnalyticsAssetKind, AnalyticsAssetList, AnalyticsAssetQuery,
    AnalyticsAssetSummary, AnalyticsAssociation, AnalyticsDefinition, AnalyticsExecution,
    AssetAccess, AssetAccessGrant, AssetAccessList, AssetProvenance, AssetReference,
    AssetReferenceList, AssetRevisionList, AssetRevisionRef, AssetRevisionSummary, BindingContext,
    ChartDefinition, ChartQuery, CopyAnalyticsAssetRequest, CreateAnalyticsAssetRequest,
    DashboardDefinition, DashboardExecution, DefinitionError, ExecuteAnalyticsRequest,
    ExecuteDashboardDefinitionRequest, ExecuteDashboardRequest, ExecutedQuery, ExecutionOutcome,
    ExecutionSelections, ExecutionTarget, GrantAssetAccessRequest, ListAnalyticsAssetsQuery,
    MAX_CONCURRENT_PANEL_READS, MAX_RESULT_ROWS, PanelChart, PanelExecution, QueryDefinition,
    RangeSpec, ResolvedPopulation, ResolvedRange, SetMaintainerRequest,
    UpdateAnalyticsAssetRequest, validate_text,
};
use wyrd_spec::auth::{BindingSubject, PrincipalId, RoleSource};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{AnalyticsAssetId, CardName, CardUid, RoleBindingId};
use wyrd_spec::reference::{CardRef, Ref};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::AuditOutcome;
use wyrd_sql::TenantConn;
use wyrd_sql::queries::analytics::{
    AnalyticsAssetRow, AnalyticsRevisionRow, NewAsset, NewRevision, analytics_asset,
    analytics_asset_query, analytics_referencing, analytics_revision, analytics_revisions,
    append_revision, archive_analytics_asset, insert_asset, list_analytics_assets,
    set_analytics_maintainer,
};
use wyrd_sql::queries::auth::{
    advance_authorization_revision, delete_role_binding, insert_role_binding, list_role_bindings,
    role_by_name,
};
use wyrd_sql::queries::cards::get_card_by_uid;

use crate::audit;
use crate::components::auth::Caller;
use crate::components::principals::access::{account_kinds, binding_view, subject_columns};
use crate::components::principals::routes::{require_assignable, tenant_conn};
use crate::http::error::{WyrdErrorResponse, internal_failure};
use crate::query::collect::{BoundedQuery, DEFAULT_MAX_BYTES, QueryArguments};
use crate::state::AppState;

/// Deadline of one chart or panel read.
const READ_DEADLINE_MS: u32 = 30_000;

/// Most assets one list returns.
const MAX_LISTED: usize = 500;

/// Range of an execution that names none and has no dashboard default.
const DEFAULT_RANGE: &str = "1h";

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
        scope: PermissionScope::Analytics(AnalyticsAssetId::new(id).map_err(internal)?),
    })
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

/// One loaded asset with the caller's decided access.
struct Loaded {
    /// The stored asset.
    row: AnalyticsAssetRow,
    /// Decoded association.
    association: Option<AnalyticsAssociation>,
    /// The caller's access.
    access: AssetAccess,
}

/// One chart or query read, before execution.
#[derive(Clone)]
struct PreparedRead {
    /// Chart drawn, if any.
    chart: Option<ChartDefinition>,
    /// Query run.
    executed: ExecutedQuery,
}

/// Saved analytics for one verified caller.
pub(crate) struct Analytics<'a> {
    /// Server state.
    state: &'a AppState,
    /// The verified caller every decision is made for.
    caller: &'a Caller,
}

impl<'a> Analytics<'a> {
    /// Bind saved analytics to one caller.
    pub(crate) const fn new(state: &'a AppState, caller: &'a Caller) -> Self {
        Self { state, caller }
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
        row: &AnalyticsAssetRow,
        association: Option<&AnalyticsAssociation>,
        version: Option<&CardPermissionScope>,
    ) -> Result<AssetAccess, WyrdErrorResponse> {
        let grant = |action| on_asset(action, row.id).map(|required| self.holds(&required));
        let maintainer = row.maintainer == self.me();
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
        let resource = format!("analytics/{id}");
        let required = on_asset(Action::Read, id)?.to_string();
        let Some(row) = analytics_asset(conn, id).await.map_err(internal)? else {
            self.record(operation, &resource, &required, false);
            return Err(not_found(id));
        };
        let association = row
            .service_family
            .as_deref()
            .map(|name| {
                CardName::new(name).map(|name| AnalyticsAssociation::ServiceFamily { name })
            })
            .transpose()
            .map_err(internal)?;
        let access = self.access(&row, association.as_ref(), version)?;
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

    /// Read one revision of a loaded asset, its current one when `revision`
    /// is `None`.
    ///
    /// # Errors
    /// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` for a missing revision and an
    /// internal error.
    async fn revision_of(
        conn: &mut TenantConn<'_>,
        loaded: &Loaded,
        revision: Option<u32>,
    ) -> Result<AnalyticsRevisionRow, WyrdErrorResponse> {
        let number = revision.map_or(Ok(loaded.row.current_revision), stored)?;
        analytics_revision(conn, loaded.row.id, number)
            .await
            .map_err(internal)?
            .ok_or_else(|| not_found(loaded.row.id))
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
    /// `kept` counts the placements of each archived revision the base
    /// revision already holds; an update may keep that many, a create or
    /// copy passes it empty. Returns the distinct pins to record.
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
    ) -> Result<Vec<(Uuid, i32)>, WyrdErrorResponse> {
        let mut pins = BTreeSet::new();
        for (reference, kind) in definition.references() {
            let id = reference.id.as_uuid();
            let revision = stored(reference.revision)?;
            let target = self
                .load(conn, id, "analytics.asset.reference", None)
                .await?;
            if kind_of(&target.row.kind)? != kind
                || analytics_revision(conn, id, revision)
                    .await
                    .map_err(internal)?
                    .is_none()
            {
                return Err(WyrdErrorResponse::from(
                    WyrdError::AnalyticsInvalidDefinition {
                        message: format!(
                            "reference {id} revision {revision} is not a {} revision",
                            kind.as_str()
                        ),
                        details: json!({ "field": "references", "id": id, "revision": revision }),
                    },
                ));
            }
            // Each existing placement of an archived pin is retained once; a further one is new.
            let retained = kept
                .get_mut(&(id, revision))
                .filter(|count| **count > 0)
                .map(|count| *count -= 1)
                .is_some();
            if target.row.archived_at.is_some() && !retained {
                return Err(WyrdErrorResponse::from(WyrdError::AnalyticsAssetArchived {
                    message: format!("analytics asset {id} is archived"),
                    details: json!({ "id": id }),
                }));
            }
            if association.is_some() && target.association.as_ref() != association {
                return Err(WyrdErrorResponse::from(WyrdError::AnalyticsPrivateDependency {
                    message: "a Service-associated asset can reference only assets of the same Service family".to_owned(),
                    details: json!({ "dependencies": [id] }),
                }));
            }
            pins.insert((id, revision));
        }
        Ok(pins.into_iter().collect())
    }

    /// Refuse a Service-associated definition whose query reads a source the
    /// Service population cannot restrict.
    ///
    /// Each inline query, and a chart's pinned saved query, is planned as an
    /// `EXPLAIN` under a Service population, as the caller and without
    /// reading any row. Only the population refusal blocks the save: a query
    /// the caller cannot plan for another reason (unbound variable, missing
    /// table authority) is still saved structurally, and its Service-scoped
    /// execution refuses an unrestrictable scan in the same planner.
    ///
    /// # Errors
    /// `WYRD_VALA_400_QUERY_POPULATION_UNSUPPORTED` for a scan with no
    /// population column; a pinned query's read refusal; an internal error.
    async fn check_population_support(
        &self,
        conn: &mut TenantConn<'_>,
        definition: &AnalyticsDefinition,
        association: Option<&AnalyticsAssociation>,
    ) -> Result<(), WyrdErrorResponse> {
        let Some(AnalyticsAssociation::ServiceFamily { name }) = association else {
            return Ok(());
        };
        let queries = match definition {
            AnalyticsDefinition::Query(query) => vec![query.clone()],
            AnalyticsDefinition::Chart(chart) => vec![self.chart_query(conn, chart, None).await?],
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
        // The planner only tests each scan for a population column, so any
        // exact UID stands in for the family's versions.
        let population = ResolvedPopulation {
            service: CardRef {
                kind: CardKind::Service,
                name: name.clone(),
                version: wyrd_semver::VersionBlock::parse("0.0.0").map_err(internal)?,
                uid: None,
            },
            service_uid: CardUid::from_uuid(Uuid::now_v7()).map_err(internal)?,
            component_uids: Vec::new(),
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
        for query in queries {
            let Ok(params) = query.bind(&context) else {
                continue;
            };
            let outcome = Self::run(
                self.state.clone(),
                self.caller.clone(),
                ExecutedQuery {
                    sql: format!("EXPLAIN {}", query.sql),
                    params,
                    population: Some(population.clone()),
                },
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

    /// List assets the caller may read.
    ///
    /// # Errors
    /// An internal error when the read fails.
    pub(crate) async fn list(
        &self,
        query: &ListAnalyticsAssetsQuery,
    ) -> Result<AnalyticsAssetList, WyrdErrorResponse> {
        let mut conn = tenant_conn(self.state, self.caller).await?;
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
        let rows = list_analytics_assets(
            &mut conn,
            query.kind.map(AnalyticsAssetKind::as_str),
            family.map(CardName::as_str),
            query.include_archived,
        )
        .await
        .map_err(internal)?;
        conn.commit().await.map_err(internal)?;
        let mut assets = Vec::new();
        for row in rows {
            let association = row
                .service_family
                .as_deref()
                .and_then(|name| CardName::new(name).ok())
                .map(|name| AnalyticsAssociation::ServiceFamily { name });
            let access = self.access(&row, association.as_ref(), viewed.as_ref())?;
            if access.read {
                assets.push(self.summary(&Loaded {
                    row,
                    association,
                    access,
                })?);
            }
            if assets.len() == MAX_LISTED {
                break;
            }
        }
        self.record("analytics.asset.list", "analytics", "analytics:read", true);
        Ok(AnalyticsAssetList { assets })
    }

    /// Create one asset at revision 1, private to its creator unless
    /// associated with a Service family.
    ///
    /// # Errors
    /// The definition, reference and authorization refusals, and an internal
    /// error.
    pub(crate) async fn create(
        &self,
        request: CreateAnalyticsAssetRequest,
    ) -> Result<AnalyticsAsset, WyrdErrorResponse> {
        audit::authorize(
            self.state,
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
        let mut conn = tenant_conn(self.state, self.caller).await?;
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
        let references = self
            .check_references(
                &mut conn,
                &request.definition,
                request.association.as_ref(),
                BTreeMap::new(),
            )
            .await?;
        self.check_population_support(&mut conn, &request.definition, request.association.as_ref())
            .await?;
        let id = Uuid::now_v7();
        self.insert(&mut conn, id, &request, &references).await?;
        let loaded = self
            .load(&mut conn, id, "analytics.asset.create", None)
            .await?;
        let revision = Self::revision_of(&mut conn, &loaded, None).await?;
        conn.commit().await.map_err(internal)?;
        self.asset(&loaded, revision)
    }

    /// Store one new asset row and its first revision.
    ///
    /// # Errors
    /// An internal error when the write fails.
    async fn insert(
        &self,
        conn: &mut TenantConn<'_>,
        id: Uuid,
        request: &CreateAnalyticsAssetRequest,
        references: &[(Uuid, i32)],
    ) -> Result<(), WyrdErrorResponse> {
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
        insert_asset(
            conn,
            NewAsset {
                id,
                kind: request.definition.kind().as_str(),
                service_family: family,
                provenance: provenance.as_ref(),
            },
            NewRevision {
                title: request.title.trim(),
                description: request.description.as_deref(),
                definition: &definition,
                references,
                created_by: self.me(),
            },
        )
        .await
        .map_err(internal)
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
        audit::authorize(
            self.state,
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
    pub(crate) async fn get(
        &self,
        id: Uuid,
        revision: Option<u32>,
    ) -> Result<AnalyticsAsset, WyrdErrorResponse> {
        let mut conn = tenant_conn(self.state, self.caller).await?;
        let loaded = self
            .load(&mut conn, id, "analytics.asset.get", None)
            .await?;
        let row = Self::revision_of(&mut conn, &loaded, revision).await?;
        conn.commit().await.map_err(internal)?;
        self.asset(&loaded, row)
    }

    /// Decide and record the caller's read of one asset row already read,
    /// as [`Self::load`] does after its own read.
    ///
    /// # Errors
    /// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` when the caller cannot read it,
    /// and an internal error for a stored value outside the wire contract.
    fn decide(&self, row: AnalyticsAssetRow, operation: &str) -> Result<Loaded, WyrdErrorResponse> {
        let id = row.id;
        let association = row
            .service_family
            .as_deref()
            .map(|name| {
                CardName::new(name).map(|name| AnalyticsAssociation::ServiceFamily { name })
            })
            .transpose()
            .map_err(internal)?;
        let access = self.access(&row, association.as_ref(), None)?;
        let required = on_asset(Action::Read, id)?.to_string();
        self.record(
            operation,
            &format!("analytics/{id}"),
            &required,
            access.read,
        );
        if !access.read {
            return Err(not_found(id));
        }
        Ok(Loaded {
            row,
            association,
            access,
        })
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
    pub(crate) async fn query_of(
        &self,
        id: Uuid,
    ) -> Result<AnalyticsAssetQuery, WyrdErrorResponse> {
        let mut conn = tenant_conn(self.state, self.caller).await?;
        let mut rows = analytics_asset_query(&mut conn, id)
            .await
            .map_err(internal)?;
        conn.commit().await.map_err(internal)?;
        let Some(at) = rows.iter().position(|row| row.opened) else {
            let required = on_asset(Action::Read, id)?.to_string();
            self.record(
                "analytics.asset.get",
                &format!("analytics/{id}"),
                &required,
                false,
            );
            return Err(not_found(id));
        };
        let opened = rows.swap_remove(at);
        let revision = AnalyticsRevisionRow {
            revision: opened.revision,
            title: opened.revision_title,
            description: opened.revision_description,
            definition: opened.definition,
            created_by: opened.revision_created_by,
            created_at: opened.revision_created_at,
        };
        let loaded = self.decide(opened.asset, "analytics.asset.get")?;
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
                let Some(row) = rows
                    .into_iter()
                    .find(|row| row.asset.id == target && row.revision == pinned)
                else {
                    let required = on_asset(Action::Read, target)?.to_string();
                    self.record(
                        "analytics.asset.reference",
                        &format!("analytics/{target}"),
                        &required,
                        false,
                    );
                    return Err(not_found(target));
                };
                let definition = row.definition;
                self.decide(row.asset, "analytics.asset.reference")?;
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
    /// placements may be kept, never added to.
    ///
    /// # Errors
    /// `WYRD_PERMISSION_403_DENIED_RBAC` without `bifrost_query:read`,
    /// `WYRD_ANALYTICS_409_REVISION_CONFLICT` for a stale base with the
    /// current revision in `details.current_revision`, the archive,
    /// definition, reference and authorization refusals, and an internal
    /// error.
    pub(crate) async fn update(
        &self,
        id: Uuid,
        request: UpdateAnalyticsAssetRequest,
    ) -> Result<AnalyticsAsset, WyrdErrorResponse> {
        audit::authorize(
            self.state,
            self.caller,
            &Permission::bifrost_query_read(),
            "analytics.asset.update",
            "analytics",
        )?;
        validate_text(&request.title, request.description.as_deref()).map_err(WyrdError::from)?;
        request.definition.validate().map_err(WyrdError::from)?;
        let mut conn = tenant_conn(self.state, self.caller).await?;
        let loaded = self
            .load(&mut conn, id, "analytics.asset.update", None)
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
        let base = Self::revision_of(&mut conn, &loaded, None).await?;
        let mut kept = BTreeMap::<(Uuid, i32), usize>::new();
        for (reference, _) in serde_json::from_value::<AnalyticsDefinition>(base.definition)
            .map_err(internal)?
            .references()
        {
            *kept
                .entry((reference.id.as_uuid(), stored(reference.revision)?))
                .or_default() += 1;
        }
        let references = self
            .check_references(
                &mut conn,
                &request.definition,
                loaded.association.as_ref(),
                kept,
            )
            .await?;
        self.check_population_support(&mut conn, &request.definition, loaded.association.as_ref())
            .await?;
        let definition = serde_json::to_value(&request.definition).map_err(internal)?;
        let saved = append_revision(
            &mut conn,
            id,
            stored(request.base_revision)?,
            NewRevision {
                title: request.title.trim(),
                description: request.description.as_deref(),
                definition: &definition,
                references: &references,
                created_by: self.me(),
            },
        )
        .await
        .map_err(internal)?;
        if saved.is_none() {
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
        }
        let loaded = self
            .load(&mut conn, id, "analytics.asset.update", None)
            .await?;
        let revision = Self::revision_of(&mut conn, &loaded, None).await?;
        conn.commit().await.map_err(internal)?;
        self.asset(&loaded, revision)
    }

    /// Copy one readable revision into a new independent asset.
    ///
    /// # Errors
    /// The read, association and reference refusals, and an internal error.
    pub(crate) async fn copy(
        &self,
        id: Uuid,
        request: CopyAnalyticsAssetRequest,
    ) -> Result<AnalyticsAsset, WyrdErrorResponse> {
        let mut conn = tenant_conn(self.state, self.caller).await?;
        let source = self
            .load(&mut conn, id, "analytics.asset.copy", None)
            .await?;
        let revision = Self::revision_of(&mut conn, &source, request.revision).await?;
        conn.commit().await.map_err(internal)?;
        let pinned = AssetRevisionRef {
            id: AnalyticsAssetId::new(id).map_err(internal)?,
            revision: wire(revision.revision)?,
        };
        let created = CreateAnalyticsAssetRequest {
            title: request.title.unwrap_or(revision.title),
            description: revision.description,
            definition: serde_json::from_value(revision.definition).map_err(internal)?,
            association: request.association,
            provenance: None,
        };
        audit::authorize(
            self.state,
            self.caller,
            &Permission::bifrost_query_read(),
            "analytics.asset.copy",
            &format!("analytics/{id}"),
        )?;
        validate_text(&created.title, created.description.as_deref()).map_err(WyrdError::from)?;
        if let Some(association) = &created.association {
            self.require_family_write(association, "analytics.asset.copy")?;
        }
        let mut conn = tenant_conn(self.state, self.caller).await?;
        let references = self
            .check_references(
                &mut conn,
                &created.definition,
                created.association.as_ref(),
                BTreeMap::new(),
            )
            .await?;
        self.check_population_support(&mut conn, &created.definition, created.association.as_ref())
            .await?;
        let copy = Uuid::now_v7();
        let created = CreateAnalyticsAssetRequest {
            provenance: Some(AssetProvenance::Copy(pinned)),
            ..created
        };
        self.insert(&mut conn, copy, &created, &references).await?;
        let loaded = self
            .load(&mut conn, copy, "analytics.asset.copy", None)
            .await?;
        let revision = Self::revision_of(&mut conn, &loaded, None).await?;
        conn.commit().await.map_err(internal)?;
        self.asset(&loaded, revision)
    }

    /// Archive one asset: no new placements, existing pins keep working.
    ///
    /// # Errors
    /// The read and edit refusals, and an internal error.
    pub(crate) async fn archive(
        &self,
        id: Uuid,
    ) -> Result<AnalyticsAssetSummary, WyrdErrorResponse> {
        let mut conn = tenant_conn(self.state, self.caller).await?;
        let loaded = self
            .load(&mut conn, id, "analytics.asset.archive", None)
            .await?;
        self.require(&loaded, Action::Write, "analytics.asset.archive")?;
        archive_analytics_asset(&mut conn, id)
            .await
            .map_err(internal)?;
        let loaded = self
            .load(&mut conn, id, "analytics.asset.archive", None)
            .await?;
        conn.commit().await.map_err(internal)?;
        self.summary(&loaded)
    }

    /// List one readable asset's revisions.
    ///
    /// # Errors
    /// The read refusal and an internal error.
    pub(crate) async fn revisions(&self, id: Uuid) -> Result<AssetRevisionList, WyrdErrorResponse> {
        let mut conn = tenant_conn(self.state, self.caller).await?;
        self.load(&mut conn, id, "analytics.asset.revisions", None)
            .await?;
        let rows = analytics_revisions(&mut conn, id).await.map_err(internal)?;
        conn.commit().await.map_err(internal)?;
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
        Ok(AssetRevisionList { revisions })
    }

    /// Readable assets whose current revision pins the asset.
    ///
    /// # Errors
    /// The read refusal and an internal error.
    pub(crate) async fn references(
        &self,
        id: Uuid,
    ) -> Result<AssetReferenceList, WyrdErrorResponse> {
        let mut conn = tenant_conn(self.state, self.caller).await?;
        self.load(&mut conn, id, "analytics.asset.references", None)
            .await?;
        let rows = analytics_referencing(&mut conn, id)
            .await
            .map_err(internal)?;
        conn.commit().await.map_err(internal)?;
        let mut references = Vec::new();
        let mut hidden = 0;
        for row in rows {
            let association = row
                .asset
                .service_family
                .as_deref()
                .and_then(|name| CardName::new(name).ok())
                .map(|name| AnalyticsAssociation::ServiceFamily { name });
            if !self.access(&row.asset, association.as_ref(), None)?.read {
                hidden += 1;
                continue;
            }
            references.push(AssetReference {
                from: AssetRevisionRef {
                    id: AnalyticsAssetId::new(row.asset.id).map_err(internal)?,
                    revision: wire(row.asset.current_revision)?,
                },
                kind: kind_of(&row.asset.kind)?,
                title: row.asset.title,
                pinned: AssetRevisionRef {
                    id: AnalyticsAssetId::new(id).map_err(internal)?,
                    revision: wire(row.target_revision)?,
                },
            });
        }
        Ok(AssetReferenceList { references, hidden })
    }

    /// Explicit grants at one asset's scope, joined to their accounts.
    ///
    /// # Errors
    /// An internal error when the read fails.
    async fn grants(
        conn: &mut TenantConn<'_>,
        id: Uuid,
    ) -> Result<Vec<AssetAccessGrant>, WyrdErrorResponse> {
        let scope = serde_json::to_value(PermissionScope::Analytics(
            AnalyticsAssetId::new(id).map_err(internal)?,
        ))
        .map_err(internal)?;
        let rows = list_role_bindings(conn)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|row| row.scope == scope && AccessLevel::of_role(&row.role_name).is_some())
            .collect::<Vec<_>>();
        let kinds = account_kinds(conn, &rows).await?;
        rows.into_iter()
            .map(|row| {
                let level = AccessLevel::of_role(&row.role_name)
                    .ok_or_else(|| internal("a grant names no analytics role"))?;
                let view = binding_view(row, &kinds)?;
                Ok(AssetAccessGrant {
                    binding_id: view.id,
                    subject: view.subject,
                    level,
                })
            })
            .collect()
    }

    /// Who may use one asset's definition.
    ///
    /// # Errors
    /// The read refusal and an internal error.
    pub(crate) async fn access_list(&self, id: Uuid) -> Result<AssetAccessList, WyrdErrorResponse> {
        let mut conn = tenant_conn(self.state, self.caller).await?;
        let loaded = self
            .load(&mut conn, id, "analytics.access.list", None)
            .await?;
        let grants = Self::grants(&mut conn, id).await?;
        conn.commit().await.map_err(internal)?;
        Ok(AssetAccessList {
            maintainer: PrincipalId::new(loaded.row.maintainer),
            association: loaded.association,
            grants,
        })
    }

    /// Grant one account or group access to one library asset.
    ///
    /// A private dependency the subject cannot already read refuses the
    /// grant unless `include_dependencies` grants read on it too, which
    /// needs manage-access on that dependency.
    ///
    /// # Errors
    /// `WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY`, the manage refusal, the
    /// subject refusal, and an internal error.
    pub(crate) async fn grant(
        &self,
        id: Uuid,
        request: GrantAssetAccessRequest,
    ) -> Result<AssetAccessList, WyrdErrorResponse> {
        let mut conn = tenant_conn(self.state, self.caller).await?;
        let loaded = self
            .load(&mut conn, id, "analytics.access.grant", None)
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
        let revision = Self::revision_of(&mut conn, &loaded, None).await?;
        let definition: AnalyticsDefinition =
            serde_json::from_value(revision.definition).map_err(internal)?;
        let mut private = Vec::new();
        // Every exact pinned revision reachable from the asset, so a
        // dashboard's chart's saved query is shared or reported with the
        // chart, and two revisions of one chart contribute both query trees.
        // A grant written for one revision makes later revisions of that
        // asset shared, so no grant is written twice.
        let mut pending = definition.references();
        let mut seen = BTreeSet::new();
        while let Some((reference, _)) = pending.pop() {
            let dependency = reference.id.as_uuid();
            if !seen.insert((dependency, reference.revision)) {
                continue;
            }
            let target = self
                .load(&mut conn, dependency, "analytics.access.grant", None)
                .await?;
            let pinned = Self::revision_of(&mut conn, &target, Some(reference.revision)).await?;
            pending.extend(
                serde_json::from_value::<AnalyticsDefinition>(pinned.definition)
                    .map_err(internal)?
                    .references(),
            );
            let shared = target.association.is_some()
                || matches!(&request.subject, BindingSubject::Principal { id, .. } if id.as_uuid() == target.row.maintainer)
                || Self::grants(&mut conn, dependency)
                    .await?
                    .iter()
                    .any(|grant| grant.subject == request.subject);
            if shared {
                continue;
            }
            if !request.include_dependencies {
                if !private.contains(&dependency) {
                    private.push(dependency);
                }
                continue;
            }
            self.require(&target, Action::ManageAccess, "analytics.access.grant")?;
            self.bind(&mut conn, dependency, subject, AccessLevel::Read)
                .await?;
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
        self.bind(&mut conn, id, subject, request.level).await?;
        let grants = Self::grants(&mut conn, id).await?;
        advance_authorization_revision(&mut conn)
            .await
            .map_err(internal)?;
        conn.commit().await.map_err(internal)?;
        Ok(AssetAccessList {
            maintainer: PrincipalId::new(loaded.row.maintainer),
            association: None,
            grants,
        })
    }

    /// Bind one built-in analytics role at one asset's scope.
    ///
    /// # Errors
    /// An internal error when the role is not seeded or the write fails.
    async fn bind(
        &self,
        conn: &mut TenantConn<'_>,
        id: Uuid,
        subject: wyrd_sql::queries::auth::SubjectColumns,
        level: AccessLevel,
    ) -> Result<(), WyrdErrorResponse> {
        let role = role_by_name(conn, level.role())
            .await
            .map_err(internal)?
            .ok_or_else(|| internal("built-in analytics role is not seeded"))?;
        insert_role_binding(
            conn,
            Uuid::now_v7(),
            role.id,
            subject,
            &PermissionScope::Analytics(AnalyticsAssetId::new(id).map_err(internal)?),
            RoleSource::Direct,
        )
        .await
        .map_err(internal)?;
        Ok(())
    }

    /// Revoke one explicit grant on one asset.
    ///
    /// # Errors
    /// The manage refusal, `WYRD_SPEC_404_NOT_FOUND` for a binding that is
    /// not a grant on this asset, and an internal error.
    pub(crate) async fn revoke(
        &self,
        id: Uuid,
        binding: RoleBindingId,
    ) -> Result<AssetAccessList, WyrdErrorResponse> {
        let mut conn = tenant_conn(self.state, self.caller).await?;
        let loaded = self
            .load(&mut conn, id, "analytics.access.revoke", None)
            .await?;
        self.require(&loaded, Action::ManageAccess, "analytics.access.revoke")?;
        if !Self::grants(&mut conn, id)
            .await?
            .iter()
            .any(|grant| grant.binding_id == binding)
        {
            return Err(WyrdErrorResponse::from(WyrdError::NotFound {
                message: format!("binding {binding} is not a grant on analytics asset {id}"),
                details: json!({ "binding_id": binding.to_string() }),
            }));
        }
        delete_role_binding(&mut conn, binding.as_uuid())
            .await
            .map_err(internal)?;
        let grants = Self::grants(&mut conn, id).await?;
        advance_authorization_revision(&mut conn)
            .await
            .map_err(internal)?;
        conn.commit().await.map_err(internal)?;
        Ok(AssetAccessList {
            maintainer: PrincipalId::new(loaded.row.maintainer),
            association: loaded.association,
            grants,
        })
    }

    /// Reassign maintenance of one asset to an account of the tenant.
    ///
    /// # Errors
    /// The manage refusal, `WYRD_AUTH_404_PRINCIPAL_NOT_FOUND`, and an
    /// internal error.
    pub(crate) async fn set_maintainer(
        &self,
        id: Uuid,
        request: SetMaintainerRequest,
    ) -> Result<AnalyticsAssetSummary, WyrdErrorResponse> {
        let mut conn = tenant_conn(self.state, self.caller).await?;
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

    /// Resolve the range once, defaulting to `fallback`.
    ///
    /// # Errors
    /// The validation error for a malformed or out-of-bounds range.
    fn range(
        selections: &ExecutionSelections,
        fallback: &RangeSpec,
    ) -> Result<ResolvedRange, WyrdErrorResponse> {
        Ok(selections
            .range
            .as_ref()
            .unwrap_or(fallback)
            .resolve(chrono::Utc::now())
            .map_err(WyrdError::from)?)
    }

    /// Resolve the Service population of a scoped execution.
    ///
    /// # Errors
    /// The Service version refusal and an internal error.
    async fn population(
        &self,
        conn: &mut TenantConn<'_>,
        selections: &ExecutionSelections,
    ) -> Result<Option<(ResolvedPopulation, CardPermissionScope)>, WyrdErrorResponse> {
        let Some(scope) = &selections.scope else {
            return Ok(None);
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
            ResolvedPopulation {
                service,
                service_uid: scope.service_uid.clone(),
                component_uids,
            },
            version,
        )))
    }

    /// Resolve one chart's query to a definition, loading a saved query the
    /// caller may read.
    ///
    /// # Errors
    /// The saved query's read refusal and an internal error.
    async fn chart_query(
        &self,
        conn: &mut TenantConn<'_>,
        chart: &ChartDefinition,
        version: Option<&CardPermissionScope>,
    ) -> Result<QueryDefinition, WyrdErrorResponse> {
        match &chart.query {
            ChartQuery::Inline(query) => Ok(query.clone()),
            ChartQuery::Saved(reference) => {
                let loaded = self
                    .load(conn, reference.id.as_uuid(), "analytics.execute", version)
                    .await?;
                let revision = Self::revision_of(conn, &loaded, Some(reference.revision)).await?;
                match serde_json::from_value(revision.definition).map_err(internal)? {
                    AnalyticsDefinition::Query(query) => Ok(query),
                    _ => Err(internal("a chart pins a revision that is not a query")),
                }
            }
        }
    }

    /// Bind one query against the resolved execution context.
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
        state: AppState,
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

    /// Execute one query or chart.
    ///
    /// # Errors
    /// The read refusal for a saved target, `WYRD_ANALYTICS_400_INVALID_DEFINITION`
    /// for an invalid or dashboard target, and an internal error. Data
    /// refusals and failures are the execution's outcome, not an error.
    pub(crate) async fn execute(
        &self,
        request: ExecuteAnalyticsRequest,
    ) -> Result<AnalyticsExecution, WyrdErrorResponse> {
        let mut conn = tenant_conn(self.state, self.caller).await?;
        let population = self.population(&mut conn, &request.selections).await?;
        let version = population.as_ref().map(|(_, version)| version);
        let definition = match &request.target {
            ExecutionTarget::Definition(definition) => {
                definition.validate().map_err(WyrdError::from)?;
                definition.clone()
            }
            ExecutionTarget::Asset(reference) => {
                let loaded = self
                    .load(
                        &mut conn,
                        reference.id.as_uuid(),
                        "analytics.execute",
                        version,
                    )
                    .await?;
                let revision =
                    Self::revision_of(&mut conn, &loaded, Some(reference.revision)).await?;
                serde_json::from_value(revision.definition).map_err(internal)?
            }
        };
        let (query, chart) = match definition {
            AnalyticsDefinition::Query(query) => (query, None),
            AnalyticsDefinition::Chart(chart) => (
                self.chart_query(&mut conn, &chart, version).await?,
                Some(chart),
            ),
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

    /// Execute one dashboard revision's visible panels.
    ///
    /// Pinned references and the range resolve once; at most
    /// [`MAX_CONCURRENT_PANEL_READS`] reads run at once; identical reads run
    /// once; each panel's refusal or failure is its own outcome. Dropping
    /// the request cancels every read still running.
    ///
    /// # Errors
    /// The dashboard read refusal, an undeclared or mistyped variable, and an
    /// internal error.
    pub(crate) async fn execute_dashboard(
        &self,
        id: Uuid,
        request: ExecuteDashboardRequest,
    ) -> Result<DashboardExecution, WyrdErrorResponse> {
        let mut conn = tenant_conn(self.state, self.caller).await?;
        let population = self.population(&mut conn, &request.selections).await?;
        let version = population.as_ref().map(|(_, version)| version);
        let loaded = self
            .load(&mut conn, id, "analytics.dashboard.execute", version)
            .await?;
        let revision = Self::revision_of(&mut conn, &loaded, request.revision).await?;
        let dashboard_revision = wire(revision.revision)?;
        let AnalyticsDefinition::Dashboard(dashboard) =
            serde_json::from_value(revision.definition).map_err(internal)?
        else {
            return Err(WyrdErrorResponse::from(
                WyrdError::AnalyticsInvalidDefinition {
                    message: format!("analytics asset {id} is not a dashboard"),
                    details: json!({ "field": "id" }),
                },
            ));
        };
        let (range, panels) = self
            .run_panels(
                conn,
                &dashboard,
                request.panels.as_deref(),
                &request.selections,
                population,
            )
            .await?;
        Ok(DashboardExecution {
            dashboard: Some(AssetRevisionRef {
                id: AnalyticsAssetId::new(id).map_err(internal)?,
                revision: dashboard_revision,
            }),
            range,
            bucket: range.bucket().to_owned(),
            panels,
        })
    }

    /// Execute one unsaved dashboard definition's panels, as a page runs
    /// its built-in or Card-declared charts together.
    ///
    /// The definition is validated structurally and never stored; its
    /// panels run exactly as a saved dashboard's do, as the caller, with
    /// every saved chart they pin read-checked for the caller.
    ///
    /// # Errors
    /// `WYRD_ANALYTICS_400_INVALID_DEFINITION` for an invalid definition, the
    /// Service read refusal of a scoped run, an undeclared or mistyped
    /// variable, and an internal error.
    pub(crate) async fn execute_dashboard_definition(
        &self,
        request: ExecuteDashboardDefinitionRequest,
    ) -> Result<DashboardExecution, WyrdErrorResponse> {
        request.definition.validate().map_err(WyrdError::from)?;
        let mut conn = tenant_conn(self.state, self.caller).await?;
        let population = self.population(&mut conn, &request.selections).await?;
        let (range, panels) = self
            .run_panels(
                conn,
                &request.definition,
                None,
                &request.selections,
                population,
            )
            .await?;
        Ok(DashboardExecution {
            dashboard: None,
            range,
            bucket: range.bucket().to_owned(),
            panels,
        })
    }

    /// Run `dashboard`'s panels (only `visible` ones when given) and commit
    /// `conn` before any read starts.
    ///
    /// Pinned references and the range resolve once; at most
    /// [`MAX_CONCURRENT_PANEL_READS`] reads run at once; identical reads run
    /// once; each panel's refusal or failure is its own outcome. Dropping
    /// the future cancels every read still running.
    ///
    /// # Errors
    /// An undeclared or mistyped variable, and an internal error.
    async fn run_panels(
        &self,
        mut conn: TenantConn<'_>,
        dashboard: &DashboardDefinition,
        visible: Option<&[String]>,
        selections: &ExecutionSelections,
        population: Option<(ResolvedPopulation, CardPermissionScope)>,
    ) -> Result<(ResolvedRange, Vec<PanelExecution>), WyrdErrorResponse> {
        let version = population.as_ref().map(|(_, version)| version);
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
        let range = Self::range(selections, &dashboard.default_range)?;
        let context = BindingContext {
            range,
            environment: selections.environment.as_deref(),
            service: selections.service.as_deref(),
            variables: &selections.variables,
            defaults: dashboard
                .variables
                .iter()
                .map(|variable| (variable.name.as_str(), variable.default.as_ref()))
                .collect(),
        };
        let resolved_population = population.as_ref().map(|(population, _)| population);
        let visible = visible.map(|ids| ids.iter().collect::<BTreeSet<_>>());
        // Each exact pin resolves once in this request, however many panels place it.
        let mut charts: HashMap<AssetRevisionRef, Result<(ChartDefinition, String), WyrdError>> =
            HashMap::new();
        let mut queries: HashMap<AssetRevisionRef, Result<QueryDefinition, WyrdError>> =
            HashMap::new();
        let mut panels = Vec::new();
        for panel in &dashboard.panels {
            if visible.as_ref().is_some_and(|ids| !ids.contains(&panel.id)) {
                continue;
            }
            let resolved = match &panel.chart {
                PanelChart::Inline(chart) => Ok((chart.clone(), panel.title.clone())),
                PanelChart::Saved(reference) => {
                    if !charts.contains_key(reference) {
                        let chart = match self
                            .load(
                                &mut conn,
                                reference.id.as_uuid(),
                                "analytics.dashboard.execute",
                                version,
                            )
                            .await
                        {
                            Ok(chart) => {
                                let row =
                                    Self::revision_of(&mut conn, &chart, Some(reference.revision))
                                        .await?;
                                match serde_json::from_value(row.definition).map_err(internal)? {
                                    AnalyticsDefinition::Chart(definition) => {
                                        Ok((definition, row.title))
                                    }
                                    _ => {
                                        Err(internal("a panel pins a revision that is not a chart")
                                            .0)
                                    }
                                }
                            }
                            Err(error) => Err(error.0),
                        };
                        charts.insert(*reference, chart);
                    }
                    charts[reference].clone().map(|(definition, title)| {
                        (definition, panel.title.clone().or(Some(title)))
                    })
                }
            };
            let prepared = match resolved {
                Ok((chart, title)) => {
                    let query = match &chart.query {
                        ChartQuery::Inline(query) => Ok(query.clone()),
                        ChartQuery::Saved(reference) => {
                            if !queries.contains_key(reference) {
                                let query = self
                                    .chart_query(&mut conn, &chart, version)
                                    .await
                                    .map_err(|error| error.0);
                                queries.insert(*reference, query);
                            }
                            queries[reference].clone()
                        }
                    };
                    match query {
                        Ok(query) => {
                            let read =
                                Self::prepare(&query, Some(chart), &context, resolved_population);
                            (title, read)
                        }
                        Err(error) => (title, Err(error)),
                    }
                }
                Err(error) => (panel.title.clone(), Err(error)),
            };
            panels.push((panel.id.clone(), prepared));
        }
        conn.commit().await.map_err(internal)?;

        let mut unique: Vec<ExecutedQuery> = Vec::new();
        let mut slot_of: HashMap<String, usize> = HashMap::new();
        for (_, (_, prepared)) in &panels {
            if let Ok(read) = prepared {
                let key = serde_json::to_string(&read.executed).map_err(internal)?;
                slot_of.entry(key).or_insert_with(|| {
                    unique.push(read.executed.clone());
                    unique.len() - 1
                });
            }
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
        let panels = panels
            .into_iter()
            .map(|(id, (title, prepared))| {
                Ok(match prepared {
                    Ok(read) => {
                        let key = serde_json::to_string(&read.executed).map_err(internal)?;
                        let outcome = slot_of
                            .get(&key)
                            .and_then(|slot| outcomes[*slot].clone())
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
            .collect::<Result<_, WyrdErrorResponse>>()?;
        Ok((range, panels))
    }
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
