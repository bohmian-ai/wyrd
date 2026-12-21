//! RBAC-gated Bifrost catalog service functions (register / alter / list /
//! describe).
//!
//! Each function authorizes the caller against the runtime RBAC model *before*
//! touching the Redux catalog, mirroring `storage::service`. Engine errors cross
//! the public boundary through `BifrostError::into_public().into()` and are
//! rendered by the single `WyrdErrorResponse`.

use arrow::datatypes::Field;
use axum::body::Body;
use bifrost_oracle::bulk::BulkLoadRequest;
use bifrost_oracle::catalog::{
    BifrostCatalogError, CompactionRegistration, TableAlteration, TableRef,
};
use bifrost_oracle::gate::AuthContext;
use wyrd_runtime::Permission;
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::api::{
    AlterTableRequest, BifrostTableDescription, BifrostTableEntry, BulkLoadQuery, BulkLoadReceipt,
    ListTablesQuery, RegisterTableRequest, RegisterTableResponse,
};
use wyrd_types::spec_to_field;

use crate::AppState;
use crate::audit;
use crate::bifrost::convert;
use crate::components::auth::Caller;
use crate::http::middleware::edge_timeout::EdgeTimer;

/// Map a Redux catalog error to the public `WyrdError` via the single delegate.
fn map_engine_error(error: BifrostCatalogError) -> WyrdError {
    error.into_public().into()
}

/// Register (idempotently create) a Bifrost table.
///
/// Dataset registration requires `bifrost_table:write`. The catalog decides
/// every outcome under its registration lock: each declared field is stored as
/// its Iceberg form, so a re-register whose fields are the same Iceberg columns
/// returns `AlreadyExists`, and a different schema is
/// `WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH`.
/// A supplied `compaction_target_file_size_bytes` must match an existing
/// table's explicit target (`WYRD_VALA_409_BIFROST_COMPACTION_TARGET_MISMATCH`),
/// and a supplied `compaction_type` its explicit type
/// (`WYRD_VALA_409_BIFROST_COMPACTION_TYPE_MISMATCH`); omitting either on an
/// existing table leaves the stored property unchanged.
///
/// Exactly one canonical audit row records the verdict. It is staged on the
/// process audit outbox as soon as the permission is decided, before
/// validation or the catalog write, so every received registration is audited
/// whatever its outcome and the request never waits for the audit commit.
///
/// # Errors
///
/// Returns a permission error when the caller lacks `bifrost_table:write`,
/// a validation error for a non-dataset namespace,
/// [`wyrd_spec::vala::BifrostError::UnsupportedType`] for a field type Bifrost
/// cannot store (the same [`wyrd_types::schema::check_supported`] decision
/// every SDK applies before sending),
/// [`wyrd_spec::vala::BifrostError::ScribeRoleUnavailable`] when this server
/// carries no catalog, and the mapped catalog error otherwise.
pub async fn register_table(
    state: &AppState,
    caller: Caller,
    body: RegisterTableRequest,
) -> Result<RegisterTableResponse, WyrdError> {
    let fqn_for_audit = format!("{}.{}", body.namespace, body.name);
    audit::authorize(
        state,
        &caller,
        &Permission::bifrost_table_write(),
        "bifrost.bifrost.register",
        &fqn_for_audit,
    )?;

    let ns = convert::namespace_from_wire(&body.namespace)?;
    if ns != bifrost_oracle::namespaces::BifrostNamespace::Datasets {
        return Err(WyrdError::Validation {
            message: "only bifrost.datasets registrations are caller-owned".to_owned(),
            details: serde_json::json!({ "table": fqn_for_audit }),
        });
    }
    wyrd_types::schema::check_supported(&body.fields)?;
    let user_fields: Vec<Field> = body
        .fields
        .iter()
        .map(|spec| spec_to_field(spec, true))
        .collect();
    let table = TableRef::new(ns, body.name.clone());
    let catalog = state
        .bifrost
        .catalog()
        .ok_or(wyrd_spec::vala::BifrostError::ScribeRoleUnavailable)?;
    catalog
        .register_dataset(
            caller.data_tenant_id,
            caller.attribution(),
            table,
            user_fields,
            body.physical_layout,
            CompactionRegistration {
                target_file_size_bytes: body.compaction_target_file_size_bytes,
                compaction_type: body.compaction_type.map(Into::into),
            },
        )
        .await
        .map_err(map_engine_error)
}

