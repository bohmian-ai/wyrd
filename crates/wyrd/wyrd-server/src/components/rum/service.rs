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
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_bifrost_redux::catalog::{BifrostCatalogError, TableRef};
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::tables::DomainTable as _;
use vala_bifrost_redux::tables::RumEventsTable;
use vala_bifrost_redux::tables::staged::{Cell, StagedRow};
use vala_bifrost_redux::tables::storage::{ObjectOrigin, ObjectState};
use wyrd_queue::variant::{EncodedVariant, variant_cell_to_json};
use wyrd_runtime::principal::{CardAttribution, PrincipalId};
use wyrd_runtime::{Action, Permission, Resource};
use wyrd_semver::VersionBlock;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{RumApplicationName, RumSourceArtifactId};
use wyrd_spec::rum::{
    MAX_SOURCE_MAP_BYTES, RumApplication, RumApplicationList, RumApplicationWrite, RumBatch,
    RumBatchReceipt, RumContractError, RumErrorDetail, RumErrorGroup, RumErrorGroupList, RumEvent,
    RumEventBody, RumMappingStatus, RumPerformance, RumRange, RumResolvedFrame, RumResourceSummary,
    RumSessionList, RumSessionSummary, RumSessionTimeline, RumSourceArtifact,
    RumSourceArtifactIdentity, RumSourceArtifactList, RumStackMapping, RumStoredEvent,
    RumVitalName, RumVitalSummary,
};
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

