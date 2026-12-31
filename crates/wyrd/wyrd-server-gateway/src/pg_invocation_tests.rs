//! Postgres-backed proofs for governed gateway invocation, cross-replica
//! admission, and ledger settlement.

use std::collections::BTreeSet;
use std::fs::Permissions;
use std::num::{NonZeroU32, NonZeroU64};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use chrono::{TimeDelta, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;
use tracing_subscriber::fmt::format::FmtSpan;
use uuid::Uuid;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};
use wyrd_dev_fixtures::pg::PgFixture;
use wyrd_gateway::{
    AttemptRecord, AttemptResult, AttemptUsage, CallExecution, CallPlan, CredentialResolver,
    DeploymentHealth, ExecutionTiming, FailureClass, GatewayCost, GatewayEngine, IngressDialect,
    MediaAnswer, ResponseBody, ResponseCapture,
};
use wyrd_runtime::{Action, Permission, PermissionSet, Principal, PrincipalKind, Resource};
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::Decimal;
use wyrd_spec::auth::GatewayAccess;
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::{
    FALLBACK_HEADER, GatewayCallId, GatewayCallOutcome, GatewayCaptureMode,
    GatewayCapturePolicyWrite, GatewayFallbackOverride, GatewayLimit, GatewayLimitSubject,
    GatewayOperation, GatewayPayloadField, GatewayPolicyTarget, GatewayPriceVersionWrite, ModelRef,
};
use wyrd_spec::ids::{ProviderCredentialName, ProviderDeploymentName};
use wyrd_sql::queries::gateway::{claim_gateway_batch, record_gateway_batch};
use wyrd_sql::row_types::gateway::GatewayBatchRow;
use wyrd_storage::{LocalSigner, StorageHandle};

use super::ledger::{Accounted, GatewayLedger, LedgerCall};
use super::pg_administration_tests::{assigned, test_state};
use super::pg_gateway_support::{
    Scripted, Step, admin, amount, audit_decisions, capture_metadata, completed, configure,
    drain_gateway, failed, gateway_over, invoker, model, model_access, open_access, persist,
    principal, reloaded, request, serving, settle_gateway_tasks, usage, warm,
};
use super::routes::{self, JsonBody};
use super::telemetry::IngressClock;
use super::{
    GatewayAdministration, GatewayCallAttribution, GatewayCallRequest, GatewayCallResponse,
    GatewayInvocation,
};
use crate::state::GatewayState;
use crate::state::test_support::seeded_kms;
use wyrd_server_auth::Caller;
use wyrd_server_http::WyrdErrorResponse;
use wyrd_server_http::middleware::body_limit::BodyCustody;
use wyrd_server_outbox::capture::object_path;
use wyrd_server_outbox::recording::RecordingScribe;

use observers::{SeriesRecorder, TraceBuffer};

mod accounting;
mod admission;
mod batches;
mod capture;
mod ingress;
mod observability;
mod observers;
mod prepared;
mod resources;

/// Builds one serving replica over `fixture` whose engine uses `dispatch`.
async fn replica(fixture: &PgFixture, dispatch: impl Into<GatewayEngine>) -> GatewayState {
    serving(test_state(fixture).await.with_owners_for_test(|owners| {
        owners.gateway = gateway_over(dispatch, None);
    }))
    .await
}

/// Daily tenant budget of `amount` USD over every call, refusing once exhausted.
fn daily_budget(amount: &str) -> Value {
    json!([{"subject": "tenant", "target": "all", "period": "calendar_day_utc", "amount": amount,
        "currency": "USD", "on_exhaustion": "reject"}])
}

/// Decodes a handler response body as JSON.
async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body reads");
    serde_json::from_slice(&bytes).expect("json body")
}

/// Every server's committed spend of `tenant`'s one-day budget periods,
/// summed: reserved cost of unsettled calls plus actual cost of settled ones.
///
/// # Panics
/// Panics when the tenant connection, read, or commit fails.
async fn day_spend(fixture: &PgFixture, tenant: DataTenantId) -> GatewayCost {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let spend: String = sqlx::query_scalar(
        "SELECT COALESCE(SUM(spend), 0)::text FROM wyrd.gateway_usage_spend \
         WHERE period_end - period_start = interval '1 day'",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("spend reads");
    conn.commit().await.expect("spend read commits");
    GatewayCost::parse(&spend).expect("spend decodes")
}

/// The captured `bifrost.gateway.calls` row of `call_id` as a JSON object of
/// its scalar columns, null columns absent; the row is where a call's
/// usage, cost, and pricing are recorded.
///
/// # Panics
/// Panics when `scribe` acknowledged no row for the call.
fn captured(scribe: &RecordingScribe, call_id: GatewayCallId) -> Value {
    let id = call_id.as_uuid().to_string();
    scribe
        .calls()
        .into_iter()
        .find(|row| row.get("call_id").and_then(Value::as_str) == Some(id.as_str()))
        .map_or_else(|| panic!("no captured row for call {id}"), Value::Object)
}

/// The cost a captured call `row` records.
///
/// # Panics
/// Panics when the row records no cost or a malformed one.
fn row_cost(row: &Value) -> Decimal {
    let cost = match &row["cost"] {
        Value::String(cost) => cost.clone(),
        Value::Number(cost) => cost.to_string(),
        other => panic!("the row records no cost: {other} in {row}"),
    };
    Decimal::new(&cost).expect("captured cost is a decimal")
}

/// Synchronizes `state`'s quota usage for `tenant` now, failing the test
/// when storage refuses.
async fn sync(state: &GatewayState, tenant: DataTenantId) {
    state
        .gateway
        .usage()
        .sync(state.postgres.wyrd(), tenant)
        .await
        .expect("usage synchronizes");
}

/// Sums requests every server persisted across every limit window of `tenant`.
async fn window_requests(fixture: &PgFixture, tenant: DataTenantId) -> i64 {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let requests: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(requests), 0)::bigint FROM wyrd.gateway_usage_windows",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("window requests read");
    conn.commit().await.expect("window read commits");
    requests
}

