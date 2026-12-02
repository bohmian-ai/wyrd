//! Tenant browser RUM: applications, batch ingestion, private source
//! artifacts, and event reads.
//!
//! [`Rum`] owns every RUM workflow behind the HTTP routes. Ingestion is the
//! trust boundary for unauthenticated browser input that a same-origin relay
//! forwards with its scoped service credential: the tenant comes from that
//! credential, the application, Service, and environments from the stored
//! application, and the batch may only name a release that is an exact
//! version of that Service and one of those environments. Events are claimed
//! once per application in Postgres, then staged through the Scribe outbox
//! under a batch fence the claim derives, so a retried batch stores nothing
//! twice. Source maps are private objects indexed in Postgres; reading a
//! resolved frame needs `rum_source:read` on top of event read.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use arrow::array::{Array as _, AsArray as _, RecordBatch};
use arrow::datatypes::{
    DataType, Field, Float64Type, Int64Type, Schema, SchemaRef, TimestampMicrosecondType,
};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use futures_util::{StreamExt as _, TryStreamExt as _};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_bifrost_redux::catalog::{BifrostCatalogError, TableRef, TableUid};
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::tables::DomainTable as _;
use vala_bifrost_redux::tables::RumEventsTable;
use vala_bifrost_redux::tables::staged::{Cell, StagedRow};
use wyrd_queue::variant::{EncodedVariant, variant_cell_to_json};
use wyrd_runtime::principal::{CardAttribution, PrincipalId};
use wyrd_runtime::{Action, Permission, Resource};
use wyrd_semver::VersionBlock;
use wyrd_spec::DataTenantId;
use wyrd_spec::analytics::ResolvedRange;
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{RumApplicationName, RumSourceArtifactId};
use wyrd_spec::rum::{
    MAX_SOURCE_MAP_BYTES, RUM_PAGE_ROWS, RumApplication, RumApplicationList, RumApplicationPage,
    RumApplicationWrite, RumBatch, RumBatchReceipt, RumContractError, RumErrorDetail,
    RumErrorGroup, RumErrorGroupList, RumErrorOccurrence, RumErrorOccurrenceList, RumEvent,
    RumEventBody, RumExplorer, RumExplorerQuery, RumExplorerSection, RumExplorerTab,
    RumMappingStatus, RumPageQuery, RumPageSummary, RumPerformance, RumPerformanceProblem,
    RumPerformanceSection, RumRange, RumResolvedFrame, RumResourceSummary, RumSampling,
    RumSectionProblem, RumSessionList, RumSessionSummary, RumSessionTimeline, RumSourceArtifact,
    RumSourceArtifactIdentity, RumSourceArtifactList, RumStackFrame, RumStackMapping,
    RumStoredEvent, RumVitalName, RumVitalPoint, RumVitalSummary,
};
use wyrd_spec::storage::ObjectDetail;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_spec::vala::managed_columns::{RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID};
use wyrd_sql::TenantConn;
use wyrd_sql::queries::auth::service_accounts::system_principal_id;
use wyrd_sql::queries::cards::find_card_by_ref;
use wyrd_sql::queries::rum::{
    self, RumApplicationRow, RumSourceArtifactRow, RumSourceArtifactWrite,
};
use wyrd_storage::error::StorageError;
use wyrd_storage::tenant_path;

use super::source_map::{
    DECODE_PERMITS, SourceMap, admit, admitted, off_worker, parse_stack, url_path,
};
use super::sql::{EVENTS, RumSql, Statement};
use crate::audit;
use crate::components::auth::Caller;
use crate::query::scheduled::ScheduledQueryCaller;
use crate::scribe_outbox::{ScribeTable, ScribeWrite, fenced_batch_id};
use crate::state::AppState;
use crate::verification::authority::SystemReadAuthority;
use crate::verification::inputs::TABLE_NOT_FOUND;

/// How long an event id stays claimed: a different batch carrying the same
/// event inside this window is skipped as a duplicate. Browser retries give
/// up within minutes, so a day bounds the receipt table without readmitting
/// any retry.
const DEDUP_WINDOW: Duration = Duration::from_hours(24);

/// The one schema every staged event row shares: the table's fields, then the
/// workload, subject, and run columns Scribe attributes rows by.
static SCHEMA: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut fields = RumEventsTable::arrow_fields();
    fields.extend(
        [WORKLOAD_CARD_UID, SUBJECT_CARD_UID, RUN_ID]
            .map(|name| Field::new(name, DataType::Utf8, true)),
    );
    Arc::new(Schema::new(fields))
});

/// A stable refusal of a malformed RUM request naming its field.
pub(super) fn invalid(error: &RumContractError) -> WyrdError {
    WyrdError::RumInvalidRequest {
        message: error.to_string(),
        details: json!({ "field": error.field, "reason": error.reason }),
    }
}

/// A stable not-found naming what is missing.
fn not_found(what: &str, name: &str) -> WyrdError {
    WyrdError::RumNotFound {
        message: format!("no RUM {what} {name} in this tenant"),
        details: json!({ "resource": what, "name": name }),
    }
}

/// Storage or query unavailability, logged without the underlying detail.
fn unavailable(error: impl std::fmt::Display) -> WyrdError {
    tracing::warn!(%error, "RUM storage unavailable");
    WyrdError::ServiceUnavailable {
        message: "RUM storage is unavailable".to_owned(),
        details: json!({}),
    }
}

/// Microseconds since the epoch of `at`.
fn micros(at: DateTime<Utc>) -> i64 {
    at.timestamp_micros()
}

/// Every RUM workflow of one server.
pub struct Rum<'s> {
    /// The server whose stores, outbox, and query plane RUM uses.
    state: &'s AppState,
}

impl<'s> Rum<'s> {
    /// RUM over `state`.
    pub const fn new(state: &'s AppState) -> Self {
        Self { state }
    }

    /// Longest an outbox write or query waits: half the request timeout.
    fn budget(&self) -> Duration {
        self.state.settings.limits.timeout / 2
    }

