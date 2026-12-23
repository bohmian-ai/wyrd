//! The benchmark Scribe control: stage and publish on request.
//!
//! Compiled only with the `bench` feature, which only the benchmark build
//! enables, so a shipped server has neither path. A benchmark moves its fixture
//! between the memtable, staged runs and published objects deliberately with
//! these two routes instead of waiting on rotation or retention, so what it
//! measures does not depend on timing.
//!
//! Both act on every tenant this replica holds, so both require the platform
//! administrator's `tenant_suspend` permission, the existing permission with
//! that reach, and each decision is audited like any other platform decision.
//! Neither is an OpenAPI operation, and neither has a compatibility promise.

use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::routing::post;
use bifrost_oracle::catalog::{BIFROST_CATALOG_NAME, BifrostCatalog, TableRef, TenantTableBinding};
use bifrost_oracle::contracts::ScribeError;
use bifrost_oracle::forge::{ForgeCommitNotice, ForgeTableKey, ForgeTableSettings};
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::scribe::ScribeImpl;
use iceberg::transaction::{ApplyTransactionAction as _, Transaction};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use utoipa_axum::router::OpenApiRouter;
use vala_sql::row_types::forge_tasks::ForgeTaskTableIdentity;
use wyrd_auth::platform_authz::{PLATFORM_TENANTS_RESOURCE, PlatformAuthorization};
use wyrd_runtime::Permission;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;

use crate::platform::identity::{authorize, commit_decision, operator};
use crate::state::PlatformState;
use wyrd_server_auth::PlatformCaller;
use wyrd_server_http::{WyrdErrorResponse, internal_failure};

/// Serializes control requests on this replica: a second waits for the first.
static CONTROL: Mutex<()> = Mutex::const_new(());

/// Iceberg table property enabling Forge compaction.
const ENABLE_COMPACTION: &str = "wyrd.forge.enable-compaction";

/// Iceberg table property setting the snapshot count that triggers Forge compaction.
const TRIGGER_SNAPSHOT_COUNT: &str = "wyrd.forge.compaction.trigger-snapshot-count";

/// Build the benchmark control routes.
pub fn platform_benchmark_router(state: PlatformState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .route("/platform/benchmark/scribe/stage", post(stage))
        .route("/platform/benchmark/scribe/publish", post(publish))
        .route(
            "/platform/benchmark/compaction/enable",
            post(enable_compaction),
        )
        .route(
            "/platform/benchmark/compaction/status",
            post(compaction_status),
        )
        .route("/platform/benchmark/vortex/inspect", post(inspect_vortex))
        .route(
            "/platform/benchmark/tenant/seed-role",
            post(seed_tenant_role),
        )
        .with_state(state)
}

/// Stage every writable row this replica holds, publishing nothing.
///
/// Answers `{"rows_staged": n}` once every row acknowledged before the request
/// is in a durable, query-registered staged run.
///
/// # Errors
/// Returns 401 without a platform session, 403 without `tenant_suspend`, and a
/// stable internal error when this replica has no Scribe or a shard cannot
/// stage; staged shards stay staged and a retry stages the rest.
#[tracing::instrument(level = "info", skip_all)]
async fn stage(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
) -> Result<Json<serde_json::Value>, WyrdErrorResponse> {
    let rows = control(&state, &caller, |scribe| async move {
        scribe.stage_writable().await
    })
    .await?;
    Ok(Json(serde_json::json!({ "rows_staged": rows })))
}

/// Stage, claim and publish every row this replica holds.
///
/// Runs the production stage, claim and publish path, so each claim installs
/// its learned layout as it does on rotation. Answers
/// `{"claims_published": n}`.
///
/// # Errors
/// As [`stage`]; claims already published stay published and a retry
/// publishes the rest.
#[tracing::instrument(level = "info", skip_all)]
async fn publish(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
) -> Result<Json<serde_json::Value>, WyrdErrorResponse> {
    let claims = control(&state, &caller, |scribe| async move {
        scribe.flush_staged().await
    })
    .await?;
    Ok(Json(serde_json::json!({ "claims_published": claims })))
}