/// List the tables visible to the caller's tenant (schema-free entries):
/// every one, or the one bounded page `query` selects.
///
/// Listing requires `bifrost_table:read`. Either verdict stages exactly one
/// canonical row on the process audit outbox before the entries are returned
/// or the public 403 is raised; the read never waits for the audit commit. A
/// page is one statement reading at most its limit of rows.
///
/// # Errors
///
/// Returns a permission error when the caller lacks `bifrost_table:read`,
/// `WYRD_SPEC_400_VALIDATION` for a page limit outside `1..=500`,
/// [`wyrd_spec::vala::BifrostError::ScribeRoleUnavailable`] when this server
/// carries no catalog, or the mapped catalog error when the listing query
/// fails.
pub async fn list_tables(
    state: &AppState,
    caller: Caller,
    query: &ListTablesQuery,
) -> Result<Vec<BifrostTableEntry>, WyrdError> {
    audit::authorize(
        state,
        &caller,
        &Permission::bifrost_table_read(),
        "bifrost.bifrost.list",
        "bifrost.tables",
    )?;
    let page = query.page()?;
    let catalog = state
        .bifrost
        .catalog()
        .ok_or(wyrd_spec::vala::BifrostError::ScribeRoleUnavailable)?;
    match page {
        Some((prefix, after, limit)) => {
            catalog
                .list_table_page(caller.data_tenant_id, prefix, after, limit)
                .await
        }
        None => catalog.list_tables(caller.data_tenant_id).await,
    }
    .map_err(map_engine_error)
}

/// Describe a single table (entry plus its stored field list).
///
/// Describing requires `bifrost_table:read`. Either verdict stages exactly one
/// canonical row naming the requested fully qualified table before the
/// description is returned or the public 403 is raised. The audited resource
/// is built from the request as received — authorization is decided before
/// namespace validation so an unauthorized caller cannot distinguish a valid
/// namespace from an invalid one — while the audit tenant always remains
/// `caller.data_tenant_id`, never request payload.
///
/// # Errors
///
/// Returns a permission error when the caller lacks `bifrost_table:read`,
/// a validation error for an unknown namespace,
/// [`wyrd_spec::vala::BifrostError::ScribeRoleUnavailable`] when this server
/// carries no catalog, and the mapped catalog error (including table-not-found)
/// otherwise.
pub async fn describe_table(
    state: &AppState,
    caller: Caller,
    namespace: String,
    name: String,
) -> Result<BifrostTableDescription, WyrdError> {
    let requested_fqn = format!("{namespace}.{name}");
    audit::authorize(
        state,
        &caller,
        &Permission::bifrost_table_read(),
        "bifrost.bifrost.describe",
        &requested_fqn,
    )?;
    let ns = convert::namespace_from_wire(&namespace)?;
    let table = TableRef::new(ns, name);
    state
        .bifrost
        .catalog()
        .ok_or(wyrd_spec::vala::BifrostError::ScribeRoleUnavailable)?
        .describe_table(&table, caller.data_tenant_id)
        .await
        .map_err(map_engine_error)
}

/// Explicitly alter one table's definition in the caller's tenant.
///
/// Altering requires `bifrost_table:write`, the tenant-wide table
/// administration grant, for built-in and dynamic tables alike; record and
/// query grants never authorize it. Exactly one canonical audit row records
/// the verdict, staged before validation, so the edit never waits on the
/// audit commit. The table is looked up in the caller's own tenant only, so
/// another tenant's same-named table is never seen.
///
/// # Errors
///
/// Returns a permission error when the caller lacks `bifrost_table:write`,
/// a validation error for an unknown namespace,
/// [`wyrd_spec::vala::BifrostError::UnsupportedType`] for an added column
/// Bifrost cannot store,
/// [`wyrd_spec::vala::BifrostError::ScribeRoleUnavailable`] when this server
/// carries no catalog, and the mapped catalog error (not found, stale or
/// exhausted version, invalid edit or layout) otherwise.
///
/// # Cancellation and partial progress
///
/// As [`bifrost_oracle::catalog::BifrostCatalog::alter_table`]: the edit
/// commits or rolls back as one, so a dropped request changes nothing or
/// leaves the whole edit committed, and a lost response can hide only a
/// complete commit.
pub async fn alter_table(
    state: &AppState,
    caller: Caller,
    namespace: String,
    name: String,
    body: AlterTableRequest,
) -> Result<BifrostTableDescription, WyrdError> {
    let requested_fqn = format!("{namespace}.{name}");
    audit::authorize(
        state,
        &caller,
        &Permission::bifrost_table_write(),
        "bifrost.bifrost.alter",
        &requested_fqn,
    )?;
    let ns = convert::namespace_from_wire(&namespace)?;
    let add_columns = body.add_columns.unwrap_or_default();
    wyrd_types::schema::check_supported(&add_columns)?;
    let table = TableRef::new(ns, name);
    state
        .bifrost
        .catalog()
        .ok_or(wyrd_spec::vala::BifrostError::ScribeRoleUnavailable)?
        .alter_table(
            caller.data_tenant_id,
            &table,
            TableAlteration {
                expected_table_version: body.expected_table_version,
                physical_layout: body.physical_layout.unwrap_or_default(),
                add_columns: add_columns
                    .iter()
                    .map(|spec| spec_to_field(spec, true))
                    .collect(),
                rename_columns: body.rename_columns.unwrap_or_default(),
            },
        )
        .await
        .map_err(map_engine_error)
}