    /// A tenant transaction for `caller`.
    ///
    /// # Errors
    /// Returns service unavailability when Postgres cannot open the
    /// transaction.
    async fn conn(&self, caller: &Caller) -> Result<TenantConn<'s>, WyrdError> {
        self.state
            .postgres
            .tenant_conn(caller.data_tenant_id)
            .await
            .map_err(unavailable)
    }

    /// The Card permission on the Service family `service` an application
    /// operation needs.
    fn service_permission(action: Action, service: &wyrd_spec::ids::CardName) -> Permission {
        Permission {
            resource: Resource::Cards,
            action,
            scope: wyrd_runtime::PermissionScope::Card(CardPermissionScope::family(
                CardKind::Service,
                service.clone(),
            )),
        }
    }

    /// Reads `name`, refusing a missing application, then authorizes
    /// `action` on its Service family.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_404_NOT_FOUND` for a missing application, the
    /// mapped permission denial, service unavailability when Postgres
    /// fails, or an internal error for an invalid stored Service name.
    async fn application(
        &self,
        caller: &Caller,
        conn: &mut TenantConn<'_>,
        name: &RumApplicationName,
        action: Action,
        operation: &str,
    ) -> Result<RumApplicationRow, WyrdError> {
        let row = rum::rum_application(conn, name.as_str())
            .await
            .map_err(unavailable)?
            .ok_or_else(|| not_found("application", name.as_str()))?;
        self.authorize_application(caller, &row, action, operation)?;
        Ok(row)
    }

    /// Authorizes `action` on stored application `row`'s Service family.
    ///
    /// # Errors
    /// Returns the mapped permission denial, or an internal error for an
    /// invalid stored Service name.
    fn authorize_application(
        &self,
        caller: &Caller,
        row: &RumApplicationRow,
        action: Action,
        operation: &str,
    ) -> Result<(), WyrdError> {
        let service = wyrd_spec::ids::CardName::new(row.service_name.clone())
            .map_err(|_| WyrdError::internal("stored RUM service name is invalid"))?;
        audit::authorize(
            self.state,
            caller,
            &Self::service_permission(action, &service),
            operation,
            &format!("rum_application:{}", row.name),
        )
        .map(drop)
    }

    /// The wire view of a stored application.
    ///
    /// # Errors
    /// Returns an internal error when the stored name or Service name is
    /// invalid.
    fn view(row: RumApplicationRow) -> Result<RumApplication, WyrdError> {
        let invalid = |_| WyrdError::internal("stored RUM application is invalid");
        Ok(RumApplication {
            name: RumApplicationName::new(row.name).map_err(invalid)?,
            application_id: row.application_id,
            service: wyrd_spec::ids::CardName::new(row.service_name).map_err(invalid)?,
            environments: row.environments.into_iter().collect(),
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }

    /// Creates or replaces application `name`.
    ///
    /// Requires Card write on the new Service family, and on the old one
    /// when the replacement moves the application to another Service.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for an invalid write, the mapped
    /// permission denial, or storage unavailability.
    pub async fn put_application(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        write: RumApplicationWrite,
    ) -> Result<RumApplication, WyrdError> {
        write.validate().map_err(|error| invalid(&error))?;
        let operation = "rum.application.put";
        let resource = format!("rum_application:{name}");
        audit::authorize(
            self.state,
            caller,
            &Self::service_permission(Action::Write, &write.service),
            operation,
            &resource,
        )?;
        let mut conn = self.conn(caller).await?;
        if let Some(existing) = rum::rum_application(&mut conn, name.as_str())
            .await
            .map_err(unavailable)?
            && existing.service_name != write.service.as_str()
        {
            let old = wyrd_spec::ids::CardName::new(existing.service_name)
                .map_err(|_| WyrdError::internal("stored RUM service name is invalid"))?;
            audit::authorize(
                self.state,
                caller,
                &Self::service_permission(Action::Write, &old),
                operation,
                &resource,
            )?;
        }
        let environments: Vec<String> = write.environments.into_iter().collect();
        let row = rum::upsert_rum_application(
            &mut conn,
            name.as_str(),
            write.service.as_str(),
            &environments,
        )
        .await
        .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        Self::view(row)
    }

    /// Reads application `name`.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_404_NOT_FOUND`, the mapped permission denial, or
    /// storage unavailability.
    pub async fn get_application(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
    ) -> Result<RumApplication, WyrdError> {
        let mut conn = self.conn(caller).await?;
        let row = self
            .application(caller, &mut conn, name, Action::Read, "rum.application.get")
            .await?;
        conn.commit().await.map_err(unavailable)?;
        Self::view(row)
    }

    /// Lists one keyset page of the applications whose Service family the
    /// caller may read: one bounded statement.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for an invalid page size, or
    /// storage unavailability.
    pub async fn list_applications(
        &self,
        caller: &Caller,
        page: &RumApplicationPage,
    ) -> Result<RumApplicationList, WyrdError> {
        let limit = page.limit().map_err(|error| invalid(&error))?;
        let mut conn = self.conn(caller).await?;
        let (listed, _) = self
            .application_page(caller, &mut conn, page.after.as_ref(), limit, None)
            .await?;
        conn.commit().await.map_err(unavailable)?;
        listed.into_view()
    }

    /// Reads, in one statement, up to `limit` applications after `after`
    /// whose Service family the caller may read, and the application named
    /// `selected` whatever its family, which the caller then authorizes.
    ///
    /// The caller's readable Service families filter the page in SQL before
    /// its limit, so a narrowly scoped reader never pages through denied
    /// rows; each row is still checked against the full permission set.
    ///
    /// # Errors
    /// Returns storage unavailability.
    async fn application_page(
        &self,
        caller: &Caller,
        conn: &mut TenantConn<'_>,
        after: Option<&RumApplicationName>,
        limit: u32,
        selected: Option<&RumApplicationName>,
    ) -> Result<(Listed, Option<RumApplicationRow>), WyrdError> {
        let services: Option<Vec<String>> = caller
            .principal
            .effective_permissions
            .card_objects(&Resource::Cards, &Action::Read)
            .map(|scopes| {
                scopes
                    .into_iter()
                    .filter_map(|scope| match scope {
                        CardPermissionScope::Family {
                            kind: CardKind::Service,
                            name,
                        } => Some(name.as_str().to_owned()),
                        _ => None,
                    })
                    .collect()
            });
        let fetch = if limit == 0 { 0 } else { i64::from(limit) + 1 };
        let rows = rum::rum_application_page(
            conn,
            after.map(RumApplicationName::as_str),
            fetch,
            services.as_deref(),
            selected.map(RumApplicationName::as_str),
        )
        .await
        .map_err(unavailable)?;
        let mut picked = None;
        let mut page = Vec::new();
        for listed in rows {
            if listed.selected {
                picked = Some(listed.row);
            } else {
                page.push(listed.row);
            }
        }
        let next_after = if page.len() > limit as usize {
            page.truncate(limit as usize);
            page.last().map(|row| row.name.clone())
        } else {
            None
        };
        page.retain(|row| {
            wyrd_spec::ids::CardName::new(row.service_name.clone()).is_ok_and(|service| {
                caller
                    .principal
                    .effective_permissions
                    .contains(&Self::service_permission(Action::Read, &service))
            })
        });
        Ok((
            Listed {
                rows: page,
                next_after,
            },
            picked,
        ))
    }
    /// Deletes application `name`, its source artifacts' private objects,
    /// receipts, and index rows. Stored events stay under Bifrost retention.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_404_NOT_FOUND`, the mapped permission denial, or
    /// storage unavailability.
    pub async fn delete_application(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
    ) -> Result<(), WyrdError> {
        let mut conn = self.conn(caller).await?;
        let row = self
            .application(
                caller,
                &mut conn,
                name,
                Action::Write,
                "rum.application.delete",
            )
            .await?;
        let artifacts = rum::rum_source_artifacts(&mut conn, row.application_id)
            .await
            .map_err(unavailable)?;
        for artifact in &artifacts {
            self.delete_object(caller, row.application_id, artifact.artifact_id)
                .await?;
        }
        rum::delete_rum_application(&mut conn, name.as_str())
            .await
            .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)
    }

    /// Accepts one relayed browser batch for application `name`.
    ///
    /// Requires `bifrost_record:write`, which a relay's workload credential
    /// holds, and Card attribution to the release's exact Service version: a
    /// scoped relay credential must name it, and a family-restricted one must
    /// have selected a root. Validates the batch, its environment against the application,
    /// and its release as an exact version of the application's Service;
    /// claims its events once per application; and stages the newly claimed
    /// events, waiting for Scribe's acknowledgement. A retry of the same
    /// batch re-stages its own claimed events, stamped with their original
    /// acceptance instant, under the same fence, so Scribe sees identical
    /// content and it stores nothing twice; events a different batch already claimed are
    /// counted as duplicates.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` naming the refused field,
    /// `WYRD_RUM_404_NOT_FOUND` for an unknown application, the mapped
    /// permission denial, `WYRD_VALA_403_BIFROST_CARD_SCOPE` for a relay
    /// scoped to another Card, `WYRD_AUTH_403_WORKLOAD_CONTEXT_REQUIRED` for a
    /// rootless family credential, and `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE`
    /// when Scribe does not acknowledge in time; the relay retries then.
    pub async fn ingest(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        batch: RumBatch,
    ) -> Result<RumBatchReceipt, WyrdError> {
        let operation = "rum.batch.ingest";
        audit::authorize(
            self.state,
            caller,
            &Permission::bifrost_record_write(),
            operation,
            &format!("rum_application:{name}"),
        )?;
        batch.validate().map_err(|error| invalid(&error))?;
        // RUM events reach Scribe on the outbox, not through Gate.
        self.state
            .admit(
                caller.data_tenant_id,
                &[wyrd_spec::tenant_policy::BudgetedResource::BifrostIngress],
            )
            .await?;
        let mut conn = self.conn(caller).await?;
        let application = rum::rum_application(&mut conn, name.as_str())
            .await
            .map_err(unavailable)?
            .ok_or_else(|| not_found("application", name.as_str()))?;
        if !application.environments.contains(&batch.environment) {
            return Err(invalid(&RumContractError::new(
                "environment",
                "is not one of the application's environments",
            )));
        }
        let release_refused = || {
            invalid(&RumContractError::new(
                "release",
                "is not a registered version of the application's Service",
            ))
        };
        let version = VersionBlock::parse(&batch.release).map_err(|_| release_refused())?;
        let service = wyrd_spec::ids::CardName::new(application.service_name.clone())
            .map_err(|_| WyrdError::internal("stored RUM service name is invalid"))?;
        let card = find_card_by_ref(&mut conn, CardKind::Service, &service, &version)
            .await?
            .ok_or_else(release_refused)?;
        match caller.principal.card_attribution() {
            CardAttribution::Scoped(cards) if !cards.contains(&card.card_uid) => {
                return Err(BifrostError::CardScopeDenied.into());
            }
            CardAttribution::RootRequired(_) => {
                return Err(WyrdError::workload_context_required(
                    "the relay credential is restricted to one Service and selected no root",
                ));
            }
            CardAttribution::Scoped(_) | CardAttribution::AnyRegistered => {}
        }
        let ids: Vec<Uuid> = batch.events.iter().map(|event| event.event_id).collect();
        let window = i64::try_from(DEDUP_WINDOW.as_secs()).unwrap_or(i64::MAX);
        let claimed: HashMap<Uuid, DateTime<Utc>> = rum::claim_rum_events(
            &mut conn,
            application.application_id,
            batch.batch_id,
            &ids,
            window,
        )
        .await
        .map_err(unavailable)?
        .into_iter()
        .collect();
        conn.commit().await.map_err(unavailable)?;
        let accepted = u32::try_from(claimed.len()).unwrap_or(u32::MAX);
        let duplicates = u32::try_from(ids.len() - claimed.len()).unwrap_or(u32::MAX);
        let context = RowContext {
            application: &application,
            batch: &batch,
            card_uid: card.card_uid.as_str(),
        };
        let rows = batch
            .events
            .iter()
            .filter_map(|event| {
                let accepted_at = claimed.get(&event.event_id)?;
                Some(context.row(event, micros(*accepted_at)))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if !rows.is_empty() {
            let key = Uuid::new_v5(&application.application_id, batch.batch_id.as_bytes());
            self.stage(caller, key, rows).await?;
        }
        Ok(RumBatchReceipt {
            batch_id: batch.batch_id,
            accepted,
            duplicates,
        })
    }

    /// Stages `rows` as one fenced Scribe batch keyed by `key` and waits for
    /// its acknowledgement.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE` when the outbox has no
    /// room or does not acknowledge the batch within the write budget.
    async fn stage(
        &self,
        caller: &Caller,
        key: Uuid,
        rows: Vec<StagedRow>,
    ) -> Result<(), WyrdError> {
        let writer = || {
            WyrdError::from(BifrostError::WriterUnavailable {
                table: EVENTS.to_owned(),
            })
        };
        let deadline = Instant::now() + self.budget();
        let outbox = self.state.bifrost.scribe_outbox();
        let slot = outbox
            .reserve_until(1, deadline)
            .await
            .map_err(|_| writer())?;
        let (sender, acked) = oneshot::channel();
        let tenant = caller.data_tenant_id;
        slot.stage(
            tenant,
            ScribeWrite::Rum {
                batch: fenced_batch_id(tenant, ScribeTable::RumEvents, key),
                rows,
                attribution: caller.attribution(),
                acked: Mutex::new(Some(sender)),
            },
        );
        match tokio::time::timeout_at(deadline.into(), acked).await {
            Ok(Ok(())) => Ok(()),
            outcome => {
                tracing::warn!(
                    timed_out = outcome.is_err(),
                    "a RUM batch was not acknowledged"
                );
                Err(writer())
            }
        }
    }

    /// Stores one source map for application `name` under `identity`,
    /// replacing any live artifact of the same release and path or debug id.
    ///
    /// Requires `rum_source:write`. The bytes must decode as a Source Map v3,
    /// decoded through [`off_worker`]; a declared `debug_id` must match the
    /// map's own. The object is written before its index row commits, and a
    /// superseded object is deleted after.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for an invalid identity or map,
    /// `WYRD_RUM_404_NOT_FOUND`, the mapped permission denial, storage
    /// unavailability, or an internal error when decoding panics.
    pub async fn upload_source(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        identity: RumSourceArtifactIdentity,
        bytes: Vec<u8>,
    ) -> Result<RumSourceArtifact, WyrdError> {
        audit::authorize(
            self.state,
            caller,
            &Permission::rum_source_write(),
            "rum.source.upload",
            &format!("rum_application:{name}"),
        )?;
        identity.validate().map_err(|error| invalid(&error))?;
        self.state
            .admit(
                caller.data_tenant_id,
                &[wyrd_spec::tenant_policy::BudgetedResource::ObjectStorage],
            )
            .await?;
        if bytes.len() > MAX_SOURCE_MAP_BYTES {
            return Err(invalid(&RumContractError::new(
                "source_map",
                format!("must be at most {MAX_SOURCE_MAP_BYTES} bytes"),
            )));
        }
        let (bytes, map) = off_worker(move || {
            let map = SourceMap::parse(&bytes);
            (bytes, map)
        })
        .await?;
        let map = map.map_err(|error| invalid(&error))?;
        if identity.debug_id.is_some() && identity.debug_id != map.debug_id {
            return Err(invalid(&RumContractError::new(
                "debug_id",
                "does not match the source map's debugId",
            )));
        }
        let mut conn = self.conn(caller).await?;
        let application = rum::rum_application(&mut conn, name.as_str())
            .await
            .map_err(unavailable)?
            .ok_or_else(|| not_found("application", name.as_str()))?;
        conn.commit().await.map_err(unavailable)?;
        let artifact_id = Uuid::now_v7();
        let path = tenant_path::rum_source(
            caller.data_tenant_id,
            application.application_id,
            artifact_id,
        );
        let digest = Sha256::digest(&bytes);
        let sha256 = hex::encode(digest);
        let size_bytes = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
        let detail = ObjectDetail {
            attribution: Some(caller.attribution()),
            upload_id: Some(artifact_id.to_string()),
            sha256: Some(base64::engine::general_purpose::STANDARD.encode(digest)),
            content_type: Some("application/json".to_owned()),
            intake_id: Some(artifact_id.to_string()),
            ..ObjectDetail::default()
        };
        self.state
            .storage
            .put_object(&path, bytes, detail)
            .await
            .map_err(unavailable)?;
        let mut conn = self.conn(caller).await?;
        let (row, superseded) = rum::replace_rum_source_artifact(
            &mut conn,
            RumSourceArtifactWrite {
                application_id: application.application_id,
                artifact_id,
                release: &identity.release,
                minified_path: identity.minified_path.as_deref(),
                debug_id: identity.debug_id,
                storage_path: &path.full,
                size_bytes,
                sha256: &sha256,
            },
        )
        .await
        .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        for old in superseded {
            self.delete_object(caller, application.application_id, old)
                .await?;
        }
        Self::artifact(row)
    }

    /// Lists application `name`'s live source artifacts.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_404_NOT_FOUND`, the mapped permission denial, or
    /// storage unavailability.
    pub async fn list_sources(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
    ) -> Result<RumSourceArtifactList, WyrdError> {
        audit::authorize(
            self.state,
            caller,
            &Permission::rum_source_read(),
            "rum.source.list",
            &format!("rum_application:{name}"),
        )?;
        let mut conn = self.conn(caller).await?;
        let application = rum::rum_application(&mut conn, name.as_str())
            .await
            .map_err(unavailable)?
            .ok_or_else(|| not_found("application", name.as_str()))?;
        let rows = rum::rum_source_artifacts(&mut conn, application.application_id)
            .await
            .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        Ok(RumSourceArtifactList {
            artifacts: rows
                .into_iter()
                .map(Self::artifact)
                .collect::<Result<_, _>>()?,
        })
    }

    /// Deletes one source artifact: its index row becomes a tombstone and its
    /// private object is removed, so errors it resolved read `unavailable`.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_404_NOT_FOUND`, the mapped permission denial, or
    /// storage unavailability.
    pub async fn delete_source(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        artifact_id: RumSourceArtifactId,
    ) -> Result<(), WyrdError> {
        audit::authorize(
            self.state,
            caller,
            &Permission::rum_source_write(),
            "rum.source.delete",
            &format!("rum_application:{name}"),
        )?;
        let mut conn = self.conn(caller).await?;
        let application = rum::rum_application(&mut conn, name.as_str())
            .await
            .map_err(unavailable)?
            .ok_or_else(|| not_found("application", name.as_str()))?;
        let id = artifact_id.as_uuid();
        if !rum::delete_rum_source_artifact(&mut conn, application.application_id, id)
            .await
            .map_err(unavailable)?
        {
            return Err(not_found("source artifact", &artifact_id.to_string()));
        }
        conn.commit().await.map_err(unavailable)?;
        self.delete_object(caller, application.application_id, id)
            .await
    }

    /// Removes one artifact's private object, an absent object being gone
    /// already; the shared storage boundary records a confirmed deletion.
    ///
    /// # Errors
    /// Returns service unavailability when the store cannot delete the
    /// object.
    async fn delete_object(
        &self,
        caller: &Caller,
        application_id: Uuid,
        artifact_id: Uuid,
    ) -> Result<(), WyrdError> {
        let path = tenant_path::rum_source(caller.data_tenant_id, application_id, artifact_id);
        self.state
            .storage
            .delete_object(&path)
            .await
            .map_err(unavailable)
    }

    /// The wire view of a stored artifact.
    ///
    /// # Errors
    /// Returns an internal error when the stored artifact id is invalid.
    fn artifact(row: RumSourceArtifactRow) -> Result<RumSourceArtifact, WyrdError> {
        Ok(RumSourceArtifact {
            artifact_id: RumSourceArtifactId::new(row.artifact_id)
                .map_err(|_| WyrdError::internal("stored RUM artifact id is invalid"))?,
            release: row.release,
            minified_path: row.minified_path,
            debug_id: row.debug_id,
            size_bytes: u64::try_from(row.size_bytes).unwrap_or_default(),
            sha256: row.sha256,
            uploaded_at: row.uploaded_at,
        })
    }

    /// Authorizes an event read of application `name` and returns it.
    ///
    /// Requires Card read on the application's Service family and
    /// `bifrost_query:read` on `bifrost.rum.events`; `None` when the tenant
    /// has never written the table, which reads as no events.
    ///
    /// # Errors
    /// Returns the errors of [`Self::application`], the mapped permission
    /// denial for the table read, or service unavailability when the
    /// Bifrost catalog cannot answer.
    async fn readable(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        operation: &str,
    ) -> Result<(RumApplicationRow, bool), WyrdError> {
        let mut conn = self.conn(caller).await?;
        let application = self
            .application(caller, &mut conn, name, Action::Read, operation)
            .await?;
        conn.commit().await.map_err(unavailable)?;
        let table = self.event_table(caller).await?;
        let exists = self.authorize_events(caller, table.as_ref(), operation)?;
        Ok((application, exists))
    }

    /// The tenant's `bifrost.rum.events` table, `None` when never written.
    ///
    /// # Errors
    /// Returns service unavailability when the Bifrost catalog cannot answer.
    async fn event_table(&self, caller: &Caller) -> Result<Option<TableUid>, WyrdError> {
        let table = TableRef::new(BifrostNamespace::Rum, RumEventsTable::NAME);
        let catalog = self
            .state
            .bifrost
            .catalog()
            .ok_or_else(|| unavailable("this replica has no Bifrost catalog"))?;
        match catalog.table_uid(&table, caller.data_tenant_id).await {
            Ok(uid) => Ok(Some(uid)),
            Err(BifrostCatalogError::TableNotFound(_)) => Ok(None),
            Err(other) => Err(unavailable(other)),
        }
    }

    /// Authorizes `operation`'s read of the event table `table`, and returns
    /// whether it exists; an unwritten table needs `bifrost_query:read`.
    ///
    /// # Errors
    /// Returns the mapped permission denial.
    fn authorize_events(
        &self,
        caller: &Caller,
        table: Option<&TableUid>,
        operation: &str,
    ) -> Result<bool, WyrdError> {
        let permission = match table {
            Some(uid) => Permission {
                resource: Resource::BifrostQuery,
                action: Action::Read,
                scope: TableRef::new(BifrostNamespace::Rum, RumEventsTable::NAME)
                    .permission_scope(uid),
            },
            None => Permission::bifrost_query_read(),
        };
        audit::authorize(self.state, caller, &permission, operation, EVENTS)?;
        Ok(table.is_some())
    }

    /// Where `tenant`'s event reads run: nowhere when the table is
    /// unwritten, else under its SYSTEM principal granted only that table,
    /// resolved once for every statement of one request.
    async fn source(&self, tenant: DataTenantId, exists: bool) -> Source {
        if !exists {
            return Source::Unwritten;
        }
        let read_failed = |error: &dyn std::fmt::Display| {
            tracing::warn!(%error, "RUM events cannot be read");
            Source::Unreadable
        };
        let mut conn = match self.state.registry_tenant_conn(tenant).await {
            Ok(conn) => conn,
            Err(error) => return read_failed(&error),
        };
        let system = match system_principal_id(&mut conn).await {
            Ok(system) => system,
            Err(error) => return read_failed(&error),
        };
        if let Err(error) = conn.commit().await {
            return read_failed(&error);
        }
        let table = [TableRef::new(BifrostNamespace::Rum, RumEventsTable::NAME)];
        match SystemReadAuthority::resolve(self.state, tenant, system.map(PrincipalId::new), &table)
            .await
        {
            Ok(read) => Source::Ready(Box::new(read)),
            Err(error) => read_failed(&error),
        }
    }

    /// Validates `range`, authorizes `operation`'s event read of application
    /// `name`, and returns its reads.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for an invalid range, or the
    /// errors of [`Self::readable`].
    async fn events(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        range: &RumRange,
        operation: &str,
    ) -> Result<(RumApplicationRow, Events<'_, 's>), WyrdError> {
        range.validate().map_err(|error| invalid(&error))?;
        let (application, exists) = self.readable(caller, name, operation).await?;
        let events = Events {
            rum: self,
            sql: RumSql::new(application.application_id, range.clone()),
            source: self.source(caller.data_tenant_id, exists).await,
        };
        Ok((application, events))
    }

    /// One page of application `name`'s sessions in the query's range,
    /// latest first, optionally only those that viewed its page: one
    /// grouped statement.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for an invalid range or
    /// cursor, the errors of an event read, or query unavailability.
    pub async fn sessions(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        query: &RumPageQuery,
    ) -> Result<RumSessionList, WyrdError> {
        let (_, events) = self
            .events(caller, name, &query.range(), "rum.sessions.list")
            .await?;
        events
            .sessions(query.page.as_deref(), query.cursor.as_deref())
            .await
    }

    /// One page of one session's events in the query's range, in sequence
    /// order: one bounded statement.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for an invalid range, cursor
    /// or page filter, `WYRD_RUM_404_NOT_FOUND` for a session with no
    /// events, the errors of an event read, or query unavailability.
    pub async fn timeline(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        session_id: Uuid,
        query: &RumPageQuery,
    ) -> Result<RumSessionTimeline, WyrdError> {
        sessions_only(query)?;
        let (_, events) = self
            .events(caller, name, &query.range(), "rum.session.get")
            .await?;
        events.timeline(session_id, query.cursor.as_deref()).await
    }

    /// One page of application `name`'s errors in the query's range,
    /// grouped by exact type and message: one grouped statement.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for an invalid range, cursor
    /// or page filter, the errors of an event read, or query unavailability.
    pub async fn error_groups(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        query: &RumPageQuery,
    ) -> Result<RumErrorGroupList, WyrdError> {
        sessions_only(query)?;
        let (_, events) = self
            .events(caller, name, &query.range(), "rum.errors.list")
            .await?;
        events.error_groups(query.cursor.as_deref()).await
    }

    /// One error occurrence in `range` with its stack mapping: one bounded
    /// statement, then the matching artifact index and objects.
    ///
    /// Resolution reads the matching uploaded map at read time, so a late
    /// upload resolves earlier errors and a deleted artifact reads
    /// `unavailable`. Resolved frames are returned only when the caller holds
    /// `rum_source:read`; the original minified stack is always preserved.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for an invalid range,
    /// `WYRD_RUM_404_NOT_FOUND` for an unknown error event, the errors of an
    /// event read, or storage and query unavailability.
    pub async fn error_detail(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        event_id: Uuid,
        range: &RumRange,
    ) -> Result<RumErrorDetail, WyrdError> {
        let (application, events) = self.events(caller, name, range, "rum.error.get").await?;
        self.error_detail_of(caller, &application, &events, event_id)
            .await
    }

    /// Error `event_id` that `events` selects, with its stack mapping.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_404_NOT_FOUND` for an unknown error event, or
    /// storage and query unavailability.
    async fn error_detail_of(
        &self,
        caller: &Caller,
        application: &RumApplicationRow,
        events: &Events<'_, '_>,
        event_id: Uuid,
    ) -> Result<RumErrorDetail, WyrdError> {
        let operation = "rum.error.get";
        let name = &application.name;
        let event = events.error(event_id).await?;
        let source_access = audit::authorize(
            self.state,
            caller,
            &Permission::rum_source_read(),
            operation,
            &format!("rum_application:{name}"),
        )
        .is_ok();
        let (stack, debug_ids) = match &event.event.body {
            RumEventBody::Error { error } => (
                error.stack.as_deref().map(parse_stack).unwrap_or_default(),
                error.debug_ids.clone(),
            ),
            _ => (Vec::new(), BTreeMap::new()),
        };
        let mapping = if stack.is_empty() {
            RumStackMapping {
                status: RumMappingStatus::NotApplicable,
                source_access,
                frames: None,
            }
        } else {
            let (status, frames) = self
                .resolve(
                    caller,
                    application.application_id,
                    &event.release,
                    &stack,
                    &debug_ids,
                )
                .await?;
            RumStackMapping {
                status,
                source_access,
                frames: (source_access && status == RumMappingStatus::Resolved).then_some(frames),
            }
        };
        Ok(RumErrorDetail { event, mapping })
    }

    /// The mapping of `stack` against application `application_id`'s
    /// artifacts: a frame whose file names a build debug id in `debug_ids`
    /// resolves through the artifact uploaded under that debug id, and any
    /// other frame through the live artifact of `release` and its URL path.
    /// Only uploaded private objects are read; a frame URL is never fetched.
    /// An indexed object the store no longer holds, such as one a bucket
    /// lifecycle rule expired, reads as an unavailable map. Decoding and
    /// lookup run through [`off_worker`].
    ///
    /// # Errors
    /// Returns storage unavailability for a failing store, or an internal
    /// error when decoding panics.
    async fn resolve(
        &self,
        caller: &Caller,
        application_id: Uuid,
        release: &str,
        stack: &[wyrd_spec::rum::RumStackFrame],
        debug_ids: &BTreeMap<String, Uuid>,
    ) -> Result<(RumMappingStatus, Vec<RumResolvedFrame>), WyrdError> {
        /// Which artifact identity a frame resolves through.
        #[derive(Clone, PartialEq, Eq, Hash)]
        enum Identity {
            /// The build debug id the frame's file registered.
            Debug(Uuid),
            /// The release's minified asset path.
            Path(String),
        }
        let identity = |frame: &wyrd_spec::rum::RumStackFrame| {
            debug_ids.get(&frame.file).map_or_else(
                || Identity::Path(url_path(&frame.file)),
                |id| Identity::Debug(*id),
            )
        };
        let wanted: Vec<Uuid> = stack
            .iter()
            .filter_map(|frame| debug_ids.get(&frame.file).copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let paths: Vec<String> = stack
            .iter()
            .map(|frame| url_path(&frame.file))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut conn = self.conn(caller).await?;
        let matches =
            rum::rum_source_artifacts_current(&mut conn, application_id, release, &paths, &wanted)
                .await
                .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        // The newest artifact of each identity, and whether it is a tombstone.
        let current: HashMap<Identity, (Uuid, bool)> = matches
            .into_iter()
            .filter_map(|found| {
                let identity = match (found.debug_id, found.minified_path) {
                    (Some(id), _) => Identity::Debug(id),
                    (None, Some(path)) => Identity::Path(path),
                    (None, None) => return None,
                };
                Some((identity, (found.artifact_id, found.deleted)))
            })
            .collect();
        // A frame with a debug id but no debug-id artifact falls back to its path.
        let artifacts: Vec<Option<(Uuid, bool)>> = stack
            .iter()
            .map(|frame| {
                current
                    .get(&identity(frame))
                    .or_else(|| current.get(&Identity::Path(url_path(&frame.file))))
                    .copied()
            })
            .collect();
        if artifacts.iter().all(Option::is_none) {
            return Ok((RumMappingStatus::Unmatched, Vec::new()));
        }
        let tenant = caller.data_tenant_id;
        let storage = &self.state.storage;
        let resolved = resolve_maps(map_work(stack, &artifacts), |artifact_id| async move {
            let object = tenant_path::rum_source(tenant, application_id, artifact_id);
            match storage
                .get_object_bounded(&object, MAX_SOURCE_MAP_BYTES as u64)
                .await
            {
                Ok(bytes) => Ok(Some(bytes)),
                // Bucket lifecycle expired the object under its live index
                // row: the map is unavailable, the error is not.
                Err(StorageError::ObjectNotFound { .. }) => Ok(None),
                Err(other) => Err(unavailable(other)),
            }
        })
        .await?;
        if resolved.iter().all(Option::is_none) {
            return Ok((RumMappingStatus::Unavailable, Vec::new()));
        }
        let mut originals: Vec<Option<RumStackFrame>> = vec![None; stack.len()];
        for (index, original) in resolved.into_iter().flatten().flatten() {
            originals[index] = original;
        }
        let frames: Vec<RumResolvedFrame> = stack
            .iter()
            .cloned()
            .zip(originals)
            .map(|(minified, original)| RumResolvedFrame { original, minified })
            .collect();
        let status = if frames.iter().any(|frame| frame.original.is_some()) {
            RumMappingStatus::Resolved
        } else {
            RumMappingStatus::Unmatched
        };
        Ok((status, frames))
    }

    /// Browser performance of application `name` in `range`: seven
    /// statements, at most four at a time, answered together once all
    /// settle. A failed statement is named in `problems` and fails no other.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for an invalid range, or the
    /// errors of authorizing an event read.
    pub async fn performance(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        range: &RumRange,
    ) -> Result<RumPerformance, WyrdError> {
        let (_, events) = self
            .events(caller, name, range, "rum.performance.get")
            .await?;
        Ok(events.performance().await)
    }

    /// One explorer read: the application (named, or the caller's first
    /// readable one), the first selector page when asked, the requested
    /// view, the open error group's occurrences, and the open error or else
    /// session, from one shared application lookup, catalog lookup and read
    /// authority.
    ///
    /// The selector page and the selected application are one statement.
    /// Each section authorizes and audits its own event read and runs
    /// beside the others; a refused or failed section is named in
    /// `problems` and never fails the rest. A missing or refused
    /// application reads no section, and an unrequested section reads
    /// nothing.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for an invalid query, or
    /// storage unavailability when the application lookup or the Bifrost
    /// catalog cannot answer.
    pub async fn explorer(
        &self,
        caller: &Caller,
        query: &RumExplorerQuery,
    ) -> Result<RumExplorer, WyrdError> {
        query.validate().map_err(|error| invalid(&error))?;
        let mut answer = RumExplorer {
            applications: None,
            application: None,
            sessions: None,
            errors: None,
            performance: None,
            occurrences: None,
            timeline: None,
            error: None,
            problems: Vec::new(),
        };
        let page = match (query.applications, &query.app) {
            (true, _) => RumApplicationPage::default()
                .limit()
                .map_err(|error| invalid(&error))?,
            (false, None) => 1,
            (false, Some(_)) => 0,
        };
        let mut conn = self.conn(caller).await?;
        let (listed, selected) = self
            .application_page(caller, &mut conn, None, page, query.app.as_ref())
            .await?;
        conn.commit().await.map_err(unavailable)?;
        let first = listed.rows.first().cloned();
        if query.applications {
            answer.applications = Some(listed.into_view()?);
        }
        let row = match &query.app {
            Some(name) => selected.ok_or_else(|| not_found("application", name.as_str())),
            None => match first {
                Some(row) => Ok(row),
                None => return Ok(answer),
            },
        };
        let row = row.and_then(|row| {
            self.authorize_application(caller, &row, Action::Read, "rum.explorer.get")
                .map(|()| row)
        });
        let row = match row {
            Ok(row) => row,
            Err(error) => {
                answer.problems.push(RumSectionProblem {
                    section: RumExplorerSection::Application,
                    problem: error.problem(),
                });
                return Ok(answer);
            }
        };
        answer.application = Some(Self::view(row.clone())?);
        let detail = match (query.error, query.session) {
            (Some(_), _) => Some((RumExplorerSection::Error, "rum.error.get")),
            (None, Some(_)) => Some((RumExplorerSection::Timeline, "rum.session.get")),
            (None, None) => None,
        };
        let requested = [
            query.tab.map(|tab| match tab {
                RumExplorerTab::Sessions => (RumExplorerSection::Sessions, "rum.sessions.list"),
                RumExplorerTab::Errors => (RumExplorerSection::Errors, "rum.errors.list"),
                RumExplorerTab::Performance => {
                    (RumExplorerSection::Performance, "rum.performance.get")
                }
            }),
            query
                .group()
                .map(|_| (RumExplorerSection::Occurrences, "rum.errors.list")),
            detail,
        ];
        if requested.iter().all(Option::is_none) {
            return Ok(answer);
        }
        let table = self.event_table(caller).await?;
        // Each requested section's own authorization, audited under its operation.
        let [view, group, detail] = requested.map(|section| {
            section.map(|(section, operation)| {
                (
                    section,
                    self.authorize_events(caller, table.as_ref(), operation),
                )
            })
        });
        let authorized = [&view, &group, &detail]
            .into_iter()
            .flatten()
            .any(|(_, allowed)| allowed.is_ok());
        let events = Events {
            rum: self,
            sql: RumSql::new(row.application_id, query.range()),
            source: if authorized {
                self.source(caller.data_tenant_id, table.is_some()).await
            } else {
                Source::Unwritten
            },
        };
        let events = &events;
        let view = async {
            let (section, allowed) = view?;
            let read = match allowed {
                Err(error) => Err(error),
                Ok(_) => match section {
                    RumExplorerSection::Sessions => events
                        .sessions(query.page.as_deref(), query.cursor.as_deref())
                        .await
                        .map(View::Sessions),
                    RumExplorerSection::Errors => events
                        .error_groups(query.cursor.as_deref())
                        .await
                        .map(View::Errors),
                    _ => Ok(View::Performance(events.performance().await)),
                },
            };
            Some((section, read))
        };
        let group = async {
            let (_, allowed) = group?;
            let (error_type, message) = query.group()?;
            Some(match allowed {
                Err(error) => Err(error),
                Ok(_) => {
                    events
                        .occurrences(error_type, message, query.occurrence_cursor.as_deref())
                        .await
                }
            })
        };
        let detail = async {
            let (_, allowed) = detail?;
            if let Err(error) = allowed {
                return Some(match query.error {
                    Some(_) => (Err(error), None),
                    None => (Ok(None), Some(Err(error))),
                });
            }
            Some(match (query.error, query.session) {
                (Some(event_id), _) => (
                    self.error_detail_of(caller, &row, events, event_id)
                        .await
                        .map(Some),
                    None,
                ),
                (None, Some(session_id)) => (
                    Ok(None),
                    Some(
                        events
                            .timeline(session_id, query.event_cursor.as_deref())
                            .await,
                    ),
                ),
                (None, None) => (Ok(None), None),
            })
        };
        let (view, group, detail) = tokio::join!(view, group, detail);
        let problems = &mut answer.problems;
        if let Some((section, read)) = view {
            match settle(problems, section, Some(read)) {
                Some(View::Sessions(sessions)) => answer.sessions = Some(sessions),
                Some(View::Errors(errors)) => answer.errors = Some(errors),
                Some(View::Performance(performance)) => answer.performance = Some(performance),
                None => {}
            }
        }
        answer.occurrences = settle(problems, RumExplorerSection::Occurrences, group);
        if let Some((error, timeline)) = detail {
            answer.error = settle(problems, RumExplorerSection::Error, Some(error)).flatten();
            answer.timeline = settle(problems, RumExplorerSection::Timeline, timeline);
        }
        Ok(answer)
    }
}

/// Refuses a page filter on a read other than the session list.
///
/// # Errors
/// Returns `WYRD_RUM_400_INVALID_REQUEST` naming `page`.
fn sessions_only(query: &RumPageQuery) -> Result<(), WyrdError> {
    match query.page {
        Some(_) => Err(invalid(&RumContractError::new(
            "page",
            "filters the session list only",
        ))),
        None => Ok(()),
    }
}

/// The explorer view one read answered.
enum View {
    /// The session list.
    Sessions(RumSessionList),
    /// The error groups.
    Errors(RumErrorGroupList),
    /// The performance summary.
    Performance(RumPerformance),
}

/// The value of a requested section `read`, or `None` with its refusal
/// recorded in `problems`; `None` too for a section not requested.
fn settle<T>(
    problems: &mut Vec<RumSectionProblem>,
    section: RumExplorerSection,
    read: Option<Result<T, WyrdError>>,
) -> Option<T> {
    match read? {
        Ok(value) => Some(value),
        Err(error) => {
            problems.push(RumSectionProblem {
                section,
                problem: error.problem(),
            });
            None
        }
    }
}

/// Where one request's event reads run.
enum Source {
    /// The tenant never wrote the table: every read is empty.
    Unwritten,
    /// The read authority did not resolve: every read is unavailable.
    Unreadable,
    /// The tenant SYSTEM principal's read authority over the table.
    Ready(Box<SystemReadAuthority>),
}

/// One request's event reads of one application over one range, each one
/// bound statement under the request's one read authority.
struct Events<'r, 's> {
    /// The owning workflows.
    rum: &'r Rum<'s>,
    /// The application's statements over the range.
    sql: RumSql,
    /// Where the statements run.
    source: Source,
}

/// The first [`RUM_PAGE_ROWS`] of `rows`, and the cursor `next` builds from
/// the last of them when a further row was read.
fn paged<T>(mut rows: Vec<T>, next: impl FnOnce(&T) -> String) -> (Vec<T>, Option<String>) {
    let more = rows.len() > RUM_PAGE_ROWS;
    rows.truncate(RUM_PAGE_ROWS);
    let cursor = rows.last().filter(|_| more).map(next);
    (rows, cursor)
}

impl Events<'_, '_> {
    /// Runs `statement`, its batches in order; none when the table is
    /// unwritten.
    ///
    /// # Errors
    /// Returns query visibility unavailability when the read authority did
    /// not resolve, or the query's own error; a table not yet written reads
    /// as no batches.
    async fn rows(&self, statement: Statement) -> Result<Vec<RecordBatch>, WyrdError> {
        let read = match &self.source {
            Source::Unwritten => return Ok(Vec::new()),
            Source::Unreadable => return Err(BifrostError::QueryVisibilityUnavailable.into()),
            Source::Ready(read) => read,
        };
        let state = self.rum.state;
        let query = ScheduledQueryCaller::new(
            state.clone(),
            read.for_statement().into_context(),
            CancellationToken::new(),
        );
        let mut batches = Vec::new();
        let run = query.run_with(
            BifrostQueryRequest {
                params: statement.params,
                sql: statement.sql,
                deadline_ms: Some(i64::try_from(self.rum.budget().as_millis()).unwrap_or(i64::MAX)),
                profile: false,
                row_limit: None,
            },
            |batch| {
                batches.push(batch);
                Ok(())
            },
        );
        match run.await {
            Err(error) if error.code() == TABLE_NOT_FOUND => {}
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        Ok(batches)
    }

    /// One page of sessions, optionally only those that viewed `page`.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for a foreign cursor, or query
    /// unavailability.
    async fn sessions(
        &self,
        page: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<RumSessionList, WyrdError> {
        let statement = self
            .sql
            .sessions(page, cursor)
            .map_err(|error| invalid(&error))?;
        let mut sessions = Vec::new();
        for batch in self.rows(statement).await? {
            let columns = Columns(&batch);
            for row in 0..batch.num_rows() {
                sessions.push(RumSessionSummary {
                    session_id: columns.uuid("session_id", row)?,
                    first_seen: columns.time("first_seen", row)?,
                    last_seen: columns.time("last_seen", row)?,
                    release: columns.text("release", row)?.unwrap_or_default(),
                    environment: columns.text("environment", row)?.unwrap_or_default(),
                    views: columns.count("views", row)?,
                    errors: columns.count("errors", row)?,
                    events: columns.count("events", row)?,
                    sample_rate: columns.float("sample_rate", row)?.unwrap_or(1.0),
                });
            }
        }
        let (sessions, next_cursor) = paged(sessions, |last| {
            self.sql
                .after_session(page, last.last_seen, last.session_id)
        });
        Ok(RumSessionList {
            sessions,
            next_cursor,
        })
    }

    /// One page of session `session_id`'s events.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for a foreign cursor,
    /// `WYRD_RUM_404_NOT_FOUND` for a session with no events in range, or
    /// query unavailability.
    async fn timeline(
        &self,
        session_id: Uuid,
        cursor: Option<&str>,
    ) -> Result<RumSessionTimeline, WyrdError> {
        let statement = self
            .sql
            .timeline(session_id, cursor)
            .map_err(|error| invalid(&error))?;
        let events = self.stored(statement).await?;
        if events.is_empty() && cursor.is_none() {
            return Err(not_found("session", &session_id.to_string()));
        }
        let (events, next_cursor) = paged(events, |last| {
            self.sql.after_event(
                session_id,
                i64::try_from(last.event.sequence).unwrap_or(i64::MAX),
                last.event.client_time,
                last.event.event_id,
            )
        });
        Ok(RumSessionTimeline {
            session_id,
            events,
            next_cursor,
        })
    }

    /// The stored events `statement` selects.
    ///
    /// # Errors
    /// Returns the errors of [`Self::rows`], or query visibility
    /// unavailability for a malformed `event` column.
    async fn stored(&self, statement: Statement) -> Result<Vec<RumStoredEvent>, WyrdError> {
        let mut events = Vec::new();
        for batch in self.rows(statement).await? {
            let columns = Columns(&batch);
            let event = batch
                .column_by_name("event")
                .ok_or_else(|| columns.malformed("event"))?;
            for row in 0..batch.num_rows() {
                let value = variant_cell_to_json(event.as_ref(), row)
                    .map_err(|_| columns.malformed("event"))?;
                events.push(RumStoredEvent {
                    event: serde_json::from_value(value).map_err(|_| columns.malformed("event"))?,
                    release: columns.text("release", row)?.unwrap_or_default(),
                    environment: columns.text("environment", row)?.unwrap_or_default(),
                    sample_rate: columns.float("sample_rate", row)?.unwrap_or(1.0),
                    ingested_at: columns.time("ingested_at", row)?,
                });
            }
        }
        Ok(events)
    }

    /// One page of error groups.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for a foreign cursor, or query
    /// unavailability.
    async fn error_groups(&self, cursor: Option<&str>) -> Result<RumErrorGroupList, WyrdError> {
        let statement = self
            .sql
            .error_groups(cursor)
            .map_err(|error| invalid(&error))?;
        let mut groups = Vec::new();
        for batch in self.rows(statement).await? {
            let columns = Columns(&batch);
            for row in 0..batch.num_rows() {
                groups.push(RumErrorGroup {
                    error_type: columns.text("error_type", row)?.unwrap_or_default(),
                    message: columns.text("message", row)?.unwrap_or_default(),
                    occurrences: columns.count("occurrences", row)?,
                    sessions_estimate: columns.count("sessions_estimate", row)?,
                    last_seen: columns.time("last_seen", row)?,
                });
            }
        }
        let (groups, next_cursor) = paged(groups, |last| {
            self.sql.after_group(
                last.occurrences,
                last.last_seen,
                &last.error_type,
                &last.message,
            )
        });
        Ok(RumErrorGroupList {
            groups,
            next_cursor,
        })
    }

    /// One page of the exact error group's occurrences.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for a foreign cursor, or query
    /// unavailability.
    async fn occurrences(
        &self,
        error_type: &str,
        message: &str,
        cursor: Option<&str>,
    ) -> Result<RumErrorOccurrenceList, WyrdError> {
        let statement = self
            .sql
            .occurrences(error_type, message, cursor)
            .map_err(|error| invalid(&error))?;
        let mut occurrences = Vec::new();
        for batch in self.rows(statement).await? {
            let columns = Columns(&batch);
            for row in 0..batch.num_rows() {
                occurrences.push(RumErrorOccurrence {
                    event_id: columns.uuid("event_id", row)?,
                    ingested_at: columns.time("ingested_at", row)?,
                    client_time: columns.time("client_time", row)?,
                    session_id: columns.uuid("session_id", row)?,
                    view_id: columns
                        .text("view_id", row)?
                        .map(|id| Uuid::parse_str(&id).map_err(|_| columns.malformed("view_id")))
                        .transpose()?,
                    release: columns.text("release", row)?.unwrap_or_default(),
                    environment: columns.text("environment", row)?.unwrap_or_default(),
                });
            }
        }
        let (occurrences, next_cursor) = paged(occurrences, |last| {
            self.sql
                .after_occurrence(error_type, message, last.ingested_at, last.event_id)
        });
        Ok(RumErrorOccurrenceList {
            occurrences,
            next_cursor,
        })
    }

    /// The one error event `event_id` in range.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_404_NOT_FOUND` for an unknown error event, or query
    /// unavailability.
    async fn error(&self, event_id: Uuid) -> Result<RumStoredEvent, WyrdError> {
        self.stored(self.sql.error(event_id))
            .await?
            .pop()
            .ok_or_else(|| not_found("error event", &event_id.to_string()))
    }

    /// The seven performance sections, at most four statements at a time;
    /// each failure is named in `problems` and fails no other section.
    async fn performance(&self) -> RumPerformance {
        let interval = ResolvedRange {
            from: self.sql.range().from,
            to: self.sql.range().to,
        }
        .bucket();
        let statements = [
            (RumPerformanceSection::Vitals, self.sql.vitals()),
            (
                RumPerformanceSection::LcpTrend,
                self.sql.trend(RumVitalName::Lcp, interval),
            ),
            (
                RumPerformanceSection::InpTrend,
                self.sql.trend(RumVitalName::Inp, interval),
            ),
            (
                RumPerformanceSection::ClsTrend,
                self.sql.trend(RumVitalName::Cls, interval),
            ),
            (RumPerformanceSection::Pages, self.sql.pages()),
            (RumPerformanceSection::Resources, self.sql.resources()),
            (RumPerformanceSection::Sampling, self.sql.sampling()),
        ];
        let settled: Vec<_> = futures_util::stream::iter(statements)
            .map(|(section, statement)| async move { (section, self.rows(statement).await) })
            .buffer_unordered(PERFORMANCE_READS)
            .collect()
            .await;
        let mut performance = RumPerformance {
            vitals: None,
            lcp_trend: None,
            inp_trend: None,
            cls_trend: None,
            pages: None,
            resources: None,
            sampling: None,
            problems: Vec::new(),
        };
        for (section, batches) in settled {
            let decoded = batches.and_then(|batches| {
                match section {
                    RumPerformanceSection::Vitals => performance.vitals = Some(vitals(&batches)?),
                    RumPerformanceSection::LcpTrend => {
                        performance.lcp_trend = Some(trend(&batches)?);
                    }
                    RumPerformanceSection::InpTrend => {
                        performance.inp_trend = Some(trend(&batches)?);
                    }
                    RumPerformanceSection::ClsTrend => {
                        performance.cls_trend = Some(trend(&batches)?);
                    }
                    RumPerformanceSection::Pages => performance.pages = Some(pages(&batches)?),
                    RumPerformanceSection::Resources => {
                        performance.resources = Some(resources(&batches)?);
                    }
                    RumPerformanceSection::Sampling => {
                        performance.sampling = Some(sampling(&batches)?);
                    }
                }
                Ok(())
            });
            if let Err(error) = decoded {
                performance.problems.push(RumPerformanceProblem {
                    section,
                    problem: error.problem(),
                });
            }
        }
        performance
            .problems
            .sort_by_key(|problem| problem.section as u8);
        performance
    }
}

/// Performance statements one request runs at once.
const PERFORMANCE_READS: usize = 4;

/// One summary per vital, unmeasured vitals unknown with no views.
///
/// # Errors
/// Returns query visibility unavailability for a malformed column.
fn vitals(batches: &[RecordBatch]) -> Result<Vec<RumVitalSummary>, WyrdError> {
    let mut vitals: Vec<RumVitalSummary> = RumVitalName::ALL
        .iter()
        .map(|vital| RumVitalSummary {
            name: *vital,
            unit: vital.unit(),
            measured_views: 0,
            p75: None,
        })
        .collect();
    for batch in batches {
        let columns = Columns(batch);
        for row in 0..batch.num_rows() {
            let name = columns.text("name", row)?;
            if let Some(summary) = vitals
                .iter_mut()
                .find(|summary| Some(summary.name.as_str()) == name.as_deref())
            {
                summary.measured_views = columns.count("measured_views", row)?;
                summary.p75 = columns.float("p75", row)?;
            }
        }
    }
    Ok(vitals)
}

/// A vital trend's buckets, in time order.
///
/// # Errors
/// Returns query visibility unavailability for a malformed column.
fn trend(batches: &[RecordBatch]) -> Result<Vec<RumVitalPoint>, WyrdError> {
    let mut points = Vec::new();
    for batch in batches {
        let columns = Columns(batch);
        for row in 0..batch.num_rows() {
            points.push(RumVitalPoint {
                at: columns.time("at", row)?,
                measured_views: columns.count("measured_views", row)?,
                p75: columns.float("p75", row)?,
            });
        }
    }
    Ok(points)
}

/// The slow-page preview.
///
/// # Errors
/// Returns query visibility unavailability for a malformed column.
fn pages(batches: &[RecordBatch]) -> Result<Vec<RumPageSummary>, WyrdError> {
    let mut pages = Vec::new();
    for batch in batches {
        let columns = Columns(batch);
        for row in 0..batch.num_rows() {
            pages.push(RumPageSummary {
                page: columns.text("page", row)?.unwrap_or_default(),
                views: columns.count("views", row)?,
                lcp_views: columns.count("lcp_views", row)?,
                inp_views: columns.count("inp_views", row)?,
                cls_views: columns.count("cls_views", row)?,
                lcp_p75_ms: columns.float("lcp_p75_ms", row)?,
                inp_p75_ms: columns.float("inp_p75_ms", row)?,
                cls_p75: columns.float("cls_p75", row)?,
            });
        }
    }
    Ok(pages)
}

/// The slow-request preview.
///
/// # Errors
/// Returns query visibility unavailability for a malformed column.
fn resources(batches: &[RecordBatch]) -> Result<Vec<RumResourceSummary>, WyrdError> {
    let mut resources = Vec::new();
    for batch in batches {
        let columns = Columns(batch);
        for row in 0..batch.num_rows() {
            resources.push(RumResourceSummary {
                method: columns.text("method", row)?.unwrap_or_default(),
                url: columns.text("url", row)?.unwrap_or_default(),
                requests: columns.count("requests", row)?,
                failures: columns.count("failures", row)?,
                failure_percent: columns.float("failure_percent", row)?.unwrap_or_default(),
                p75_ms: columns.float("p75_ms", row)?,
            });
        }
    }
    Ok(resources)
}

/// The observed sampling rates; both unknown when no event was received.
///
/// # Errors
/// Returns query visibility unavailability for a malformed column.
fn sampling(batches: &[RecordBatch]) -> Result<RumSampling, WyrdError> {
    let mut sampling = RumSampling {
        min_sample_rate: None,
        max_sample_rate: None,
    };
    for batch in batches.iter().filter(|batch| batch.num_rows() > 0) {
        let columns = Columns(batch);
        sampling.min_sample_rate = columns.float("min_sample_rate", 0)?;
        sampling.max_sample_rate = columns.float("max_sample_rate", 0)?;
    }
    Ok(sampling)
}

/// One readable page of the application selector.
struct Listed {
    /// Readable applications, by name.
    rows: Vec<RumApplicationRow>,
    /// The name to continue after, when more applications follow.
    next_after: Option<String>,
}

impl Listed {
    /// The wire page.
    ///
    /// # Errors
    /// Returns an internal error when a stored name is invalid.
    fn into_view(self) -> Result<RumApplicationList, WyrdError> {
        let invalid = |_| WyrdError::internal("stored RUM application is invalid");
        Ok(RumApplicationList {
            applications: self
                .rows
                .into_iter()
                .map(Rum::view)
                .collect::<Result<_, _>>()?,
            next_after: self
                .next_after
                .map(RumApplicationName::new)
                .transpose()
                .map_err(invalid)?,
        })
    }
}

/// The distinct live artifacts a stack resolves through, each with the
/// frames it maps as (frame index, line, column). Resolution reads each
/// entry's object once, so object reads are bounded by distinct artifacts,
/// never by frames, and a tombstoned artifact is never read.
fn map_work(
    stack: &[RumStackFrame],
    artifacts: &[Option<(Uuid, bool)>],
) -> BTreeMap<Uuid, Vec<(usize, u32, u32)>> {
    let mut work: BTreeMap<Uuid, Vec<(usize, u32, u32)>> = BTreeMap::new();
    for (index, (frame, artifact)) in stack.iter().zip(artifacts).enumerate() {
        if let Some((artifact_id, false)) = artifact {
            work.entry(*artifact_id)
                .or_default()
                .push((index, frame.line, frame.column));
        }
    }
    work
}

/// Reads each artifact of `work` once through `get` and resolves only that
/// map's own frames, at most [`DECODE_PERMITS`] artifacts at a time. A
/// decode permit is taken before the object is read, so no more than that
/// many maps' bytes are held at once, and each map's bytes are dropped once
/// its frames resolve. `get` answers `None` for a missing object, which
/// resolves to `None` without another read.
///
/// # Errors
/// Returns the first error `get` returns, or an internal error when a
/// decode panics.
async fn resolve_maps<F, Fut>(
    work: BTreeMap<Uuid, Vec<(usize, u32, u32)>>,
    get: F,
) -> Result<Vec<Option<Resolved>>, WyrdError>
where
    F: Fn(Uuid) -> Fut,
    Fut: Future<Output = Result<Option<Vec<u8>>, WyrdError>>,
{
    futures_util::stream::iter(work)
        .map(|(artifact_id, frames)| {
            let get = &get;
            async move {
                let permit = admit().await;
                let Some(bytes) = get(artifact_id).await? else {
                    return Ok(None);
                };
                admitted(permit, move || {
                    let map = SourceMap::parse(&bytes).ok()?;
                    drop(bytes);
                    Some(
                        frames
                            .into_iter()
                            .map(|(index, line, column)| (index, map.lookup(line, column)))
                            .collect(),
                    )
                })
                .await
            }
        })
        .buffer_unordered(DECODE_PERMITS)
        .try_collect()
        .await
}

/// The server-stamped context every row of one accepted batch shares.
struct RowContext<'a> {
    /// The stored application.
    application: &'a RumApplicationRow,
    /// The validated batch.
    batch: &'a RumBatch,
    /// The exact Service Card version the release names: the workload that
    /// ran in the browser and the rows' subject, so a Service-scoped read of
    /// that version's population includes them.
    card_uid: &'a str,
}

impl RowContext<'_> {
    /// The staged `bifrost.rum.events` row of `event`, accepted at
    /// `ingested_at` microseconds.
    ///
    /// # Errors
    /// Returns an internal error when `event` cannot be encoded as the
    /// row's variant document.
    fn row(&self, event: &RumEvent, ingested_at: i64) -> Result<StagedRow, WyrdError> {
        let projection =
            |error: &dyn std::fmt::Display| WyrdError::internal(format!("RUM row: {error}"));
        let document = serde_json::to_value(event).map_err(|error| projection(&error))?;
        let variant = EncodedVariant::from_json(&document)
            .map_err(|error| projection(&format!("{error:?}")))?;
        let (mut name, mut method, mut status, mut duration, mut outcome) =
            (None, None, None, None, None);
        let (mut trace, mut span, mut error_type, mut message, mut value) =
            (None, None, None, None, None);
        let mut vital_support: Option<String> = None;
        match &event.body {
            RumEventBody::View { view } => {
                name = Some(view.name.as_str());
                let support = view.vital_support;
                vital_support = Some(
                    [
                        (support.lcp, "LCP"),
                        (support.inp, "INP"),
                        (support.cls, "CLS"),
                    ]
                    .into_iter()
                    .filter_map(|(supported, vital)| supported.then_some(vital))
                    .collect::<Vec<_>>()
                    .join(","),
                );
            }
            RumEventBody::Resource { resource } => {
                name = Some(resource.url.as_str());
                method = Some(resource.method.as_str());
                status = resource.status_code.map(i64::from);
                duration = Some(resource.duration_ms);
                outcome = Some(match resource.outcome {
                    wyrd_spec::rum::RumResourceOutcome::Ok => "ok",
                    wyrd_spec::rum::RumResourceOutcome::Error => "error",
                    wyrd_spec::rum::RumResourceOutcome::Aborted => "aborted",
                });
                trace = resource.trace_id.as_deref();
                span = resource.span_id.as_deref();
            }
            RumEventBody::Error { error } => {
                error_type = Some(error.error_type.as_str());
                message = Some(error.message.as_str());
            }
            RumEventBody::Action { action } => {
                name = Some(action.name.as_str());
                duration = action.duration_ms;
            }
            RumEventBody::LongTask { long_task } => duration = Some(long_task.duration_ms),
            RumEventBody::Vital { vital } => {
                name = Some(vital.name.as_str());
                value = Some(vital.value);
            }
        }
        let application_id = self.application.application_id.to_string();
        let (event_id, batch_id, session_id) = (
            event.event_id.to_string(),
            self.batch.batch_id.to_string(),
            event.session_id.to_string(),
        );
        let view_id = event.view_id.map(|id| id.to_string());

        let mut variant = Some(variant);
        let cells = SCHEMA
            .fields()
            .iter()
            .map(|field| match field.name().as_str() {
                "application" => Cell::text(Some(self.application.name.as_str())),
                "application_id" => Cell::text(Some(application_id.as_str())),
                "event_id" => Cell::text(Some(event_id.as_str())),
                "batch_id" => Cell::text(Some(batch_id.as_str())),
                "session_id" => Cell::text(Some(session_id.as_str())),
                "view_id" => Cell::text(view_id.as_deref()),
                "sequence" => Cell::Int(Some(i64::try_from(event.sequence).unwrap_or(i64::MAX))),
                "kind" => Cell::text(Some(event.body.kind())),
                "client_time" => Cell::Micros(Some(micros(event.client_time))),
                "ingested_at" => Cell::Micros(Some(ingested_at)),
                "release" | "service_version" | "subject_version" => {
                    Cell::text(Some(self.batch.release.as_str()))
                }
                "environment" | "deployment_environment" => {
                    Cell::text(Some(self.batch.environment.as_str()))
                }
                "sample_rate" => Cell::Float(Some(self.batch.sample_rate)),
                "user_id" => Cell::text(event.user_id.as_deref()),
                "name" => Cell::text(name),
                "method" => Cell::text(method),
                "status_code" => Cell::Int(status),
                "duration_ms" => Cell::Float(duration),
                "outcome" => Cell::text(outcome),
                "trace_id" => Cell::text(trace),
                "span_id" => Cell::text(span),
                "error_type" => Cell::text(error_type),
                "message" => Cell::text(message),
                "value" => Cell::Float(value),
                "vital_support" => Cell::text(vital_support.as_deref()),
                "event" => Cell::Variant(variant.take()),
                "service_name" | "subject_name" => {
                    Cell::text(Some(self.application.service_name.as_str()))
                }
                "subject_kind" => Cell::text(Some(CardKind::Service.wire_name())),
                WORKLOAD_CARD_UID | SUBJECT_CARD_UID => Cell::text(Some(self.card_uid)),
                _ => Cell::text(None::<&str>),
            })
            .collect();
        StagedRow::new(Arc::clone(&SCHEMA), cells).map_err(|error| projection(&error))
    }
}

/// One source map's resolved frames: each frame's stack index and its
/// original location, `None` where the map has no mapping.
type Resolved = Vec<(usize, Option<RumStackFrame>)>;

/// Typed access to one query result batch's columns.
struct Columns<'a>(&'a RecordBatch);

impl Columns<'_> {
    /// The refusal of a malformed result column.
    fn malformed(&self, column: &str) -> WyrdError {
        tracing::warn!(column, "a RUM query result column is malformed");
        WyrdError::from(BifrostError::QueryVisibilityUnavailable)
    }

    /// Text at `row` of `column`, whichever string layout the plan chose
    /// (a `UNION ALL` of sections may coerce text to a view layout).
    ///
    /// # Errors
    /// Returns query visibility unavailability when `column` is missing or
    /// is not text.
    fn text(&self, column: &str, row: usize) -> Result<Option<String>, WyrdError> {
        let array = self
            .0
            .column_by_name(column)
            .ok_or_else(|| self.malformed(column))?;
        if !matches!(
            array.data_type(),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        ) {
            return Err(self.malformed(column));
        }
        let value =
            arrow::compute::cast(array, &DataType::Utf8).map_err(|_| self.malformed(column))?;
        let strings = value
            .as_string_opt::<i32>()
            .ok_or_else(|| self.malformed(column))?;
        Ok(strings.is_valid(row).then(|| strings.value(row).to_owned()))
    }

    /// A UUID at `row` of `column`.
    ///
    /// # Errors
    /// Returns query visibility unavailability when `column` is missing,
    /// null, or not a UUID.
    fn uuid(&self, column: &str, row: usize) -> Result<Uuid, WyrdError> {
        self.text(column, row)?
            .and_then(|text| Uuid::parse_str(&text).ok())
            .ok_or_else(|| self.malformed(column))
    }

    /// A non-negative count at `row` of `column`.
    ///
    /// # Errors
    /// Returns query visibility unavailability when `column` is missing or
    /// not an integer.
    fn count(&self, column: &str, row: usize) -> Result<u64, WyrdError> {
        let array = self
            .0
            .column_by_name(column)
            .ok_or_else(|| self.malformed(column))?;
        let value =
            arrow::compute::cast(array, &DataType::Int64).map_err(|_| self.malformed(column))?;
        let ints = value.as_primitive::<Int64Type>();
        Ok(u64::try_from(if ints.is_valid(row) {
            ints.value(row)
        } else {
            0
        })
        .unwrap_or_default())
    }

    /// A float at `row` of `column`.
    ///
    /// # Errors
    /// Returns query visibility unavailability when `column` is missing or
    /// not numeric.
    fn float(&self, column: &str, row: usize) -> Result<Option<f64>, WyrdError> {
        let array = self
            .0
            .column_by_name(column)
            .ok_or_else(|| self.malformed(column))?;
        let value =
            arrow::compute::cast(array, &DataType::Float64).map_err(|_| self.malformed(column))?;
        let floats = value.as_primitive::<Float64Type>();
        Ok(floats.is_valid(row).then(|| floats.value(row)))
    }

    /// A UTC instant at `row` of `column`.
    ///
    /// # Errors
    /// Returns query visibility unavailability when `column` is missing,
    /// null, or not a timestamp.
    fn time(&self, column: &str, row: usize) -> Result<DateTime<Utc>, WyrdError> {
        let array = self
            .0
            .column_by_name(column)
            .ok_or_else(|| self.malformed(column))?;
        let value = arrow::compute::cast(
            array,
            &DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, None),
        )
        .map_err(|_| self.malformed(column))?;
        let stamps = value.as_primitive::<TimestampMicrosecondType>();
        stamps
            .is_valid(row)
            .then(|| DateTime::from_timestamp_micros(stamps.value(row)))
            .flatten()
            .ok_or_else(|| self.malformed(column))
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;
    use wyrd_spec::rum::RumStackFrame;

    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{DECODE_PERMITS, map_work, resolve_maps};

    /// A minified frame of `file` at `line`.
    fn frame(file: &str, line: u32) -> RumStackFrame {
        RumStackFrame {
            function: None,
            file: file.to_owned(),
            line,
            column: 1,
        }
    }

    /// Object reads follow distinct live artifacts, never frames: fifty
    /// frames through one map are one read whether or not the object still
    /// exists, a tombstoned map is never read, and each map carries exactly
    /// its own frames.
    ///
    /// # Panics
    /// Panics when the work list differs.
    #[test]
    fn object_reads_follow_distinct_live_artifacts_not_frames() {
        let (one, two, gone) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let mut stack: Vec<RumStackFrame> = (1..=50).map(|line| frame("/app.js", line)).collect();
        let mut artifacts = vec![Some((one, false)); 50];
        stack.extend([
            frame("/vendor.js", 7),
            frame("/old.js", 3),
            frame("/none.js", 1),
        ]);
        artifacts.extend([Some((two, false)), Some((gone, true)), None]);

        let work = map_work(&stack, &artifacts);

        assert_eq!(work.keys().copied().collect::<Vec<_>>().len(), 2);
        assert_eq!(work[&one].len(), 50);
        assert_eq!(work[&two], [(50, 7, 1)]);
        assert!(!work.contains_key(&gone), "a tombstone is never read");
    }

    /// A map of `add` minified onto line 1, column 11.
    const MAP: &str =
        r#"{"version":3,"sources":["src/math.ts"],"names":["add"],"mappings":"AAAA,UAAAA,iBACE;"}"#;

    /// Fifty frames through one expired map read its object exactly once
    /// and resolve to an unavailable map; the same frames through a present
    /// map are one read too, resolving every frame.
    ///
    /// # Panics
    /// Panics when the object reads or resolutions differ.
    #[tokio::test]
    async fn fifty_frames_through_one_map_read_its_object_once() {
        let artifact = Uuid::now_v7();
        let stack: Vec<RumStackFrame> = (0..50).map(|_| frame("/app.js", 1)).collect();
        let artifacts = vec![Some((artifact, false)); 50];
        for present in [false, true] {
            let reads = AtomicUsize::new(0);
            let resolved = resolve_maps(map_work(&stack, &artifacts), |_| {
                reads.fetch_add(1, Ordering::SeqCst);
                async move { Ok(present.then(|| MAP.as_bytes().to_vec())) }
            })
            .await
            .expect("maps resolve");
            assert_eq!(reads.load(Ordering::SeqCst), 1, "present={present}");
            match resolved.as_slice() {
                [None] => assert!(!present, "a present map resolves"),
                [Some(frames)] => {
                    assert!(present, "an absent map resolves nothing");
                    assert_eq!(frames.len(), 50);
                }
                other => panic!("one map, got {other:?}"),
            }
        }
    }

    /// Many distinct maps read each object once, never more than
    /// [`DECODE_PERMITS`] at a time.
    ///
    /// # Panics
    /// Panics when an object is read twice or the reads exceed the ceiling.
    #[tokio::test]
    async fn distinct_maps_read_once_each_under_the_decode_ceiling() {
        let ids: Vec<Uuid> = (0..8).map(|_| Uuid::now_v7()).collect();
        let stack: Vec<RumStackFrame> = (0..16).map(|line| frame("/app.js", line)).collect();
        let artifacts: Vec<_> = (0..16).map(|index| Some((ids[index % 8], false))).collect();
        let (live, peak, seen) = (
            AtomicUsize::new(0),
            AtomicUsize::new(0),
            Mutex::new(Vec::new()),
        );
        let resolved = resolve_maps(map_work(&stack, &artifacts), |artifact| {
            seen.lock().expect("unpoisoned").push(artifact);
            let (live, peak) = (&live, &peak);
            async move {
                let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::task::yield_now().await;
                live.fetch_sub(1, Ordering::SeqCst);
                Ok(Some(MAP.as_bytes().to_vec()))
            }
        })
        .await
        .expect("maps resolve");
        let mut seen = seen.into_inner().expect("unpoisoned");
        seen.sort();
        let mut expected = ids.clone();
        expected.sort();
        assert_eq!(seen, expected, "each object is read exactly once");
        assert_eq!(resolved.len(), 8);
        assert!(peak.load(Ordering::SeqCst) <= DECODE_PERMITS);
    }
}