/// Authorize and audit a platform benchmark control request.
///
/// # Errors
/// Returns 401 without a platform session, 403 without `tenant_suspend`, or an
/// internal error if the audit decision cannot be committed.
async fn authorize_benchmark(
    state: &PlatformState,
    caller: &PlatformCaller,
) -> Result<(), WyrdErrorResponse> {
    let pool = operator(state)?;
    // The handle must outlive the transaction it lends out.
    let authz =
        PlatformAuthorization::new(pool.clone(), Arc::clone(state.bifrost.scribe_outbox()) as _);
    let decision = authorize(
        &authz,
        caller,
        &Permission::tenant_suspend(),
        PLATFORM_TENANTS_RESOURCE,
    )
    .await?;
    commit_decision(decision).await?;
    Ok(())
}

/// Authorize, audit and run one Scribe transition, one request at a time.
///
/// The transition runs on its own task, so a dropped connection never cancels
/// one already started.
///
/// # Errors
/// Returns the authorization error, or an internal error when this replica has
/// no Scribe or the transition fails.
async fn control<F, Fut>(
    state: &PlatformState,
    caller: &PlatformCaller,
    transition: F,
) -> Result<usize, WyrdErrorResponse>
where
    F: FnOnce(Arc<ScribeImpl>) -> Fut,
    Fut: Future<Output = Result<usize, ScribeError>> + Send + 'static,
{
    authorize_benchmark(state, caller).await?;
    let Some(runtime) = state.bifrost.scribe() else {
        return Err(WyrdError::Internal {
            message: "this replica runs no Scribe".to_owned(),
            details: serde_json::json!({ "role": "scribe" }),
        }
        .into());
    };
    let scribe = Arc::clone(runtime.scribe());
    let _turn = CONTROL.lock().await;
    tokio::spawn(transition(scribe))
        .await
        .map_err(|error| internal_failure("the Scribe transition stopped", &error))?
        .map_err(|error| internal_failure("the Scribe transition failed", &error).into())
}

/// Request to enable Forge compaction on a tenant's Bifrost Iceberg table.
#[derive(Debug, Deserialize)]
struct EnableCompactionRequest {
    /// Owning data tenant identifier.
    tenant_id: DataTenantId,
    /// Bifrost namespace name (`traces`, `logs`, `metrics`, `datasets`, `gateway`, etc.).
    namespace: String,
    /// Logical table name within `namespace`.
    table: String,
    /// Snapshot count threshold written to `wyrd.forge.compaction.trigger-snapshot-count`.
    trigger_snapshot_count: u64,
    /// When true, skip updating properties if the table already has `total-data-files == "1"`.
    #[serde(default)]
    skip_if_single_file: bool,
}

/// Snapshot metadata returned by [`enable_compaction`].
#[derive(Debug, Serialize)]
struct EnableCompactionResponse {
    /// True when `skip_if_single_file` was set and the table already had 1 data file.
    skipped: bool,
    /// Current Iceberg snapshot id before any compaction runs.
    before_snapshot_id: Option<i64>,
    /// Value of `total-data-files` in the current snapshot summary, if present.
    before_data_files: Option<String>,
}

/// Request to inspect a tenant's Bifrost Iceberg table snapshot status.
#[derive(Debug, Deserialize)]
struct CompactionStatusRequest {
    /// Owning data tenant identifier.
    tenant_id: DataTenantId,
    /// Bifrost namespace name.
    namespace: String,
    /// Logical table name within `namespace`.
    table: String,
}