/// Parameters for one streaming Bifrost bulk-load invocation.
#[derive(Debug, Clone)]
pub struct BulkLoadCall {
    /// Target namespace segment from the route path.
    pub namespace: String,
    /// Target table name segment from the route path.
    pub name: String,
    /// Query parameters carrying optional `expected_table_version`.
    pub query: BulkLoadQuery,
    /// Caller-supplied idempotency key from `Idempotency-Key`.
    pub bulk_op_id: uuid::Uuid,
}

/// Build the token-derived [`AuthContext`] for Bifrost bulk load.
///
/// Tenant, principal, delegation chain, and request id all come strictly from
/// the verified [`Caller`], matching the Gate/OTLP boundary.
fn caller_auth_context(caller: &Caller) -> AuthContext {
    AuthContext {
        principal: caller.principal.clone(),
        tenant: caller.data_tenant_id,
        request_id: caller.request_id.clone(),
        delegation_chain: caller.delegation_chain.clone(),
        deployment_environment: None,
    }
}

/// Stream an Arrow IPC body into a Bifrost table as one atomic bulk load.
///
/// Header validation (`Content-Type` and `Idempotency-Key`) has already
/// completed at the HTTP adapter boundary before this function runs. After
/// resolving the namespace and verifying that the server carries a
/// [`bifrost_oracle::bulk::BulkIngest`] capability, this hands off the
/// generic [`EdgeTimer`] (when present) so `BulkIngest`'s own idle-read
/// timeout governs the rest of the stream, and delegates authorization,
/// non-blocking audit staging, streaming Parquet/Vortex writing, and atomic
/// Iceberg snapshot commit to [`bifrost_oracle::bulk::BulkIngest::ingest_stream`].
///
/// # Errors
///
/// Returns `WYRD_SPEC_400_VALIDATION` for an unknown namespace,
/// [`wyrd_spec::vala::BifrostError::ScribeRoleUnavailable`] when this server
/// carries no bulk-load capability, or the mapped [`WyrdError`] produced by
/// [`bifrost_oracle::bulk::BulkIngestError::into_wyrd_error`].
#[tracing::instrument(
    name = "bifrost.service.bulk_load",
    level = "debug",
    skip_all,
    fields(
        tenant = %caller.data_tenant_id,
        namespace = %call.namespace,
        table = %call.name,
        bulk_op_id = %call.bulk_op_id,
    )
)]
pub async fn bulk_load_table(
    state: &AppState,
    caller: Caller,
    call: BulkLoadCall,
    edge_timer: Option<&EdgeTimer>,
    body: Body,
) -> Result<BulkLoadReceipt, WyrdError> {
    let ns = convert::namespace_from_wire(&call.namespace)?;
    let table = TableRef::new(ns, call.name);
    let bulk_ingest = state
        .bifrost
        .bulk_ingest()
        .ok_or(wyrd_spec::vala::BifrostError::ScribeRoleUnavailable)?;
    if let Some(timer) = edge_timer {
        timer.hand_off();
    }
    let request = BulkLoadRequest {
        auth: caller_auth_context(&caller),
        table: table.clone(),
        bulk_op_id: call.bulk_op_id,
        expected_table_version: call.query.expected_table_version,
    };
    let receipt = bulk_ingest
        .ingest_stream(request, body.into_data_stream())
        .await
        .map_err(|error| {
            tracing::warn!(
                %error,
                namespace = %table.namespace.as_str(),
                table = %table.name,
                bulk_op_id = %call.bulk_op_id,
                "Bifrost bulk load failed"
            );
            error.into_wyrd_error()
        })?;

    // Best-effort notice to the co-located Forge leader schedule so undersized
    // bulk-load remainder files enter Forge's normal auto-compaction pull cycle
    // once the table accumulates enough small files.
    if let Some(coordinator) = state
        .bifrost
        .forge()
        .and_then(crate::state::Forge::coordinator)
        && let Some(term) = coordinator.held_leader_term()
        && let Ok(table_ident) = vala_sql::row_types::forge_tasks::ForgeTaskTableIdentity::new(
            bifrost_oracle::catalog::BIFROST_CATALOG_NAME,
            table.namespace.as_str(),
            table.name.as_str(),
        )
    {
        let notice = bifrost_oracle::forge::ForgeCommitNotice {
            key: bifrost_oracle::forge::ForgeTableKey {
                tenant: caller.data_tenant_id,
                table: table_ident,
            },
            snapshot_id: receipt.snapshot_id,
            settings: bifrost_oracle::forge::ForgeTableSettings::default(),
        };
        term.schedule().notify_commit(notice, chrono::Utc::now());
    }

    Ok(receipt)
}

