//! Drift baselines the fitter cases seed, fit and read back.

use std::sync::Arc;
use std::time::Duration;

use arrow::array::Float64Array;
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use datafusion::parquet::arrow::ArrowWriter;
use sha2::{Digest as _, Sha256};
use wyrd_server_verification::RuntimeLimits;
use wyrd_server_verification::fitter::{BaselineFitter, FitGate};
use wyrd_spec::card::verifier::DriftBaselineState;
use wyrd_spec::ids::CardUid;
use wyrd_sql::queries::drift_baselines::DriftBaselineQueue;
use wyrd_testing::WyrdTestServer;
use wyrd_testing::verification::VerificationFixture;

use super::{Harness, drift_requirement};

/// Insert a pending baseline fit of `verifier` from `data` in `seed`'s tenant.
///
/// # Panics
/// Panics when the insert or its commit fails.
pub(super) async fn pending_baseline(
    server: &WyrdTestServer,
    seed: &VerificationFixture,
    verifier: &CardUid,
    data: &CardUid,
) {
    let mut conn = server
        .state()
        .postgres
        .wyrd()
        .tenant_conn(seed.tenant())
        .await
        .expect("tenant connection opens");
    DriftBaselineQueue::default()
        .insert_pending(&mut conn, verifier, &drift_requirement(), data)
        .await
        .expect("baseline inserts");
    conn.commit().await.expect("baseline commits");
}

/// Read the baseline state of `verifier` in `seed`'s tenant.
///
/// # Panics
/// Panics when the read fails or the baseline does not exist.
pub(super) async fn baseline_state(
    server: &WyrdTestServer,
    seed: &VerificationFixture,
    verifier: &CardUid,
) -> DriftBaselineState {
    let mut conn = server
        .state()
        .postgres
        .wyrd()
        .tenant_conn(seed.tenant())
        .await
        .expect("tenant connection opens");
    DriftBaselineQueue::default()
        .status(&mut conn, verifier)
        .await
        .expect("baseline reads")
        .expect("baseline exists")
        .state
}

/// Write a small Parquet artifact for `data` and record it as a completed
/// Card file in the object inventory, so a fit of a baseline pinned to
/// `data` decodes and settles `ready`.
///
/// # Panics
/// Panics when the Parquet encode, the storage write, or the inventory
/// record fails.
pub(super) async fn baseline_artifact(
    server: &WyrdTestServer,
    seed: &VerificationFixture,
    data: &CardUid,
) {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "latency_ms",
        DataType::Float64,
        false,
    )]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Float64Array::from(vec![1.0, 2.0, 3.0]))],
    )
    .expect("baseline batch");
    let mut bytes = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut bytes, schema, None).expect("parquet writer");
    writer.write(&batch).expect("batch writes");
    writer.close().expect("writer closes");

    let sha256 = STANDARD.encode(Sha256::digest(&bytes));
    let path = wyrd_storage::tenant_path::build(seed.tenant(), data.as_str(), "data/data.parquet");
    let storage = &server.state().storage;
    let object = wyrd_storage::tenant_path::validate(&path, seed.tenant()).expect("valid path");
    storage
        .put_object(
            &object,
            bytes.clone(),
            wyrd_spec::storage::ObjectDetail {
                sha256: Some(sha256),
                content_type: Some("application/vnd.apache.parquet".to_owned()),
                ..wyrd_spec::storage::ObjectDetail::default()
            },
        )
        .await
        .expect("artifact writes");
}

/// Read `(state, attempts)` of `verifier`'s baseline row.
///
/// # Panics
/// Panics when the read fails or the row does not exist.
pub(super) async fn baseline_row(harness: &Harness, verifier: &CardUid) -> (String, i32) {
    sqlx::query_as(
        "SELECT state, attempts FROM wyrd.drift_baselines \
          WHERE data_tenant_id = $1 AND verifier_uid = $2",
    )
    .bind(harness.seed.tenant().as_uuid())
    .bind(verifier.as_uuid())
    .fetch_one(&harness.assertion)
    .await
    .expect("baseline row reads")
}

/// A fitter over `harness`'s server with `drain_grace`, holding fits at `gate`.
///
/// # Panics
/// Panics when the server has no operator pool.
pub(super) fn fitter(
    harness: &Harness,
    drain_grace: Duration,
    gate: &FitGate,
) -> Arc<BaselineFitter> {
    let state = harness.server.state();
    let limits = RuntimeLimits {
        drain_grace,
        ..Harness::limits()
    };
    Arc::new(
        BaselineFitter::new(
            state.postgres.wyrd().clone(),
            state
                .postgres
                .operator_pool()
                .expect("server has an operator pool"),
            state.verification_state().clone(),
            &limits,
        )
        .with_fit_gate(gate.clone()),
    )
}