/// Current snapshot status returned by [`compaction_status`].
#[derive(Debug, Serialize)]
struct CompactionStatusResponse {
    /// Current Iceberg snapshot id, if any snapshot exists.
    current_snapshot_id: Option<i64>,
    /// Value of `total-data-files` in the current snapshot summary, if present.
    data_files: Option<String>,
}

/// Request to inspect sealed Vortex files on this replica's local store.
#[derive(Debug, Deserialize)]
struct InspectVortexRequest {
    /// Local filesystem paths of sealed `.vortex` files to inspect.
    paths: Vec<String>,
}

/// Footer and shredded-key summary of one sealed Vortex file.
#[derive(Debug, Serialize)]
struct VortexFileInspection {
    /// Row count recorded in the sealed Vortex footer.
    row_count: u64,
    /// Keys shredded under `attributes.typed_value` when the file is a span
    /// file (`span_id` and `attributes` present), or `None` otherwise.
    shredded_span_keys: Option<Vec<String>>,
}

/// Response returned by [`inspect_vortex`].
#[derive(Debug, Serialize)]
struct InspectVortexResponse {
    /// Inspection summaries in the exact order of the request's `paths`.
    files: Vec<VortexFileInspection>,
}

/// Request to insert a custom tenant role for benchmark workloads.
#[derive(Debug, Deserialize)]
struct SeedTenantRoleRequest {
    /// Owning data tenant identifier.
    tenant_id: DataTenantId,
    /// Role name to insert into the tenant's auth schema.
    role_name: String,
    /// JSON array of permission grants for the role.
    permissions: serde_json::Value,
}

/// Parses a Bifrost namespace string into its enum variant.
fn parse_namespace(name: &str) -> Result<BifrostNamespace, WyrdErrorResponse> {
    match name {
        "system" | "audit" => Ok(BifrostNamespace::Audit),
        "bifrost" => Ok(BifrostNamespace::Bifrost),
        "traces" => Ok(BifrostNamespace::Traces),
        "metrics" => Ok(BifrostNamespace::Metrics),
        "logs" => Ok(BifrostNamespace::Logs),
        "drift" => Ok(BifrostNamespace::Drift),
        "verification" => Ok(BifrostNamespace::Verification),
        "datasets" => Ok(BifrostNamespace::Datasets),
        "gateway" => Ok(BifrostNamespace::Gateway),
        "storage" => Ok(BifrostNamespace::Storage),
        other => Err(WyrdError::Validation {
            message: format!("unknown Bifrost namespace `{other}`"),
            details: serde_json::json!({ "namespace": other }),
        }
        .into()),
    }
}

/// Borrows the Scribe runtime's Iceberg catalog.
fn scribe_catalog(state: &PlatformState) -> Result<Arc<BifrostCatalog>, WyrdErrorResponse> {
    let Some(runtime) = state.bifrost.scribe() else {
        return Err(WyrdError::Internal {
            message: "this replica runs no Scribe".to_owned(),
            details: serde_json::json!({ "role": "scribe" }),
        }
        .into());
    };
    Ok(Arc::clone(runtime.catalog()))
}