use super::source_map::{SourceMap, off_worker, parse_stack, url_path};
use super::sql::{EVENTS, RumSql};
use crate::audit;
use crate::components::auth::Caller;
use crate::components::storage::inventory::{ObjectFact, ObjectIntake, ObjectInventory};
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
        let service = wyrd_spec::ids::CardName::new(row.service_name.clone())
            .map_err(|_| WyrdError::internal("stored RUM service name is invalid"))?;
        audit::authorize(
            self.state,
            caller,
            &Self::service_permission(action, &service),
            operation,
            &format!("rum_application:{name}"),
        )?;
        Ok(row)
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

    /// Lists the applications whose Service family the caller may read.
    ///
    /// # Errors
    /// Returns storage unavailability.
    pub async fn list_applications(
        &self,
        caller: &Caller,
    ) -> Result<RumApplicationList, WyrdError> {
        let mut conn = self.conn(caller).await?;
        let rows = rum::rum_applications(&mut conn)
            .await
            .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        let mut applications = Vec::with_capacity(rows.len());
        for row in rows {
            let Ok(service) = wyrd_spec::ids::CardName::new(row.service_name.clone()) else {
                continue;
            };
            let readable = caller
                .principal
                .effective_permissions
                .contains(&Self::service_permission(Action::Read, &service));
            if readable {
                applications.push(Self::view(row)?);
            }
        }
        Ok(RumApplicationList { applications })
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
        self.state
            .storage
            .put_object(&path, bytes)
            .await
            .map_err(unavailable)?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(digest);
        self.record(
            caller,
            application.application_id,
            artifact_id,
            Some((&encoded, size_bytes)),
        )
        .await?;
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

    /// Records `artifact_id`'s completion or deletion in the tenant object
    /// inventory, so storage accounting and cleanup see the private object.
    ///
    /// A completion is one usage intake identified by its artifact id, so
    /// usage counts each uploaded map's bytes once; a deletion carries none.
    ///
    /// # Errors
    /// Returns the object inventory's write error.
    async fn record(
        &self,
        caller: &Caller,
        application_id: Uuid,
        artifact_id: Uuid,
        completed: Option<(&str, i64)>,
    ) -> Result<(), WyrdError> {
        let path = tenant_path::rum_source(caller.data_tenant_id, application_id, artifact_id);
        let fact = ObjectFact {
            storage_path: path.full,
            upload_id: Some(artifact_id.to_string()),
            backend: self.state.storage.backend().to_string(),
            sha256: completed.map(|(sha256, _)| sha256.to_owned()),
            size_bytes: completed.map_or(0, |(_, size)| size),
            content_type: completed.map(|_| "application/json".to_owned()),
            sse_marker: None,
            origin: ObjectOrigin::RumSource,
            card_uid: None,
            relative_path: None,
            state: if completed.is_some() {
                ObjectState::Completed
            } else {
                ObjectState::Deleted
            },
            intake: completed.map(|_| ObjectIntake {
                id: artifact_id.to_string(),
                accepted_at: Utc::now(),
            }),
        };
        ObjectInventory::new(self.state)
            .record(caller.data_tenant_id, caller.attribution(), &[fact])
            .await
    }

    /// Removes one artifact's private object, an absent object being gone
    /// already, and records the deletion in the object inventory.
    ///
    /// # Errors
    /// Returns service unavailability when the store cannot delete the
    /// object, or the object inventory's write error.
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
            .map_err(unavailable)?;
        self.record(caller, application_id, artifact_id, None).await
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
        let table = TableRef::new(BifrostNamespace::Rum, RumEventsTable::NAME);
        let catalog = self
            .state
            .bifrost
            .catalog()
            .ok_or_else(|| unavailable("this replica has no Bifrost catalog"))?;
        let table_uid = match catalog.table_uid(&table, caller.data_tenant_id).await {
            Ok(uid) => uid,
            Err(BifrostCatalogError::TableNotFound(_)) => {
                audit::authorize(
                    self.state,
                    caller,
                    &Permission::bifrost_query_read(),
                    operation,
                    EVENTS,
                )?;
                return Ok((application, false));
            }
            Err(other) => return Err(unavailable(other)),
        };
        audit::authorize(
            self.state,
            caller,
            &Permission {
                resource: Resource::BifrostQuery,
                action: Action::Read,
                scope: table.permission_scope(&table_uid),
            },
            operation,
            EVENTS,
        )?;
        Ok((application, true))
    }

    /// Runs `select` over `bifrost.rum.events` of `tenant` as its SYSTEM
    /// principal granted only that table.
    ///
    /// # Errors
    /// Returns query visibility unavailability when the tenant's SYSTEM
    /// principal or read authority cannot resolve, or the query's own
    /// error; a table not yet written reads as no batches.
    async fn query(
        &self,
        tenant: DataTenantId,
        sql: String,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        let read_failed = |error: &dyn std::fmt::Display| {
            tracing::warn!(%error, "RUM events cannot be read");
            WyrdError::from(BifrostError::QueryVisibilityUnavailable)
        };
        let mut conn = self.state.registry_tenant_conn(tenant).await?;
        let system = system_principal_id(&mut conn)
            .await
            .map_err(|error| read_failed(&error))?;
        conn.commit().await.map_err(|error| read_failed(&error))?;
        let table = [TableRef::new(BifrostNamespace::Rum, RumEventsTable::NAME)];
        let read =
            SystemReadAuthority::resolve(self.state, tenant, system.map(PrincipalId::new), &table)
                .await
                .map_err(|error| read_failed(&error))?;
        let query = ScheduledQueryCaller::new(
            self.state.clone(),
            read.into_context(),
            CancellationToken::new(),
        );
        let mut batches = Vec::new();
        let run = query.run_with(
            BifrostQueryRequest {
                params: Vec::new(),
                sql,
                deadline_ms: Some(i64::try_from(self.budget().as_millis()).unwrap_or(i64::MAX)),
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

    /// Sessions of application `name` in `range`, most recent first: one
    /// grouped statement.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for an invalid range, the
    /// errors of an event read, or query unavailability.
    pub async fn sessions(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        range: &RumRange,
    ) -> Result<RumSessionList, WyrdError> {
        let limit = range.limit().map_err(|error| invalid(&error))?;
        let (application, exists) = self.readable(caller, name, "rum.sessions.list").await?;
        let mut sessions = Vec::new();
        if !exists {
            return Ok(RumSessionList { sessions });
        }
        let sql = RumSql::new(application.application_id, range, limit).sessions();
        for batch in self.query(caller.data_tenant_id, sql).await? {
            let columns = Columns(&batch);
            for row in 0..batch.num_rows() {
                sessions.push(RumSessionSummary {
                    session_id: columns.uuid("session_id", row)?,
                    started_at: columns.time("started_at", row)?,
                    ended_at: columns.time("ended_at", row)?,
                    release: columns.text("release", row)?.unwrap_or_default(),
                    environment: columns.text("environment", row)?.unwrap_or_default(),
                    views: columns.count("views", row)?,
                    errors: columns.count("errors", row)?,
                    events: columns.count("events", row)?,
                    sample_rate: columns.float("sample_rate", row)?.unwrap_or(1.0),
                });
            }
        }
        Ok(RumSessionList { sessions })
    }

    /// One session's stored events in `range`, in sequence order: one
    /// bounded statement.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for an invalid range,
    /// `WYRD_RUM_404_NOT_FOUND` for a session with no events, the errors of
    /// an event read, or query unavailability.
    pub async fn timeline(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        session_id: Uuid,
        range: &RumRange,
    ) -> Result<RumSessionTimeline, WyrdError> {
        let limit = range.limit().map_err(|error| invalid(&error))?;
        let (application, exists) = self.readable(caller, name, "rum.session.get").await?;
        let events = if exists {
            let sql = RumSql::new(application.application_id, range, limit).timeline(session_id);
            self.stored(caller.data_tenant_id, sql).await?
        } else {
            Vec::new()
        };
        if events.is_empty() {
            return Err(not_found("session", &session_id.to_string()));
        }
        Ok(RumSessionTimeline { session_id, events })
    }

    /// The stored events `sql` selects.
    ///
    /// # Errors
    /// Returns the errors of [`Self::query`], or query visibility
    /// unavailability for a malformed `event` column.
    async fn stored(
        &self,
        tenant: DataTenantId,
        sql: String,
    ) -> Result<Vec<RumStoredEvent>, WyrdError> {
        let mut events = Vec::new();
        for batch in self.query(tenant, sql).await? {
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

    /// Errors of application `name` in `range`, grouped by type and message:
    /// one grouped statement.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for an invalid range, the
    /// errors of an event read, or query unavailability.
    pub async fn error_groups(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        range: &RumRange,
    ) -> Result<RumErrorGroupList, WyrdError> {
        let limit = range.limit().map_err(|error| invalid(&error))?;
        let (application, exists) = self.readable(caller, name, "rum.errors.list").await?;
        let mut groups = Vec::new();
        if !exists {
            return Ok(RumErrorGroupList { groups });
        }
        let sql = RumSql::new(application.application_id, range, limit).error_groups();
        for batch in self.query(caller.data_tenant_id, sql).await? {
            let columns = Columns(&batch);
            for row in 0..batch.num_rows() {
                groups.push(RumErrorGroup {
                    error_type: columns.text("error_type", row)?.unwrap_or_default(),
                    message: columns.text("message", row)?.unwrap_or_default(),
                    count: columns.count("occurrences", row)?,
                    sessions: columns.count("sessions", row)?,
                    last_seen: columns.time("last_seen", row)?,
                    latest_event_id: columns.uuid("latest_event_id", row)?,
                });
            }
        }
        Ok(RumErrorGroupList { groups })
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
        let limit = range.limit().map_err(|error| invalid(&error))?;
        let operation = "rum.error.get";
        let (application, exists) = self.readable(caller, name, operation).await?;
        let mut events = if exists {
            let sql = RumSql::new(application.application_id, range, limit).error(event_id);
            self.stored(caller.data_tenant_id, sql).await?
        } else {
            Vec::new()
        };
        let event = events
            .pop()
            .ok_or_else(|| not_found("error event", &event_id.to_string()))?;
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
        let wanted: BTreeSet<Uuid> = stack
            .iter()
            .filter_map(|frame| debug_ids.get(&frame.file).copied())
            .collect();
        let paths: Vec<String> = stack
            .iter()
            .map(|frame| url_path(&frame.file))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let wanted: Vec<Uuid> = wanted.into_iter().collect();
        let mut conn = self.conn(caller).await?;
        let rows =
            rum::rum_source_artifacts_matching(&mut conn, application_id, release, &paths, &wanted)
                .await
                .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        // Newest first, so the first row per identity is its current state.
        let mut current: HashMap<Identity, RumSourceArtifactRow> = HashMap::new();
        for row in rows {
            if let Some(id) = row.debug_id.filter(|id| wanted.contains(id)) {
                current
                    .entry(Identity::Debug(id))
                    .or_insert_with(|| row.clone());
            }
            if let Some(path) = row.minified_path.clone().filter(|_| row.release == release) {
                current.entry(Identity::Path(path)).or_insert(row);
            }
        }
        // A frame with a debug id but no debug-id artifact falls back to its path.
        let used = |frame: &wyrd_spec::rum::RumStackFrame| {
            let exact = identity(frame);
            if current.contains_key(&exact) {
                exact
            } else {
                Identity::Path(url_path(&frame.file))
            }
        };
        let keys: Vec<Identity> = stack.iter().map(used).collect();
        if !keys.iter().any(|key| current.contains_key(key)) {
            return Ok((RumMappingStatus::Unmatched, Vec::new()));
        }
        let artifacts: Vec<Option<Uuid>> = keys
            .iter()
            .map(|key| current.get(key).map(|row| row.artifact_id))
            .collect();
        let mut objects: HashMap<Uuid, Vec<u8>> = HashMap::new();
        for row in keys.iter().filter_map(|key| current.get(key)) {
            if row.deleted_at.is_some() || objects.contains_key(&row.artifact_id) {
                continue;
            }
            let object =
                tenant_path::rum_source(caller.data_tenant_id, application_id, row.artifact_id);
            match self
                .state
                .storage
                .get_object_bounded(&object, MAX_SOURCE_MAP_BYTES as u64)
                .await
            {
                Ok(bytes) => {
                    objects.insert(row.artifact_id, bytes);
                }
                // Bucket lifecycle expired the object under its live index
                // row: the map is unavailable, the error is not.
                Err(StorageError::ObjectNotFound { .. }) => {}
                Err(other) => return Err(unavailable(other)),
            }
        }
        let stack = stack.to_vec();
        off_worker(move || {
            let maps: HashMap<Uuid, SourceMap> = objects
                .into_iter()
                .filter_map(|(id, bytes)| SourceMap::parse(&bytes).ok().map(|map| (id, map)))
                .collect();
            if maps.is_empty() {
                return (RumMappingStatus::Unavailable, Vec::new());
            }
            let frames = stack
                .into_iter()
                .zip(artifacts)
                .map(|(frame, artifact)| RumResolvedFrame {
                    original: artifact
                        .and_then(|id| maps.get(&id))
                        .and_then(|map| map.lookup(frame.line, frame.column)),
                    minified: frame,
                })
                .collect::<Vec<_>>();
            let status = if frames.iter().any(|frame| frame.original.is_some()) {
                RumMappingStatus::Resolved
            } else {
                RumMappingStatus::Unmatched
            };
            (status, frames)
        })
        .await
    }

    /// Web Vitals and resource latency of application `name` in `range`:
    /// three grouped statements run concurrently.
    ///
    /// A view's vital is its latest sample, so a vital updated several times
    /// counts once, and its p75 is exact. Views whose browser cannot measure
    /// a vital are reported apart from views that measured nothing, never as
    /// zero.
    ///
    /// # Errors
    /// Returns `WYRD_RUM_400_INVALID_REQUEST` for an invalid range, the
    /// errors of an event read, or query unavailability.
    pub async fn performance(
        &self,
        caller: &Caller,
        name: &RumApplicationName,
        range: &RumRange,
    ) -> Result<RumPerformance, WyrdError> {
        let limit = range.limit().map_err(|error| invalid(&error))?;
        let (application, exists) = self.readable(caller, name, "rum.performance.get").await?;
        let mut performance = RumPerformance {
            vitals: RumVitalName::ALL
                .iter()
                .map(|vital| RumVitalSummary {
                    name: *vital,
                    unit: vital.unit(),
                    views: 0,
                    supported_views: 0,
                    total_views: 0,
                    p75: None,
                })
                .collect(),
            resources: Vec::new(),
            sample_rates: Vec::new(),
        };
        if !exists {
            return Ok(performance);
        }
        let tenant = caller.data_tenant_id;
        let [vitals, views, resources] =
            RumSql::new(application.application_id, range, limit).performance();
        let (vitals, views, resources) = tokio::try_join!(
            self.query(tenant, vitals),
            self.query(tenant, views),
            self.query(tenant, resources),
        )?;
        let mut supported = [0_u64; 3];
        let mut total = 0;
        for batch in &views {
            let columns = Columns(batch);
            for row in 0..batch.num_rows() {
                total += columns.count("views", row)?;
                for (index, column) in ["lcp", "inp", "cls"].into_iter().enumerate() {
                    supported[index] += columns.count(column, row)?;
                }
                if let Some(rate) = columns.float("sample_rate", row)? {
                    performance.sample_rates.push(rate);
                }
            }
        }
        performance.sample_rates.sort_by(f64::total_cmp);
        let mut measured: HashMap<String, (u64, Option<f64>)> = HashMap::new();
        for batch in &vitals {
            let columns = Columns(batch);
            for row in 0..batch.num_rows() {
                if let Some(name) = columns.text("name", row)? {
                    measured.insert(
                        name,
                        (columns.count("views", row)?, columns.float("p75", row)?),
                    );
                }
            }
        }
        for (index, summary) in performance.vitals.iter_mut().enumerate() {
            summary.total_views = total;
            summary.supported_views = supported[index];
            if let Some((count, p75)) = measured.get(summary.name.as_str()) {
                (summary.views, summary.p75) = (*count, *p75);
            }
        }
        for batch in &resources {
            let columns = Columns(batch);
            for row in 0..batch.num_rows() {
                performance.resources.push(RumResourceSummary {
                    url: columns.text("name", row)?.unwrap_or_default(),
                    method: columns.text("method", row)?.unwrap_or_default(),
                    count: columns.count("requests", row)?,
                    failures: columns.count("failures", row)?,
                    p75_ms: columns.float("p75_ms", row)?.unwrap_or_default(),
                });
            }
        }
        Ok(performance)
    }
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

/// Typed access to one query result batch's columns.
struct Columns<'a>(&'a RecordBatch);

impl Columns<'_> {
    /// The refusal of a malformed result column.
    fn malformed(&self, column: &str) -> WyrdError {
        tracing::warn!(column, "a RUM query result column is malformed");
        WyrdError::from(BifrostError::QueryVisibilityUnavailable)
    }

    /// Text at `row` of `column`.
    ///
    /// # Errors
    /// Returns query visibility unavailability when `column` is missing or
    /// is not text.
    fn text(&self, column: &str, row: usize) -> Result<Option<String>, WyrdError> {
        let array = self
            .0
            .column_by_name(column)
            .ok_or_else(|| self.malformed(column))?;
        let strings = array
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