#[cfg(test)]
mod pg_tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    use wyrd_runtime::{PermissionSet, Principal, PrincipalId, PrincipalKind};
    use wyrd_spec::request_id::RequestId;
    use wyrd_spec::vala::api::{
        CompactionTypeWire, DataTypeSpec, FieldSpec, PhysicalLayoutWire, RegisterOutcome,
    };
    use wyrd_storage::{BackendConfig, StorageHandle, StorageSettings};

    use crate::components::gateway::recording::{AuditDecision, RecordingScribe};

    async fn test_state() -> AppState {
        let root = tempfile::tempdir().expect("temp dir");
        let storage = StorageHandle::from_settings(StorageSettings {
            backend: BackendConfig::Local {
                root: root.path().to_path_buf(),
            },
            require_encryption: false,
            presign_ttl: Duration::from_mins(10),
            part_size_bytes: 16 * 1024 * 1024,
            multipart_threshold_bytes: 100 * 1024 * 1024,
        })
        .await
        .expect("local storage handle");
        let pool = crate::test_support::test_pool();
        let wyrd = wyrd_sql::WyrdPostgres::from_pools(pool.clone(), None);
        let vala = vala_sql::ValaPostgres::from_pool(pool);
        let postgres = Arc::new(crate::postgres::ServerPostgres::from_parts(wyrd, vala));
        crate::test_support::test_app_state(
            postgres,
            Arc::clone(&storage),
            crate::test_support::test_catalog().await,
        )
    }

    fn caller_with(permissions: impl IntoIterator<Item = Permission>) -> Caller {
        let tenant = crate::test_support::test_tenant();
        Caller {
            data_tenant_id: tenant,
            principal: Principal::new(
                PrincipalId::new(uuid::Uuid::now_v7()),
                PrincipalKind::User,
                tenant,
                PermissionSet::from_iter(permissions),
            ),
            request_id: RequestId::parse(&uuid::Uuid::now_v7().to_string())
                .expect("request id parses"),
            // Nondelegated fixture caller: no verified `act` chain exists.
            delegation_chain: Vec::new(),
            executed_by: None,
        }
    }

    fn unique_name() -> String {
        format!("t_{}", uuid::Uuid::now_v7().simple())
    }

    fn field(name: &str, data_type: DataTypeSpec) -> FieldSpec {
        FieldSpec {
            name: name.to_owned(),
            data_type,
            nullable: true,
            metadata: std::collections::BTreeMap::new(),
        }
    }

    /// The caller's own recorded audit decisions for one resource, in
    /// arrival order.
    ///
    /// Narrowed to the caller's tenant and request ID so an assertion sees
    /// exactly the decisions the operation under test staged. The state's
    /// Scribe outbox settles into `scribe` first, so every staged decision is
    /// read.
    ///
    /// # Panics
    /// Panics when the outbox does not settle.
    async fn audit_rows_for(
        state: &AppState,
        scribe: &RecordingScribe,
        caller: &Caller,
        resource: &str,
    ) -> Vec<AuditDecision> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        assert_eq!(
            state.bifrost.scribe_outbox().settle(deadline).await,
            0,
            "audit settles"
        );
        scribe
            .audit_decisions()
            .into_iter()
            .filter(|row| {
                row.tenant == caller.data_tenant_id
                    && row.resource == resource
                    && row.request_id == caller.request_id.as_str()
            })
            .collect()
    }

    /// Assert one decision carries the canonical RBAC-denial attribution.
    fn assert_read_denial_row(
        row: &AuditDecision,
        operation: &str,
        resource: &str,
        caller: &Caller,
    ) {
        assert_eq!(row.operation, operation);
        assert_eq!(row.resource, resource);
        assert_eq!(
            row.permission,
            Permission::bifrost_table_read().to_string(),
            "denial attributes the required read permission"
        );
        assert_eq!(row.outcome, "denied");
        assert_eq!(row.sub_principal_id, caller.principal.id.as_uuid());
        assert_eq!(row.request_id, caller.request_id.as_str());
    }

    /// Builds a `bifrost.datasets` registration request for `name` with the given
    /// fields and every optional layout and compaction setting left unset, so
    /// each test exercises the server defaults.
    fn register_req(name: &str, fields: Vec<FieldSpec>) -> RegisterTableRequest {
        RegisterTableRequest {
            namespace: "bifrost.datasets".to_owned(),
            name: name.to_owned(),
            fields,
            physical_layout: None,
            compaction_target_file_size_bytes: None,
            compaction_type: None,
        }
    }

    // These tests drive the shared repository-managed Postgres pool, whose connections
    // take reactor affinity from the runtime that establishes them. They run on
    // the process-wide persistent runtime (not a per-test `#[tokio::test]`
    // runtime) so the shared pool is never poisoned by a runtime that dies at
    // test end. See `crate::test_support::shared`.
    #[test]
    fn bifrost_tables_register_is_idempotent() {
        wyrd_runtime::runtime().block_on(async {
            let state = test_state().await;
            let caller = caller_with([Permission::bifrost_table_write()]);
            let name = unique_name();
            let req = register_req(&name, vec![field("id", DataTypeSpec::Int64)]);

            let first = register_table(&state, caller.clone(), req.clone())
                .await
                .expect("first register creates");
            assert_eq!(first.outcome, RegisterOutcome::Created);

            let second = register_table(&state, caller.clone(), req)
                .await
                .expect("second register is idempotent");
            assert_eq!(second.outcome, RegisterOutcome::AlreadyExists);
            assert_eq!(first.table_uid, second.table_uid);
            assert_eq!(first.fingerprint, second.fingerprint);
        });
    }

    /// An explicit compaction target is stored on create, described back,
    /// accepted when repeated or omitted, and refused when it differs or is
    /// below the row-group target — without changing the stored target. An
    /// omitted target is described as the deployment default creation stored.
    ///
    /// # Panics
    /// Panics when the fixture cannot start or any registration or describe
    /// outcome differs from the documented contract.
    #[test]
    fn bifrost_tables_register_compaction_target_is_stored_and_fenced() {
        wyrd_runtime::runtime().block_on(async {
            let state = test_state().await;
            let caller = caller_with([
                Permission::bifrost_table_write(),
                Permission::bifrost_table_read(),
            ]);
            let name = unique_name();
            let mut req = register_req(&name, vec![field("id", DataTypeSpec::Int64)]);
            let target = 256 * 1024 * 1024;
            req.compaction_target_file_size_bytes = Some(target);
            let created = register_table(&state, caller.clone(), req.clone())
                .await
                .expect("an explicit target registers");
            assert_eq!(created.outcome, RegisterOutcome::Created);
            let described = || async {
                describe_table(
                    &state,
                    caller.clone(),
                    "bifrost.datasets".to_owned(),
                    name.clone(),
                )
                .await
                .expect("registered table describes")
                .compaction_target_file_size_bytes
            };
            assert_eq!(described().await, Some(target));

            let repeated = register_table(&state, caller.clone(), req.clone())
                .await
                .expect("the same target is idempotent");
            assert_eq!(repeated.outcome, RegisterOutcome::AlreadyExists);
            req.compaction_target_file_size_bytes = None;
            register_table(&state, caller.clone(), req.clone())
                .await
                .expect("omission on an existing table is accepted");
            req.compaction_target_file_size_bytes = Some(target * 2);
            let conflict = register_table(&state, caller.clone(), req)
                .await
                .expect_err("a different target conflicts");
            assert_eq!(
                conflict.code(),
                "WYRD_VALA_409_BIFROST_COMPACTION_TARGET_MISMATCH"
            );
            assert_eq!(
                described().await,
                Some(target),
                "the stored target is unchanged"
            );

            let mut small = register_req(&unique_name(), vec![field("id", DataTypeSpec::Int64)]);
            small.compaction_target_file_size_bytes = Some(64 * 1024 * 1024);
            let invalid = register_table(&state, caller.clone(), small)
                .await
                .expect_err("a target below the row-group target is refused");
            assert_eq!(
                invalid.code(),
                "WYRD_VALA_400_BIFROST_INVALID_COMPACTION_TARGET"
            );

            let default_name = unique_name();
            register_table(
                &state,
                caller.clone(),
                register_req(&default_name, vec![field("id", DataTypeSpec::Int64)]),
            )
            .await
            .expect("an omitted target registers");
            let default = describe_table(
                &state,
                caller.clone(),
                "bifrost.datasets".to_owned(),
                default_name,
            )
            .await
            .expect("default table describes");
            assert_eq!(
                default.compaction_target_file_size_bytes,
                Some(bifrost_oracle::forge::ForgeConfig::default().default_target_file_size_bytes),
                "an omitted target stores the deployment default resolved at creation"
            );
        });
    }

    /// An explicit compaction type is stored on create, described back,
    /// accepted when repeated or omitted, and refused with its own stable code
    /// when it differs — without changing the stored type. An omitted type
    /// stores nothing, so the table compacts with Forge's `small-files` default.
    ///
    /// # Panics
    /// Panics when the fixture cannot start or any registration or describe
    /// outcome differs from the documented contract.
    #[test]
    fn bifrost_tables_register_compaction_type_is_stored_and_fenced() {
        wyrd_runtime::runtime().block_on(async {
            let state = test_state().await;
            let caller = caller_with([
                Permission::bifrost_table_write(),
                Permission::bifrost_table_read(),
            ]);
            let name = unique_name();
            let mut req = register_req(&name, vec![field("id", DataTypeSpec::Int64)]);
            req.compaction_type = Some(CompactionTypeWire::SmallFiles);
            let created = register_table(&state, caller.clone(), req.clone())
                .await
                .expect("an explicit type registers");
            assert_eq!(created.outcome, RegisterOutcome::Created);
            let described = |name: String| {
                let state = &state;
                let caller = caller.clone();
                async move {
                    describe_table(state, caller, "bifrost.datasets".to_owned(), name)
                        .await
                        .expect("registered table describes")
                        .compaction_type
                }
            };
            assert_eq!(
                described(name.clone()).await,
                Some(CompactionTypeWire::SmallFiles)
            );

            let repeated = register_table(&state, caller.clone(), req.clone())
                .await
                .expect("the same type is idempotent");
            assert_eq!(repeated.outcome, RegisterOutcome::AlreadyExists);
            req.compaction_type = None;
            register_table(&state, caller.clone(), req.clone())
                .await
                .expect("omission on an existing table is accepted");
            req.compaction_type = Some(CompactionTypeWire::Full);
            let conflict = register_table(&state, caller.clone(), req)
                .await
                .expect_err("a different type conflicts");
            assert_eq!(
                conflict.code(),
                "WYRD_VALA_409_BIFROST_COMPACTION_TYPE_MISMATCH"
            );
            assert_eq!(
                described(name).await,
                Some(CompactionTypeWire::SmallFiles),
                "the stored type is unchanged"
            );

            let default_name = unique_name();
            register_table(
                &state,
                caller.clone(),
                register_req(&default_name, vec![field("id", DataTypeSpec::Int64)]),
            )
            .await
            .expect("an omitted type registers");
            assert_eq!(
                described(default_name).await,
                None,
                "an omitted type stores no property and compacts full"
            );
        });
    }

    /// A catalog failure before the create commits still records one verdict.
    ///
    /// An undeclarable Bloom column fails layout resolution before the catalog
    /// opens its transaction, so the event handed to the catalog is never
    /// appended there; the service must record it standalone exactly once.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, the registration unexpectedly
    /// succeeds, or the staged verdict rows are not exactly one `allowed`.
    #[test]
    fn bifrost_tables_register_pre_commit_failure_records_one_verdict() {
        wyrd_runtime::runtime().block_on(async {
            let (state, scribe) = RecordingScribe::attach(test_state().await);
            let caller = caller_with([Permission::bifrost_table_write()]);
            let name = unique_name();
            let mut req = register_req(&name, vec![field("id", DataTypeSpec::Int64)]);
            req.physical_layout = Some(PhysicalLayoutWire {
                partition_by: Vec::new(),
                time_column: None,
                sort_keys: Vec::new(),
                bloom_columns: vec!["absent_column".to_owned()],
            });

            register_table(&state, caller.clone(), req)
                .await
                .expect_err("an undeclarable layout is refused");

            let rows = audit_rows_for(
                &state,
                &scribe,
                &caller,
                &format!("bifrost.datasets.{name}"),
            )
            .await;
            assert_eq!(rows.len(), 1, "one received verdict, one row");
            assert_eq!(rows[0].outcome, "allowed");
        });
    }

    /// Concurrent same-FQN registrations each record exactly one verdict.
    ///
    /// Both requests may miss the table in `describe_table`; the advisory lock
    /// then lets one create while the other observes the winner's row. The
    /// loser's verdict must commit on that observing transaction rather than
    /// vanish, so each request owns exactly one allowed row.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, either registration fails, the
    /// two requests resolve different table uids, or either lacks one `allowed` row.
    #[test]
    fn bifrost_tables_concurrent_same_fqn_register_records_each_verdict() {
        wyrd_runtime::runtime().block_on(async {
            let (state, scribe) = RecordingScribe::attach(test_state().await);
            let first_caller = caller_with([Permission::bifrost_table_write()]);
            let second_caller = caller_with([Permission::bifrost_table_write()]);
            let name = unique_name();
            let req = register_req(&name, vec![field("id", DataTypeSpec::Int64)]);

            let (first, second) = tokio::join!(
                register_table(&state, first_caller.clone(), req.clone()),
                register_table(&state, second_caller.clone(), req),
            );
            let (first, second) = (
                first.expect("first registers"),
                second.expect("second registers"),
            );
            assert_eq!(first.table_uid, second.table_uid);

            let resource = format!("bifrost.datasets.{name}");
            for caller in [&first_caller, &second_caller] {
                let rows = audit_rows_for(&state, &scribe, caller, &resource).await;
                assert_eq!(rows.len(), 1, "each request records one verdict");
                assert_eq!(rows[0].outcome, "allowed");
            }
        });
    }

    #[test]
    fn bifrost_tables_register_conflicting_schema_returns_mismatch() {
        wyrd_runtime::runtime().block_on(async {
            let state = test_state().await;
            let caller = caller_with([Permission::bifrost_table_write()]);
            let name = unique_name();

            register_table(
                &state,
                caller.clone(),
                register_req(&name, vec![field("id", DataTypeSpec::Int64)]),
            )
            .await
            .expect("first register creates");

            let err = register_table(
                &state,
                caller.clone(),
                register_req(&name, vec![field("id", DataTypeSpec::Utf8)]),
            )
            .await
            .expect_err("conflicting schema is rejected");
            assert_eq!(err.status(), 409);
            assert_eq!(err.code(), "WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH");
        });
    }

    #[test]
    fn bifrost_tables_register_requires_write_permission() {
        wyrd_runtime::runtime().block_on(async {
            let state = test_state().await;
            let caller = caller_with([]);
            let err = register_table(
                &state,
                caller,
                register_req(&unique_name(), vec![field("id", DataTypeSpec::Int64)]),
            )
            .await
            .expect_err("no permission is denied");
            assert_eq!(err.status(), 403);
        });
    }

    /// Proves a caller holding table write cannot register into a built-in
    /// namespace such as `bifrost.traces`, which only the server owns.
    ///
    /// # Panics
    ///
    /// Panics when the registration succeeds or fails with a status other than 400.
    #[test]
    fn bifrost_tables_register_reserved_namespace_is_rejected() {
        wyrd_runtime::runtime().block_on(async {
            let state = test_state().await;
            let writer = caller_with([Permission::bifrost_table_write()]);
            let mut denied = register_req(&unique_name(), vec![field("id", DataTypeSpec::Int64)]);
            denied.namespace = "bifrost.traces".to_owned();
            let err = register_table(&state, writer, denied)
                .await
                .expect_err("built-in namespace is not caller-owned");
            assert_eq!(err.status(), 400);
        });
    }

    /// Proves a registered table is listed and described with its user field,
    /// and that list, register, and describe each audit one allowed verdict.
    ///
    /// # Panics
    ///
    /// Panics when register, list, or describe fails, the table or its `value`
    /// field is missing, or the audit rows differ from one allowed list row and
    /// one allowed register then describe row for the table.
    #[test]
    fn bifrost_tables_list_and_describe_reflect_registration() {
        wyrd_runtime::runtime().block_on(async {
            let (state, scribe) = RecordingScribe::attach(test_state().await);
            let caller = caller_with([
                Permission::bifrost_table_write(),
                Permission::bifrost_table_read(),
            ]);
            let name = unique_name();

            register_table(
                &state,
                caller.clone(),
                register_req(&name, vec![field("value", DataTypeSpec::Int64)]),
            )
            .await
            .expect("register creates");

            let entries = list_tables(&state, caller.clone(), &ListTablesQuery::default())
                .await
                .expect("list");
            assert!(
                entries
                    .iter()
                    .any(|e| e.name == name && e.namespace == "bifrost.datasets"),
                "registered table is listed"
            );

            let described = describe_table(
                &state,
                caller.clone(),
                "bifrost.datasets".to_owned(),
                name.clone(),
            )
            .await
            .expect("describe");
            assert_eq!(described.entry.name, name);
            assert!(
                described
                    .user_fields
                    .iter()
                    .any(|f| f.name == "value" && f.data_type == DataTypeSpec::Int64),
                "describe surfaces the user field"
            );

            let list_rows = audit_rows_for(&state, &scribe, &caller, "bifrost.tables").await;
            assert_eq!(
                list_rows.len(),
                1,
                "a permitted list audits its own read verdict exactly once"
            );
            assert_eq!(list_rows[0].operation, "bifrost.bifrost.list");
            assert_eq!(list_rows[0].outcome, "allowed");
            let table_rows = audit_rows_for(
                &state,
                &scribe,
                &caller,
                &format!("bifrost.datasets.{name}"),
            )
            .await;
            let operations: Vec<&str> = table_rows
                .iter()
                .map(|row| row.operation.as_str())
                .collect();
            assert_eq!(
                operations,
                vec!["bifrost.bifrost.register", "bifrost.bifrost.describe"],
                "register and describe each audit their own verdict once"
            );
            assert!(
                table_rows.iter().all(|row| row.outcome == "allowed"),
                "both permitted verdicts are recorded as allowed"
            );
        });
    }

    /// A denied list returns 403 and leaves one canonical deny row behind.
    ///
    /// # Panics
    ///
    /// Panics when the list succeeds or is not a 403, or the audit log does not
    /// hold exactly one denied `bifrost.bifrost.list` row for this caller.
    #[test]
    fn bifrost_tables_list_requires_read_permission() {
        wyrd_runtime::runtime().block_on(async {
            let (state, scribe) = RecordingScribe::attach(test_state().await);
            let caller = caller_with([]);
            let err = list_tables(&state, caller.clone(), &ListTablesQuery::default())
                .await
                .expect_err("no read permission is denied");
            assert_eq!(err.status(), 403);

            let rows = audit_rows_for(&state, &scribe, &caller, "bifrost.tables").await;
            assert_eq!(rows.len(), 1, "denied list appends exactly one audit row");
            assert_read_denial_row(&rows[0], "bifrost.bifrost.list", "bifrost.tables", &caller);
        });
    }

    /// A denied describe returns 403 and audits the requested table name.
    ///
    /// # Panics
    ///
    /// Panics when the describe succeeds or is not a 403, or the audit log does
    /// not hold exactly one denied `bifrost.bifrost.describe` row for the table.
    #[test]
    fn bifrost_tables_describe_requires_read_permission() {
        wyrd_runtime::runtime().block_on(async {
            let (state, scribe) = RecordingScribe::attach(test_state().await);
            let caller = caller_with([]);
            let name = unique_name();
            let err = describe_table(
                &state,
                caller.clone(),
                "bifrost.datasets".to_owned(),
                name.clone(),
            )
            .await
            .expect_err("no read permission is denied");
            assert_eq!(err.status(), 403);

            let resource = format!("bifrost.datasets.{name}");
            let rows = audit_rows_for(&state, &scribe, &caller, &resource).await;
            assert_eq!(
                rows.len(),
                1,
                "denied describe appends exactly one audit row"
            );
            assert_read_denial_row(&rows[0], "bifrost.bifrost.describe", &resource, &caller);
        });
    }
}