/// Enable Forge compaction on one tenant Iceberg table.
///
/// # Errors
/// Returns 401/403 on authz failure, validation error on unknown namespace, or
/// an internal error when the catalog or table transaction fails.
#[tracing::instrument(level = "info", skip_all)]
async fn enable_compaction(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    Json(request): Json<EnableCompactionRequest>,
) -> Result<Json<EnableCompactionResponse>, WyrdErrorResponse> {
    authorize_benchmark(&state, &caller).await?;
    let namespace = parse_namespace(&request.namespace)?;
    let catalog = scribe_catalog(&state)?;
    let binding =
        TenantTableBinding::resolve((request.tenant_id, TableRef::new(namespace, &request.table)))
            .map_err(|error| internal_failure("resolve table binding", &error))?;
    let iceberg = catalog.iceberg_catalog();
    let table = iceberg
        .load_table(&binding.table_ident())
        .await
        .map_err(|error| internal_failure("load Iceberg table", &error))?;
    let before_snapshot_id = table.metadata().current_snapshot_id();
    let before_data_files = table.metadata().current_snapshot().and_then(|snap| {
        snap.summary()
            .additional_properties
            .get("total-data-files")
            .cloned()
    });
    if request.skip_if_single_file && before_data_files.as_deref() == Some("1") {
        return Ok(Json(EnableCompactionResponse {
            skipped: true,
            before_snapshot_id,
            before_data_files,
        }));
    }
    let tx = Transaction::new(&table);
    let updated = tx
        .update_table_properties()
        .set(ENABLE_COMPACTION.to_owned(), "true".to_owned())
        .set(
            TRIGGER_SNAPSHOT_COUNT.to_owned(),
            request.trigger_snapshot_count.to_string(),
        )
        .apply(tx)
        .map_err(|error| internal_failure("build compaction property update", &error))?
        .commit_once(iceberg.as_ref())
        .await
        .map_err(|error| internal_failure("commit compaction property update", &error))?;
    notify_forge_compaction_enabled(
        &state,
        request.tenant_id,
        namespace,
        &request.table,
        &updated,
    );
    Ok(Json(EnableCompactionResponse {
        skipped: false,
        before_snapshot_id,
        before_data_files,
    }))
}

/// Best-effort scheduling input to the local Forge leader after compaction is
/// enabled on a benchmark table.
///
/// Records one pending commit notice with the updated table properties so
/// compaction is evaluated against the configured snapshot threshold or
/// interval without waiting for another write. Skips delivery when this node
/// has no Forge handle, does not hold the leader term, or the table has no
/// current snapshot; invalid settings or refused notices are logged as
/// warnings and do not fail the already-committed property update.
fn notify_forge_compaction_enabled(
    state: &PlatformState,
    tenant: DataTenantId,
    namespace: BifrostNamespace,
    table_name: &str,
    updated: &iceberg::table::Table,
) {
    let Some(forge) = state.forge_handle() else {
        return;
    };
    let Some(term) = forge.held_leader_term() else {
        return;
    };
    let Some(snapshot_id) = updated.metadata().current_snapshot_id() else {
        return;
    };
    let table =
        match ForgeTaskTableIdentity::new(BIFROST_CATALOG_NAME, namespace.as_str(), table_name) {
            Ok(table) => table,
            Err(error) => {
                tracing::warn!(
                    table = %table_name,
                    error = %error,
                    "benchmark compaction enable could not build Forge table identity"
                );
                return;
            }
        };
    let settings = match ForgeTableSettings::from_properties(updated.metadata().properties()) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::warn!(
                table = %table_name,
                error = %error,
                "benchmark compaction enable could not parse Forge table settings"
            );
            return;
        }
    };
    let notice = ForgeCommitNotice {
        key: ForgeTableKey { tenant, table },
        snapshot_id,
        settings,
    };
    if let Err(error) = forge.accept_commit_notice(term.fencing_token(), notice) {
        tracing::warn!(
            table = %table_name,
            error = %error,
            "benchmark compaction enable could not notify Forge leader"
        );
    }
}

/// Inspect the current snapshot id and data-file count of one tenant Iceberg table.
///
/// # Errors
/// Returns 401/403 on authz failure, validation error on unknown namespace, or
/// an internal error when the catalog or table load fails.
#[tracing::instrument(level = "info", skip_all)]
async fn compaction_status(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    Json(request): Json<CompactionStatusRequest>,
) -> Result<Json<CompactionStatusResponse>, WyrdErrorResponse> {
    authorize_benchmark(&state, &caller).await?;
    let namespace = parse_namespace(&request.namespace)?;
    let catalog = scribe_catalog(&state)?;
    let binding =
        TenantTableBinding::resolve((request.tenant_id, TableRef::new(namespace, &request.table)))
            .map_err(|error| internal_failure("resolve table binding", &error))?;
    let iceberg = catalog.iceberg_catalog();
    let table = iceberg
        .load_table(&binding.table_ident())
        .await
        .map_err(|error| internal_failure("load Iceberg table", &error))?;
    let current_snapshot_id = table.metadata().current_snapshot_id();
    let data_files = table.metadata().current_snapshot().and_then(|snap| {
        snap.summary()
            .additional_properties
            .get("total-data-files")
            .cloned()
    });
    Ok(Json(CompactionStatusResponse {
        current_snapshot_id,
        data_files,
    }))
}