/// Asserts a decimal equals `expected` numerically.
fn assert_cost(actual: &Decimal, expected: &str) {
    assert_eq!(
        GatewayCost::from_decimal(actual),
        GatewayCost::parse(expected).expect("expected cost"),
        "{} != {expected}",
        actual.as_str()
    );
}

/// A tenant ingress budget, with `on_exhaustion`, of 10 bytes, exhausted by
/// 10 published measured bytes.
async fn exhaust_ingress(fixture: &PgFixture, state: &GatewayState, on_exhaustion: &str) {
    let rules = json!({ "bifrost_ingress": {
        "period": "calendar_day_utc", "bytes": 10, "on_exhaustion": on_exhaustion,
    } });
    state
        .tenant_policies
        .set_usage_for_test(
            &state.postgres,
            fixture.data_tenant_id(),
            &serde_json::from_value(rules).expect("valid resource rules"),
            10,
        )
        .await;
}

/// Serves one streaming chat answer that sends `frame` and then holds the
/// connection open; the task reports whether the gateway closed it, and the
/// returned [`Notify`] fires once the whole request was received. The returned
/// listener stays bound, so it queues any further connection, such as a
/// replay's, for the test to accept.
///
/// # Panics
///
/// Panics when the listener cannot bind, accept, read, or write.
async fn held_upstream(
    frame: &'static str,
) -> (u16, JoinHandle<bool>, Arc<Notify>, Arc<TcpListener>) {
    let listener = Arc::new(TcpListener::bind("127.0.0.1:0").await.expect("bind"));
    let accepting = Arc::clone(&listener);
    let port = listener.local_addr().expect("addr").port();
    let received = Arc::new(Notify::new());
    let entered = Arc::clone(&received);
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = accepting.accept().await.expect("accept");
        let (mut request, mut buffer) = (Vec::new(), [0_u8; 4096]);
        loop {
            let read = socket.read(&mut buffer).await.expect("read");
            request.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&request);
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text[..end]
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|value| value.trim().parse::<usize>().expect("length"))
                    })
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{frame}\r\n",
            frame.len()
        );
        entered.notify_one();
        socket.write_all(head.as_bytes()).await.expect("write");
        matches!(socket.read(&mut buffer).await, Ok(0) | Err(_))
    });
    (port, upstream, received, listener)
}

/// Builds a gateway replica whose Bifrost catalog is bound to `fixture`'s own
/// Postgres.
///
/// The shared unit-test catalog lives over its own embedded fixture, so this
/// fixture's tenant does not exist there and cannot register a table. Capture
/// retrieval authorization resolves the tenant's registered `bifrost.gateway.calls`,
/// so it needs a catalog that shares the tenant registry the rest of the state
/// uses.
async fn replica_with_fixture_catalog(
    fixture: &PgFixture,
    dispatch: impl Into<GatewayEngine>,
) -> GatewayState {
    let postgres = Arc::new(wyrd_server_foundation::ServerPostgres::from_parts(
        fixture.wyrd_postgres().clone(),
        fixture.vala_postgres().clone(),
    ));
    let root = tempfile::tempdir()
        .expect("gateway storage tempdir")
        .keep()
        .join("gateway-storage");
    std::fs::create_dir_all(&root).expect("storage root creates");
    let storage = Arc::new(StorageHandle::new(
        LocalSigner::new(root).expect("local signer creates"),
    ));
    let bifrost_storage = Arc::new(
        bifrost_oracle::storage::BifrostStorage::new(
            storage.backend_config(),
            bifrost_oracle::storage::BifrostStoragePolicy::resolve(
                bifrost_oracle::storage::BifrostStorageConfig::default(),
                u64::from(u32::MAX),
                false,
            )
            .expect("the default storage policy is valid"),
        )
        .expect("the local Bifrost store builds"),
    );
    let catalog = Arc::new(
        bifrost_oracle::catalog::BifrostCatalog::new(
            secrecy::ExposeSecret::expose_secret(fixture.catalog_dsn()),
            bifrost_storage,
            fixture.vala_postgres().clone(),
        )
        .await
        .expect("the catalog builds against the fixture"),
    );
    let state = crate::state::test_support::test_app_state(postgres, storage, catalog)
        .with_owners_for_test(|owners| {
            owners.gateway = gateway_over(dispatch, None);
        });
    serving(state).await
}

/// Exact bytes of the captured binary answer; the marker makes their absence
/// from Bifrost meaningful.
const PAYLOAD_OBJECT_BYTES: &[u8] = b"\x89PNG\r\n\x1a\ncaptured-object-bytes";

/// A completed attempt answering with `bytes` as binary media, carrying the
/// adapter's credential-free media capture of the same bytes.
fn media_completed(bytes: &[u8]) -> AttemptResult {
    let answer = MediaAnswer {
        content_type: "image/png".to_owned(),
        bytes: bytes.to_vec().into(),
    };
    AttemptResult::Completed {
        capture: Some(ResponseCapture::Media(answer.clone())),
        body: ResponseBody::Media(answer),
        usage: usage(100, 50),
    }
}