/// Inspect sealed Vortex files on disk via `bifrost_oracle::vortex::SealedRun`.
///
/// # Errors
/// Returns 401/403 on authz failure, or an internal error if any file cannot be
/// opened or its schema cannot be decoded.
#[tracing::instrument(level = "info", skip_all)]
async fn inspect_vortex(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    Json(request): Json<InspectVortexRequest>,
) -> Result<Json<InspectVortexResponse>, WyrdErrorResponse> {
    authorize_benchmark(&state, &caller).await?;
    let files = tokio::task::spawn_blocking(move || {
        request
            .paths
            .into_iter()
            .map(|path| inspect_one_vortex_file(Path::new(&path)))
            .collect::<Result<Vec<_>, String>>()
    })
    .await
    .map_err(|error| internal_failure("Vortex inspection task stopped", &error))?
    .map_err(|message| WyrdError::Internal {
        message,
        details: serde_json::json!({}),
    })?;
    Ok(Json(InspectVortexResponse { files }))
}

/// Opens one sealed Vortex file and extracts its footer row count and shredded
/// span attribute keys.
fn inspect_one_vortex_file(path: &Path) -> Result<VortexFileInspection, String> {
    let run = bifrost_oracle::vortex::SealedRun::open_recovered(path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let row_count = run.footer().row_count();
    let schema = run
        .stored_schema()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let shredded_span_keys = match (
        schema.field_with_name("span_id"),
        schema.field_with_name("attributes"),
    ) {
        (Ok(_), Ok(attributes)) => {
            if let arrow::datatypes::DataType::Struct(storage) = attributes.data_type() {
                let keys = match storage
                    .find("typed_value")
                    .map(|(_, field)| field.data_type())
                {
                    Some(arrow::datatypes::DataType::Struct(keys)) => {
                        keys.iter().map(|key| key.name().clone()).collect()
                    }
                    _ => Vec::new(),
                };
                Some(keys)
            } else {
                Some(Vec::new())
            }
        }
        _ => None,
    };
    Ok(VortexFileInspection {
        row_count,
        shredded_span_keys,
    })
}

/// Insert a custom tenant role for a benchmark workload via `TenantConn`.
///
/// # Errors
/// Returns 401/403 on authz failure, or an internal error if Postgres rejects
/// the tenant connection or role insert.
#[tracing::instrument(level = "info", skip_all)]
async fn seed_tenant_role(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    Json(request): Json<SeedTenantRoleRequest>,
) -> Result<Json<serde_json::Value>, WyrdErrorResponse> {
    authorize_benchmark(&state, &caller).await?;
    let mut conn = state
        .postgres
        .tenant_conn(request.tenant_id)
        .await
        .map_err(|error| internal_failure("open tenant connection", &error))?;
    let role = wyrd_runtime::RoleRef::new(&request.role_name)
        .map_err(|error| internal_failure("validate tenant role name", &error))?;
    wyrd_sql::queries::auth::insert_role(
        &mut conn,
        uuid::Uuid::new_v4(),
        &role,
        &request.permissions,
        false,
    )
    .await
    .map_err(|error| internal_failure("insert tenant role", &error))?;
    conn.commit()
        .await
        .map_err(|error| internal_failure("commit tenant role", &error))?;
    Ok(Json(serde_json::json!({ "seeded": true })))
}
