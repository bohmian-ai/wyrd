//! Oracle journeys — Journey 3.2 prepared scalar SQL execution and REQ-011
//! work-diagnostic verification across single-pod, rebound, PeerCluster remote
//! worker, in-flight cancellation, and post-output streaming failure seams.
//!
//! Module of the `oracle` binary; see `main.rs` for the capability it proves
//! and `support.rs` for the fixtures it shares.

use std::sync::Arc;
use std::time::Duration;

use arrow::array::{Array, Float64Array, Int64Array};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use object_store::ObjectStoreExt as _;
use wyrd_client::WyrdClient;
use wyrd_server_foundation::ServerTarget;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryClass, QueryTerminalOutcome, QueryWarning};
use wyrd_testing::bifrost::telemetry::{BifrostMetricKind, BifrostTelemetryDelta};
use wyrd_testing::bifrost::{BifrostClusterSpec, ScribeCacheMode, WyrdTestCluster};

use crate::analytical_activation::{
    COORDINATOR, PEER_FOLLOWERS, PEER_SCRIBE, RemoteWork, sdk_code,
};
use crate::peer_cluster::PeerCluster;
use crate::support::*;

/// Pinned work-diagnostic counter name for `<=1,024`-value prepared tiles
/// consumed by `oracle/fused/` scalar execution.
const PREPARED_TILES_CONSUMED_METRIC: &str = "prepared_tiles_consumed";

/// Pinned work-diagnostic counter name for fallback/generic decoded spans on
/// unsupported encodings or old editions.
const GENERIC_DECODE_SPANS_METRIC: &str = "generic_decode_spans";

/// Process-launch environment variable that opts into Oracle query work
/// diagnostics capture.
const WORK_DIAGNOSTICS_ENV: &str = "WYRD_ORACLE_WORK_DIAGNOSTICS";

/// Stable public error code returned when a running query is cancelled or
/// fails on a post-output stale/missing persisted object
/// (`BifrostError::QueryExecutionFailed`).
const QUERY_EXECUTION_FAILED_CODE: &str = "WYRD_VALA_500_QUERY_EXECUTION_FAILED";

/// Stable public error code returned when a running query exceeds its
/// absolute deadline (`BifrostError::QueryTimeout`).
const QUERY_TIMEOUT_CODE: &str = "WYRD_VALA_504_QUERY_TIMEOUT";

/// Stable public error code returned when an admitted query exhausts its
/// governed memory pool (`BifrostError::QueryResourcesExhausted`).
const QUERY_RESOURCES_EXHAUSTED_CODE: &str = "WYRD_VALA_503_QUERY_RESOURCES_EXHAUSTED";

/// Tight query deadline used to trigger in-flight deadline expiry while an
/// uncached object read is stalled.
const PREPARED_SCALAR_STALL_DEADLINE_MS: i64 = 2_000;

/// Schema for scalar aggregate journeys: non-null `id`, nullable `val`, and
/// high-entropy `unused_payload_head` / `unused_payload_tail` padding columns
/// placed before and after `val` so `val`'s persisted segment lies outside
/// both `id`'s 64 KiB cache block and the 64 KiB file footer window.
fn scalar_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("unused_payload_head", DataType::Utf8, false),
        Field::new("val", DataType::Int64, true),
        Field::new("unused_payload_tail", DataType::Utf8, false),
    ]))
}

/// Encodes one deterministic row for [`scalar_schema`].
fn scalar_row(id: i64, val: Option<i64>) -> Vec<u8> {
    serde_json::json!({
        "id": id,
        "unused_payload_head": unused_payload(id),
        "val": val,
        "unused_payload_tail": unused_payload(id.wrapping_add(100_000)),
    })
    .to_string()
    .into_bytes()
}

/// Registers one tenant-owned table with [`scalar_schema`].
///
/// # Errors
///
/// Returns the catalog error when registration fails.
async fn register_scalar_table(
    server: &wyrd_testing::WyrdTestServer,
    tenant: wyrd_spec::DataTenantId,
    table: &str,
) -> Result<(), JourneyError> {
    let fields = scalar_schema()
        .fields()
        .iter()
        .map(|field| field.as_ref().clone())
        .collect();
    register_table_with(server, tenant, table, fields).await
}

/// Sums every `oracle_query_profile_count_total` counter sample in `delta`
/// whose `event` label equals `metric_name` or ends with `.<metric_name>`.
fn profile_count_metric(delta: &BifrostTelemetryDelta, metric_name: &str) -> f64 {
    let suffix = format!(".{metric_name}");
    delta
        .metrics
        .iter()
        .filter(|sample| {
            sample.family == "oracle_query_profile_count_total"
                && sample.kind == BifrostMetricKind::Counter
                && sample
                    .labels
                    .get("event")
                    .is_some_and(|event| event == metric_name || event.ends_with(&suffix))
        })
        .map(|sample| sample.value)
        .sum()
}

/// Runs one SQL query through the public SDK and returns `(query_class, batches)`.
///
/// # Errors
///
/// Returns any SDK, transport, or missing-terminal error.
async fn run_scalar_query(
    client: &WyrdClient,
    sql: &str,
) -> Result<(QueryClass, Vec<RecordBatch>), JourneyError> {
    let mut stream = wyrd_client::Bifrost::query_only(client)
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql: sql.to_owned(),
            deadline_ms: Some(30_000),
            row_limit: None,
            profile: false,
        })
        .await?;
    let mut batches = Vec::new();
    while let Some(batch) = stream.next_batch().await? {
        if batch.num_rows() > 0 {
            batches.push(batch);
        }
    }
    let terminal = stream.terminal().ok_or("query terminal missing")?;
    Ok((terminal.query_class, batches))
}

/// Extracts `(cnt, total, avg, min, max)` from a single-row scalar aggregate
/// result, asserting exact Arrow types (`Int64`, `Int64`, `Float64`, `Int64`,
/// `Int64`).
///
/// # Errors
///
/// Returns a descriptive error when row counts or column types do not match.
fn extract_scalar_agg_tuple(
    batches: &[RecordBatch],
    col_offset: usize,
) -> Result<(i64, i64, f64, i64, i64), JourneyError> {
    let [batch] = batches else {
        return Err(format!("expected 1 non-empty batch, got {}", batches.len()).into());
    };
    if batch.num_rows() != 1 {
        return Err(format!("expected 1 aggregate row, got {}", batch.num_rows()).into());
    }
    let cnt = batch
        .column(col_offset)
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or("COUNT(val) must be Int64")?
        .value(0);
    let total = batch
        .column(col_offset + 1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or("SUM(val) must be Int64")?
        .value(0);
    let avg = batch
        .column(col_offset + 2)
        .as_any()
        .downcast_ref::<Float64Array>()
        .ok_or("AVG(val) must be Float64")?
        .value(0);
    let min_v = batch
        .column(col_offset + 3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or("MIN(val) must be Int64")?
        .value(0);
    let max_v = batch
        .column(col_offset + 4)
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or("MAX(val) must be Int64")?
        .value(0);
    Ok((cnt, total, avg, min_v, max_v))
}

/// Tier-1 Acceptance 3.2 journey: cold, warm, and rebound prepared scalar SQL.
///
/// Loads non-null values `2` and `6` plus one `NULL`, asserts exact typed
/// `(2, 8, 4.0, 2, 6)` cold and warm, publishes a new eligible source
/// containing `10`, waits for the cut to become authoritative, repeats
/// identical SQL, asserts `(3, 18, 6.0, 2, 10)`, and asserts
/// `prepared_tiles_consumed > 0` with `generic_decode_spans == 0` on every
/// settled `QueryProfile`.
///
/// # Panics
///
/// Panics if any SQL result, type, cut rebind, or work-diagnostic assertion
/// fails.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn prepared_scalar_cold_warm_rebound_and_follower() {
    prove_cold_warm_rebound()
        .await
        .expect("prepared scalar cold/warm/rebound journey holds");
}

/// Drives [`prepared_scalar_cold_warm_rebound_and_follower`].
///
/// # Errors
///
/// Returns cluster, ingest, compaction, SDK, or telemetry errors.
async fn prove_cold_warm_rebound() -> Result<(), JourneyError> {
    let _work_diag = bifrost_oracle::oracle::enable_work_diagnostics_for_test().await;
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
    )
    .await?;
    let server = cluster.server(0).ok_or("missing mixed server")?;
    let tenant = cluster.data_tenant_id();
    let table = unique_table("prepared_scalar_rebind");
    let fqn = format!("bifrost.bifrost.{table}");
    register_scalar_table(server, tenant, &table).await?;
    let rw = writer(server, "prepared-scalar-rebind-writer").await?;

    // Initial eligible source: values 2, 6, and NULL.
    rw.write(
        &fqn,
        &scalar_schema(),
        vec![
            scalar_row(1, Some(2)),
            scalar_row(2, Some(6)),
            scalar_row(3, None),
        ],
    )
    .await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 1).await?;
    cluster.refresh_oracle_snapshots().await?;

    let sql = format!(
        "SELECT COUNT(val) AS cnt, SUM(val) AS total, AVG(val) AS avg_val, \
         MIN(val) AS min_val, MAX(val) AS max_val FROM {fqn} WHERE id >= 0"
    );
    let telemetry = cluster.telemetry();

    // 1. Cold execution.
    let cold_cp = telemetry.checkpoint()?;
    let (_class, cold_batches) = run_scalar_query(rw.client(), &sql).await?;
    let (cnt, total, avg, min_v, max_v) = extract_scalar_agg_tuple(&cold_batches, 0)?;
    assert_eq!((cnt, total, min_v, max_v), (2, 8, 2, 6));
    assert!((avg - 4.0).abs() < 1e-9, "cold avg={avg} expected 4.0");

    wait_for_spans(telemetry, &cold_cp, &["bifrost.oracle.stream"]).await?;
    let cold_delta = telemetry.delta_since(&cold_cp)?;
    assert_eq!(
        metric_value(
            &cold_delta,
            "oracle_query_profiles_total",
            BifrostMetricKind::Counter,
            &[],
        ),
        1.0,
        "cold query must emit one QueryProfile"
    );
    let cold_prepared = profile_count_metric(&cold_delta, PREPARED_TILES_CONSUMED_METRIC);
    let cold_generic = profile_count_metric(&cold_delta, GENERIC_DECODE_SPANS_METRIC);
    assert!(
        cold_prepared > 0.0,
        "cold prepared scalar query must report {PREPARED_TILES_CONSUMED_METRIC} > 0 ({WORK_DIAGNOSTICS_ENV}=1), got {cold_prepared}"
    );
    assert_eq!(
        cold_generic, 0.0,
        "cold fully eligible query must report {GENERIC_DECODE_SPANS_METRIC} == 0, got {cold_generic}"
    );

    // 2. Warm repeat with identical SQL.
    let warm_cp = telemetry.checkpoint()?;
    let (_class, warm_batches) = run_scalar_query(rw.client(), &sql).await?;
    let (cnt, total, avg, min_v, max_v) = extract_scalar_agg_tuple(&warm_batches, 0)?;
    assert_eq!((cnt, total, min_v, max_v), (2, 8, 2, 6));
    assert!((avg - 4.0).abs() < 1e-9, "warm avg={avg} expected 4.0");

    wait_for_spans(telemetry, &warm_cp, &["bifrost.oracle.stream"]).await?;
    let warm_delta = telemetry.delta_since(&warm_cp)?;
    let warm_prepared = profile_count_metric(&warm_delta, PREPARED_TILES_CONSUMED_METRIC);
    let warm_generic = profile_count_metric(&warm_delta, GENERIC_DECODE_SPANS_METRIC);
    assert!(
        warm_prepared > 0.0,
        "warm prepared scalar query must report {PREPARED_TILES_CONSUMED_METRIC} > 0, got {warm_prepared}"
    );
    assert_eq!(
        warm_generic, 0.0,
        "warm fully eligible query must report {GENERIC_DECODE_SPANS_METRIC} == 0, got {warm_generic}"
    );

    // 3. Publish a new eligible source containing 10, wait for authoritative cut,
    //    and repeat identical SQL to prove cached template rebinding.
    rw.write(&fqn, &scalar_schema(), vec![scalar_row(4, Some(10))])
        .await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 2).await?;
    cluster.refresh_oracle_snapshots().await?;

    let rebound_cp = telemetry.checkpoint()?;
    let (_class, rebound_batches) = run_scalar_query(rw.client(), &sql).await?;
    let (cnt, total, avg, min_v, max_v) = extract_scalar_agg_tuple(&rebound_batches, 0)?;
    assert_eq!(
        (cnt, total, min_v, max_v),
        (3, 18, 2, 10),
        "rebound template must include newly published source"
    );
    assert!((avg - 6.0).abs() < 1e-9, "rebound avg={avg} expected 6.0");

    wait_for_spans(telemetry, &rebound_cp, &["bifrost.oracle.stream"]).await?;
    let rebound_delta = telemetry.delta_since(&rebound_cp)?;
    let rebound_prepared = profile_count_metric(&rebound_delta, PREPARED_TILES_CONSUMED_METRIC);
    let rebound_generic = profile_count_metric(&rebound_delta, GENERIC_DECODE_SPANS_METRIC);
    assert!(
        rebound_prepared > 0.0,
        "rebound prepared scalar query must report {PREPARED_TILES_CONSUMED_METRIC} > 0, got {rebound_prepared}"
    );
    assert_eq!(
        rebound_generic, 0.0,
        "rebound fully eligible query must report {GENERIC_DECODE_SPANS_METRIC} == 0, got {rebound_generic}"
    );

    cluster.shutdown().await?;
    Ok(())
}

/// Tier-1 Acceptance 3.2 & REQ-011 PeerCluster journey:
///
/// Uses a 4-pod `PeerCluster` (coordinator + 2 followers + ingest) with two
/// persisted objects so remote Oracle workers execute the partial scalar
/// aggregate stage on real prepared persisted input. Asserts exact SQL result,
/// real remote follower activation (`RemoteWork`), and that the remote workers'
/// nonzero `prepared_tiles_consumed` contribution reaches the leader's settled
/// `QueryProfile` exactly once.
///
/// # Panics
///
/// Panics if remote execution does not activate, SQL output disagrees, or the
/// leader's settled `QueryProfile` drops or double-counts remote prepared tiles.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn prepared_scalar_peer_cluster_remote_worker_reads_prepared_and_folds_once() {
    prove_peer_cluster_remote_fold_once()
        .await
        .expect("prepared scalar PeerCluster remote fold-once journey holds");
}

/// Drives [`prepared_scalar_peer_cluster_remote_worker_reads_prepared_and_folds_once`].
///
/// # Errors
///
/// Returns cluster, ingest, SDK, remote-work, or telemetry errors.
async fn prove_peer_cluster_remote_fold_once() -> Result<(), JourneyError> {
    let _work_diag = bifrost_oracle::oracle::enable_work_diagnostics_for_test().await;
    let cluster = PeerCluster::start(&[
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostIngest,
    ])
    .await?;
    let api_key = cluster
        .provision_public_api_key("prepared-scalar-peer-caller")
        .await?;
    let table = unique_table("prepared_scalar_peer");
    let fqn = format!("bifrost.bifrost.{table}");
    let ingest = cluster.server(PEER_SCRIBE)?;
    register_scalar_table(ingest, cluster.tenant(), &table).await?;
    let rw = writer_for_tenant(ingest, cluster.tenant(), "prepared-scalar-peer-writer").await?;

    // Write two separate flushed objects so the scan distributes across remote
    // Oracle followers (each object holds <=1,024 rows -> 1 prepared tile each).
    rw.write(
        &fqn,
        &scalar_schema(),
        vec![
            scalar_row(1, Some(2)),
            scalar_row(2, Some(6)),
            scalar_row(3, None),
        ],
    )
    .await?;
    ingest.flush_bifrost().await?;

    rw.write(
        &fqn,
        &scalar_schema(),
        vec![
            scalar_row(4, Some(10)),
            scalar_row(5, Some(14)),
            scalar_row(6, None),
        ],
    )
    .await?;
    ingest.flush_bifrost().await?;

    for index in [
        COORDINATOR,
        PEER_FOLLOWERS[0],
        PEER_FOLLOWERS[1],
        PEER_SCRIBE,
    ] {
        cluster.refresh_snapshot(index).await?;
    }

    let remote_before = RemoteWork::observe(&cluster)?;
    let telemetry = cluster.telemetry();
    let cp = telemetry.checkpoint()?;

    let client = public_client(cluster.server(COORDINATOR)?, &api_key)?;
    let sql = format!(
        "SELECT COUNT(val) AS cnt, SUM(val) AS total, AVG(val) AS avg_val, \
         MIN(val) AS min_val, MAX(val) AS max_val FROM {fqn} WHERE id >= 0"
    );
    let (class, batches) = run_scalar_query(&client, &sql).await?;
    assert_eq!(
        class,
        QueryClass::Analytical,
        "two-object scalar aggregate in PeerCluster must distribute as Analytical"
    );
    let (cnt, total, avg, min_v, max_v) = extract_scalar_agg_tuple(&batches, 0)?;
    assert_eq!((cnt, total, min_v, max_v), (4, 32, 2, 14));
    assert!((avg - 8.0).abs() < 1e-9, "peer avg={avg} expected 8.0");

    remote_before.expect_advanced(&cluster, "prepared scalar peer cluster")?;

    wait_for_spans(
        telemetry,
        &cp,
        &["bifrost.gate.query.stream", "bifrost.oracle.stream"],
    )
    .await?;
    let delta = telemetry.delta_since(&cp)?;
    assert_eq!(
        metric_value(
            &delta,
            "oracle_query_profiles_total",
            BifrostMetricKind::Counter,
            &[],
        ),
        1.0,
        "distributed query must emit one settled leader QueryProfile"
    );

    // Assert the remote workers' contribution specifically on the leader pod's
    // single settled `bifrost.oracle.stream` trace record (matched to the
    // leader's `bifrost.gate.query.stream` `trace_id`), rather than relying on
    // a process-wide metric sum across all pods.
    let gate_streams: Vec<_> = delta
        .spans
        .iter()
        .filter(|span| span.name == "bifrost.gate.query.stream")
        .collect();
    let [gate_stream] = gate_streams.as_slice() else {
        return Err(format!(
            "expected one leader bifrost.gate.query.stream span, saw {gate_streams:?}"
        )
        .into());
    };
    let oracle_streams: Vec<_> = delta
        .spans
        .iter()
        .filter(|span| span.name == "bifrost.oracle.stream")
        .collect();
    let [oracle_stream] = oracle_streams.as_slice() else {
        return Err(format!(
            "expected one leader bifrost.oracle.stream span, saw {oracle_streams:?}"
        )
        .into());
    };
    assert_eq!(
        oracle_stream.trace_id, gate_stream.trace_id,
        "leader bifrost.oracle.stream span must share trace_id with the leader gate stream"
    );
    let leader_prepared_tiles = oracle_stream
        .attributes
        .get(PREPARED_TILES_CONSUMED_METRIC)
        .and_then(|value| value.parse::<u64>().ok());
    let leader_generic_spans = oracle_stream
        .attributes
        .get(GENERIC_DECODE_SPANS_METRIC)
        .and_then(|value| value.parse::<u64>().ok());
    assert_eq!(
        leader_prepared_tiles,
        Some(2),
        "two single-tile remote objects must fold into the leader's settled bifrost.oracle.stream \
         record with {PREPARED_TILES_CONSUMED_METRIC} == 2, got {leader_prepared_tiles:?} \
         (attrs={:?})",
        oracle_stream.attributes
    );
    assert_eq!(
        leader_generic_spans,
        Some(0),
        "fully eligible remote scalar aggregate must record {GENERIC_DECODE_SPANS_METRIC} == 0 \
         on the leader's settled bifrost.oracle.stream record, got {leader_generic_spans:?} \
         (attrs={:?})",
        oracle_stream.attributes
    );
    // Also verify the process-wide profile counter matches 2.0 (proving workers
    // did not emit a duplicate profile counter outside the leader's fold).
    let prepared_tiles = profile_count_metric(&delta, PREPARED_TILES_CONSUMED_METRIC);
    let generic_spans = profile_count_metric(&delta, GENERIC_DECODE_SPANS_METRIC);
    assert_eq!(
        prepared_tiles, 2.0,
        "two single-tile remote objects must emit {PREPARED_TILES_CONSUMED_METRIC} == 2.0 \
         exactly once without worker double-counting, got {prepared_tiles}"
    );
    assert_eq!(
        generic_spans, 0.0,
        "fully eligible remote scalar aggregate must report {GENERIC_DECODE_SPANS_METRIC} == 0, got {generic_spans}"
    );

    cluster.shutdown().await?;
    Ok(())
}

/// Tier-1 Acceptance 3.2 cancellation journey:
///
/// Runs a two-branch `UNION ALL` of prepared scalar aggregates (`t1` cached in
/// `ImmutableFileCache`, `t2` stalled on its object-store data read). Consumes
/// `t1`'s known first batch while `t2` is stalled in flight so prepared
/// execution is synchronously active on the stalled execution itself, verifies
/// retained active ownership and governed memory charge (`active_queries >= 1`
/// and `reserved_memory_bytes > 0`) during the stall, cancels via the
/// production `query.cancel` owner, asserts the stable cancelled error terminal
/// and clean EOF, verifies full settlement (`active_queries == 0` and
/// `reserved_memory_bytes == 0`), and asserts prepared activation
/// (`prepared_tiles_consumed > 0` and `generic_decode_spans == 0`) on the
/// cancelled execution's own settled `QueryProfile` without running a second
/// query.
///
/// # Panics
///
/// Panics if the read does not stall in flight, retained ownership/charge is
/// absent while stalled, cancellation does not produce the stable terminal,
/// resources fail to settle, or prepared activation is absent on the cancelled
/// execution itself.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn prepared_scalar_in_flight_cancellation_retains_charge_and_settles() {
    prove_in_flight_cancellation()
        .await
        .expect("prepared scalar in-flight cancellation journey holds");
}

/// Drives [`prepared_scalar_in_flight_cancellation_retains_charge_and_settles`].
///
/// # Errors
///
/// Returns cluster, ingest, compaction, SDK, cancellation, or telemetry errors.
async fn prove_in_flight_cancellation() -> Result<(), JourneyError> {
    let _work_diag = bifrost_oracle::oracle::enable_work_diagnostics_for_test().await;
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
    )
    .await?;
    let server = cluster.server(0).ok_or("missing mixed server")?;
    let tenant = cluster.data_tenant_id();
    let t1 = unique_table("prepared_scalar_cancel_a");
    let t2 = unique_table("prepared_scalar_cancel_b");
    let fqn1 = format!("bifrost.bifrost.{t1}");
    let fqn2 = format!("bifrost.bifrost.{t2}");
    register_scalar_table(server, tenant, &t1).await?;
    register_scalar_table(server, tenant, &t2).await?;
    let rw = writer(server, "prepared-scalar-cancel-writer").await?;

    // t1: small known fixture (values 2, 6, NULL) -> (2, 8, 4.0, 2, 6).
    rw.write(
        &fqn1,
        &scalar_schema(),
        vec![
            scalar_row(1, Some(2)),
            scalar_row(2, Some(6)),
            scalar_row(3, None),
        ],
    )
    .await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &t1, 1).await?;

    // t2: > 64 KiB file so `val` requires a data range read after footer cache.
    let t2_rows: Vec<Vec<u8>> = (0..512_i64)
        .map(|id| scalar_row(id, if id % 10 == 0 { None } else { Some(id * 2) }))
        .collect();
    rw.write(&fqn2, &scalar_schema(), t2_rows).await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &t2, 1).await?;
    cluster.refresh_oracle_snapshots().await?;

    // Warm `t2`'s footer so planning succeeds without storage I/O, clear the
    // data cache so `t2.val` must read from object storage, then warm `t1`
    // completely so `t1` emits its prepared scalar batch from cache while `t2`
    // stalls in flight on the same execution.
    let _ = run_scalar_query(rw.client(), &format!("SELECT id FROM {fqn2}")).await?;
    server
        .state()
        .bifrost_storage()
        .ok_or("missing bifrost storage")?
        .clear_data_cache_for_test();
    let _ = run_scalar_query(
        rw.client(),
        &format!(
            "SELECT COUNT(val), SUM(val), AVG(val), MIN(val), MAX(val) FROM {fqn1} WHERE id >= 0"
        ),
    )
    .await?;

    let telemetry = cluster.telemetry();
    let cp = telemetry.checkpoint()?;
    let barrier = server.object_reads_for_test().arm_stall();

    let sql = format!(
        "SELECT 1 AS branch, COUNT(val) AS cnt, SUM(val) AS total, AVG(val) AS avg_val, \
         MIN(val) AS min_val, MAX(val) AS max_val FROM {fqn1} WHERE id >= 0 \
         UNION ALL \
         SELECT 2 AS branch, COUNT(val) AS cnt, SUM(val) AS total, AVG(val) AS avg_val, \
         MIN(val) AS min_val, MAX(val) AS max_val FROM {fqn2} WHERE id >= 0"
    );
    let mut stream = wyrd_client::Bifrost::query_only(rw.client())
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql,
            deadline_ms: Some(30_000),
            row_limit: None,
            profile: false,
        })
        .await?;

    // Wait for `t2`'s data read to pause in flight AND consume `t1`'s first
    // batch so prepared execution is synchronously active on this execution
    // before cancellation.
    let (stall_res, first_batch_res) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(30), barrier.wait_until_reached()),
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match stream.next_batch().await? {
                    Some(batch) if batch.num_rows() == 0 => {}
                    other => return Ok::<_, wyrd_client::bifrost::BifrostClientError>(other),
                }
            }
        }),
    );
    stall_res.map_err(|_| "scalar query never reached its in-flight data read")?;
    let first_batch = first_batch_res
        .map_err(|_| "client timed out waiting for t1 first batch before cancel")??
        .ok_or("stream ended before producing t1 first batch")?;
    let branch = first_batch
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or("branch must be Int64")?
        .value(0);
    assert_eq!(branch, 1, "first batch must come from cached branch 1");
    let (cnt, total, avg, min_v, max_v) =
        extract_scalar_agg_tuple(std::slice::from_ref(&first_batch), 1)?;
    assert_eq!((cnt, total, min_v, max_v), (2, 8, 2, 6));
    assert!((avg - 4.0).abs() < 1e-9, "branch 1 avg={avg} expected 4.0");

    // Locate the running query via the production running-query list.
    let query = wyrd_client::Bifrost::query_only(rw.client());
    let held = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let running = query.running().await?;
            if let [held] = running.as_slice() {
                return Ok::<_, JourneyError>(held.clone());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| "expected the stalled scalar query to be listed as running")??;

    // While stalled in flight, observe retained active query ownership AND
    // governed memory charge on this stalled execution itself.
    let engine = server
        .state()
        .bifrost_query()
        .ok_or("missing Oracle engine")?
        .engine();
    let live_inspection = engine.runtime_inspection();
    assert!(
        live_inspection.active_queries >= 1,
        "in-flight query must retain active_queries >= 1, got {live_inspection:?}"
    );
    assert!(
        live_inspection.reserved_memory_bytes > 0,
        "in-flight prepared scalar query must retain governed reserved_memory_bytes > 0 while stalled, got {live_inspection:?}"
    );

    // Cancel via production owner and release the stalled read.
    query.cancel(&held.request_id).await?;
    barrier.release();

    // Drain the cancelled stream to completion: assert the stable cancelled
    // error code and clean EOF with no extra rows or second terminal.
    let mut extra_rows = 0_usize;
    let mut error_codes = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match stream.next_batch().await {
                Ok(Some(batch)) => extra_rows += batch.num_rows(),
                Ok(None) => break,
                Err(err) => error_codes.push(sdk_code(&err).to_owned()),
            }
        }
    })
    .await
    .map_err(|_| "cancelled scalar query must terminate, not hang")?;
    assert_eq!(
        extra_rows, 0,
        "cancelled query must not emit rows after cancellation"
    );
    assert_eq!(
        error_codes,
        vec![QUERY_EXECUTION_FAILED_CODE.to_owned()],
        "cancelled query must end with exactly one stable cancelled error terminal ({QUERY_EXECUTION_FAILED_CODE}) and then drain to None"
    );

    // Settlement must release all active queries and governed memory.
    wait_inspection(server, |inspection| {
        inspection.active_queries == 0 && inspection.reserved_memory_bytes == 0
    })
    .await?;
    let running = query.running().await?;
    assert!(
        running.is_empty(),
        "settled cancelled query must leave running list empty, saw {running:?}"
    );

    // Assert prepared scalar activation directly on the cancelled execution's
    // own settled QueryProfile (never a separate successful execution).
    wait_for_spans(telemetry, &cp, &["bifrost.oracle.stream"]).await?;
    let delta = telemetry.delta_since(&cp)?;
    assert_eq!(
        metric_value(
            &delta,
            "oracle_query_profiles_total",
            BifrostMetricKind::Counter,
            &[],
        ),
        1.0,
        "cancelled execution must emit one settled QueryProfile"
    );
    let prepared_tiles = profile_count_metric(&delta, PREPARED_TILES_CONSUMED_METRIC);
    let generic_spans = profile_count_metric(&delta, GENERIC_DECODE_SPANS_METRIC);
    assert!(
        prepared_tiles > 0.0,
        "cancelled execution itself must have activated the prepared scalar path ({PREPARED_TILES_CONSUMED_METRIC} > 0, got {prepared_tiles})"
    );
    assert_eq!(
        generic_spans, 0.0,
        "cancelled eligible execution must report {GENERIC_DECODE_SPANS_METRIC} == 0, got {generic_spans}"
    );

    cluster.shutdown().await?;
    Ok(())
}

/// Tier-1 Acceptance 3.2 post-output streaming failure journey:
///
/// Runs a two-branch `UNION ALL` of prepared scalar aggregates over two
/// tables (`t1` cached, `t2` stalled on its data read). Consumes the known
/// first batch produced by `t1` on the replacement path, then deletes `t2`'s
/// persisted object via `storage_objects().delete` and releases the stall.
/// Asserts:
/// - the client observed the exact first batch,
/// - the client receives the existing typed error terminal exactly once with
///   no subsequent or duplicate rows,
/// - execution did not restart on the ordinary path (`oracle_query_profiles_total == 1`
///   and `generic_decode_spans == 0`), and
/// - the replacement path produced the first batch on that execution
///   (`prepared_tiles_consumed > 0`).
///
/// # Panics
///
/// Panics if the failure occurs before the first batch, if duplicate/extra rows
/// arrive, if execution restarts, or if replacement activation is missing.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn prepared_scalar_post_output_streaming_failure_is_terminal_without_restart() {
    prove_post_output_streaming_failure()
        .await
        .expect("prepared scalar post-output streaming failure journey holds");
}

/// Drives [`prepared_scalar_post_output_streaming_failure_is_terminal_without_restart`].
///
/// # Errors
///
/// Returns cluster, ingest, compaction, Postgres, storage, SDK, or telemetry
/// errors.
async fn prove_post_output_streaming_failure() -> Result<(), JourneyError> {
    let _work_diag = bifrost_oracle::oracle::enable_work_diagnostics_for_test().await;
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
    )
    .await?;
    let server = cluster.server(0).ok_or("missing mixed server")?;
    let tenant = cluster.data_tenant_id();
    let t1 = unique_table("prepared_scalar_stream_a");
    let t2 = unique_table("prepared_scalar_stream_b");
    let fqn1 = format!("bifrost.bifrost.{t1}");
    let fqn2 = format!("bifrost.bifrost.{t2}");
    register_scalar_table(server, tenant, &t1).await?;
    register_scalar_table(server, tenant, &t2).await?;
    let rw = writer(server, "prepared-scalar-stream-writer").await?;

    // t1: small known fixture (values 2, 6, NULL) -> (2, 8, 4.0, 2, 6).
    rw.write(
        &fqn1,
        &scalar_schema(),
        vec![
            scalar_row(1, Some(2)),
            scalar_row(2, Some(6)),
            scalar_row(3, None),
        ],
    )
    .await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &t1, 1).await?;

    // t2: > 64 KiB file so `val` requires a data range read after footer cache.
    let t2_rows: Vec<Vec<u8>> = (0..512_i64)
        .map(|id| scalar_row(id, if id % 10 == 0 { None } else { Some(id + 100) }))
        .collect();
    rw.write(&fqn2, &scalar_schema(), t2_rows).await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &t2, 1).await?;
    cluster.refresh_oracle_snapshots().await?;

    // Warm `t2`'s footer so planning succeeds without storage I/O, clear the
    // data cache so `t2.val` must read from object storage, then warm `t1`
    // completely so `t1` emits its first batch from cache with zero storage I/O.
    let _ = run_scalar_query(rw.client(), &format!("SELECT id FROM {fqn2}")).await?;
    server
        .state()
        .bifrost_storage()
        .ok_or("missing bifrost storage")?
        .clear_data_cache_for_test();
    let _ = run_scalar_query(
        rw.client(),
        &format!(
            "SELECT COUNT(val), SUM(val), AVG(val), MIN(val), MAX(val) FROM {fqn1} WHERE id >= 0"
        ),
    )
    .await?;

    // Look up `t2`'s persisted object path(s) from Postgres before arming stall.
    let mut conn = cluster.pg_fixture().tenant_conn_for(tenant).await?;
    let t2_paths: Vec<String> = sqlx::query_scalar(
        "SELECT file_path FROM vala.file_list WHERE data_tenant_id = $1 AND table_name = $2",
    )
    .bind(tenant.as_uuid())
    .bind(&t2)
    .fetch_all(&mut **conn.transaction())
    .await?;
    conn.commit().await?;
    assert!(
        !t2_paths.is_empty(),
        "t2 must have at least one persisted file_list object"
    );

    let telemetry = cluster.telemetry();
    let cp = telemetry.checkpoint()?;
    let stall = server.object_reads_for_test().arm_stall();

    let sql = format!(
        "SELECT 1 AS branch, COUNT(val) AS cnt, SUM(val) AS total, AVG(val) AS avg_val, \
         MIN(val) AS min_val, MAX(val) AS max_val FROM {fqn1} WHERE id >= 0 \
         UNION ALL \
         SELECT 2 AS branch, COUNT(val) AS cnt, SUM(val) AS total, AVG(val) AS avg_val, \
         MIN(val) AS min_val, MAX(val) AS max_val FROM {fqn2} WHERE id >= 0"
    );
    let mut stream = wyrd_client::Bifrost::query_only(rw.client())
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql,
            deadline_ms: Some(30_000),
            row_limit: None,
            profile: false,
        })
        .await?;

    // Wait for `t2`'s ranged read to pause before storage I/O AND consume `t1`'s
    // known first batch from the stream.
    let (stall_res, first_batch_res) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(30), stall.wait_until_reached()),
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match stream.next_batch().await? {
                    Some(batch) if batch.num_rows() == 0 => {}
                    other => return Ok::<_, wyrd_client::bifrost::BifrostClientError>(other),
                }
            }
        }),
    );
    stall_res.map_err(|_| "t2 read never reached the object-store stall")?;
    let first_batch = first_batch_res
        .map_err(|_| "client timed out waiting for t1 first batch")??
        .ok_or("stream ended before producing the first batch")?;

    // Verify client saw `t1`'s exact known first batch before any failure.
    let branch = first_batch
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or("branch must be Int64")?
        .value(0);
    assert_eq!(branch, 1, "first batch must come from cached branch 1");
    let (cnt, total, avg, min_v, max_v) =
        extract_scalar_agg_tuple(std::slice::from_ref(&first_batch), 1)?;
    assert_eq!((cnt, total, min_v, max_v), (2, 8, 2, 6));
    assert!(
        (avg - 4.0).abs() < 1e-9,
        "first batch avg={avg} expected 4.0"
    );

    // Delete `t2`'s persisted object(s) and release the stall to trigger a
    // post-output read failure on the later input.
    for path in &t2_paths {
        cluster
            .storage_objects()
            .delete(&object_store::path::Path::from(path.as_str()))
            .await?;
    }
    stall.release();

    // Drain the stream to completion: assert the exact typed stale/missing-object
    // error code (BifrostError::QueryExecutionFailed) and continue polling after
    // the error until Ok(None) to prove no duplicate/subsequent rows or second
    // terminal follow.
    let mut extra_rows = 0_usize;
    let mut error_codes = Vec::new();
    loop {
        match stream.next_batch().await {
            Ok(Some(batch)) => {
                extra_rows += batch.num_rows();
            }
            Ok(None) => break,
            Err(err) => {
                error_codes.push(sdk_code(&err).to_owned());
            }
        }
    }
    assert_eq!(
        extra_rows, 0,
        "post-output failure must not emit subsequent or duplicate rows"
    );
    assert_eq!(
        error_codes,
        vec![QUERY_EXECUTION_FAILED_CODE.to_owned()],
        "post-output failure must surface exactly one typed error terminal ({QUERY_EXECUTION_FAILED_CODE}) and then drain to None"
    );
    let terminal = stream
        .terminal()
        .ok_or("failed stream must retain its terminal metadata")?;
    assert_eq!(
        terminal.outcome,
        QueryTerminalOutcome::Failed,
        "post-output failure terminal must have Failed outcome"
    );
    assert!(
        !terminal.warnings.contains(&QueryWarning::StaleCutReplanned),
        "post-output failure must not carry a StaleCutReplanned warning, got {:?}",
        terminal.warnings
    );

    // Wait for settlement and verify: one execution (no restart), replacement
    // path activated for the first batch, and zero generic fallback.
    wait_for_spans(telemetry, &cp, &["bifrost.oracle.stream"]).await?;
    let delta = telemetry.delta_since(&cp)?;
    assert_eq!(
        metric_value(
            &delta,
            "oracle_query_profiles_total",
            BifrostMetricKind::Counter,
            &[],
        ),
        1.0,
        "post-output failure must not restart execution (expected 1 QueryProfile)"
    );
    let prepared_tiles = profile_count_metric(&delta, PREPARED_TILES_CONSUMED_METRIC);
    let generic_spans = profile_count_metric(&delta, GENERIC_DECODE_SPANS_METRIC);
    assert!(
        prepared_tiles > 0.0,
        "replacement path must have produced the first batch on this execution ({PREPARED_TILES_CONSUMED_METRIC} > 0, got {prepared_tiles})"
    );
    assert_eq!(
        generic_spans, 0.0,
        "post-output failure must not fall back or restart on the ordinary path ({GENERIC_DECODE_SPANS_METRIC} == 0, got {generic_spans})"
    );

    cluster.shutdown().await?;
    Ok(())
}

/// Tier-1 Acceptance 3.2 deadline-expiry journey:
///
/// Runs a two-branch `UNION ALL` of prepared scalar aggregates (`t1` cached in
/// `ImmutableFileCache`, `t2` stalled on its object-store data read) under a
/// tight query deadline. Consumes `t1`'s known first batch while `t2` is
/// stalled in flight so prepared execution is synchronously active on the
/// timed-out execution itself, holds the stall until the query deadline
/// expires, asserts the stable deadline-exceeded error terminal
/// (`WYRD_VALA_504_QUERY_TIMEOUT`) and clean EOF, verifies full settlement
/// (`active_queries == 0` and `reserved_memory_bytes == 0`), asserts prepared
/// scalar activation (`prepared_tiles_consumed > 0` and
/// `generic_decode_spans == 0`) on the timed-out execution's own settled
/// `QueryProfile`, and verifies a subsequent normal prepared scalar query
/// succeeds with exact results and prepared activation.
///
/// # Panics
///
/// Panics if the stalled read does not expire at its deadline, if resources
/// fail to settle, if prepared activation is absent, or if the subsequent
/// normal query fails.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn prepared_scalar_deadline_expiry_settles_and_subsequent_query_succeeds() {
    prove_deadline_expiry()
        .await
        .expect("prepared scalar deadline-expiry journey holds");
}

/// Drives [`prepared_scalar_deadline_expiry_settles_and_subsequent_query_succeeds`].
///
/// # Errors
///
/// Returns cluster, ingest, compaction, SDK, deadline, or telemetry errors.
async fn prove_deadline_expiry() -> Result<(), JourneyError> {
    let _work_diag = bifrost_oracle::oracle::enable_work_diagnostics_for_test().await;
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
    )
    .await?;
    let server = cluster.server(0).ok_or("missing mixed server")?;
    let tenant = cluster.data_tenant_id();
    let t1 = unique_table("prepared_scalar_deadline_a");
    let t2 = unique_table("prepared_scalar_deadline_b");
    let fqn1 = format!("bifrost.bifrost.{t1}");
    let fqn2 = format!("bifrost.bifrost.{t2}");
    register_scalar_table(server, tenant, &t1).await?;
    register_scalar_table(server, tenant, &t2).await?;
    let rw = writer(server, "prepared-scalar-deadline-writer").await?;

    // t1: small known fixture (values 2, 6, NULL) -> (2, 8, 4.0, 2, 6).
    rw.write(
        &fqn1,
        &scalar_schema(),
        vec![
            scalar_row(1, Some(2)),
            scalar_row(2, Some(6)),
            scalar_row(3, None),
        ],
    )
    .await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &t1, 1).await?;

    // t2: > 64 KiB file so `val` requires a data range read after footer cache.
    let t2_rows: Vec<Vec<u8>> = (0..512_i64)
        .map(|id| scalar_row(id, if id % 10 == 0 { None } else { Some(id * 2) }))
        .collect();
    rw.write(&fqn2, &scalar_schema(), t2_rows).await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &t2, 1).await?;
    cluster.refresh_oracle_snapshots().await?;

    // Warm `t2`'s footer so planning completes before the stall, clear the data
    // cache so `t2.val` hits object storage, then warm `t1` completely so `t1`
    // produces its prepared scalar batch before `t2` times out in flight.
    let _ = run_scalar_query(rw.client(), &format!("SELECT id FROM {fqn2}")).await?;
    server
        .state()
        .bifrost_storage()
        .ok_or("missing bifrost storage")?
        .clear_data_cache_for_test();
    let normal_sql = format!(
        "SELECT COUNT(val) AS cnt, SUM(val) AS total, AVG(val) AS avg_val, \
         MIN(val) AS min_val, MAX(val) AS max_val FROM {fqn1} WHERE id >= 0"
    );
    let _ = run_scalar_query(rw.client(), &normal_sql).await?;

    let telemetry = cluster.telemetry();
    let cp = telemetry.checkpoint()?;
    let stall = server.object_reads_for_test().arm_stall();

    let sql = format!(
        "SELECT 1 AS branch, COUNT(val) AS cnt, SUM(val) AS total, AVG(val) AS avg_val, \
         MIN(val) AS min_val, MAX(val) AS max_val FROM {fqn1} WHERE id >= 0 \
         UNION ALL \
         SELECT 2 AS branch, COUNT(val) AS cnt, SUM(val) AS total, AVG(val) AS avg_val, \
         MIN(val) AS min_val, MAX(val) AS max_val FROM {fqn2} WHERE id >= 0"
    );
    let mut stream = wyrd_client::Bifrost::query_only(rw.client())
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql,
            deadline_ms: Some(PREPARED_SCALAR_STALL_DEADLINE_MS),
            row_limit: None,
            profile: false,
        })
        .await?;

    // Wait for `t2`'s data read to pause AND consume `t1`'s first batch so
    // prepared execution is active on this execution before the deadline fires.
    let (stall_res, first_batch_res) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(30), stall.wait_until_reached()),
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match stream.next_batch().await? {
                    Some(batch) if batch.num_rows() == 0 => {}
                    other => return Ok::<_, wyrd_client::bifrost::BifrostClientError>(other),
                }
            }
        }),
    );
    stall_res.map_err(|_| "scalar query never reached its stalled object read")?;
    let first_batch = first_batch_res
        .map_err(|_| "client timed out waiting for t1 first batch before deadline")??
        .ok_or("stream ended before producing t1 first batch")?;
    let branch = first_batch
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or("branch must be Int64")?
        .value(0);
    assert_eq!(branch, 1, "first batch must come from cached branch 1");
    let (cnt, total, avg, min_v, max_v) =
        extract_scalar_agg_tuple(std::slice::from_ref(&first_batch), 1)?;
    assert_eq!((cnt, total, min_v, max_v), (2, 8, 2, 6));
    assert!((avg - 4.0).abs() < 1e-9, "branch 1 avg={avg} expected 4.0");

    // Hold the stall until the tight query deadline expires; only the deadline
    // can end the stream.
    let mut extra_rows = 0_usize;
    let mut error_codes = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match stream.next_batch().await {
                Ok(Some(batch)) => extra_rows += batch.num_rows(),
                Ok(None) => break,
                Err(err) => error_codes.push(sdk_code(&err).to_owned()),
            }
        }
    })
    .await
    .map_err(|_| "stalled scalar query must terminate at its deadline, not hang")?;
    stall.release();

    assert_eq!(
        extra_rows, 0,
        "deadline-expired query must not emit rows after timeout"
    );
    assert_eq!(
        error_codes,
        vec![QUERY_TIMEOUT_CODE.to_owned()],
        "deadline-expired query must end with exactly one stable timeout terminal ({QUERY_TIMEOUT_CODE}) and then drain to None"
    );
    let terminal = stream
        .terminal()
        .ok_or("deadline-expired stream must retain its terminal metadata")?;
    assert_eq!(
        terminal.outcome,
        QueryTerminalOutcome::Failed,
        "deadline-expired terminal must have Failed outcome"
    );

    // Settlement must release all active queries and governed memory.
    wait_inspection(server, |inspection| {
        inspection.active_queries == 0 && inspection.reserved_memory_bytes == 0
    })
    .await?;
    let running = wyrd_client::Bifrost::query_only(rw.client())
        .running()
        .await?;
    assert!(
        running.is_empty(),
        "settled deadline-expired query must leave running list empty, saw {running:?}"
    );

    // Assert prepared scalar activation directly on the timed-out execution's
    // own settled QueryProfile.
    wait_for_spans(telemetry, &cp, &["bifrost.oracle.stream"]).await?;
    let delta = telemetry.delta_since(&cp)?;
    assert_eq!(
        metric_value(
            &delta,
            "oracle_query_profiles_total",
            BifrostMetricKind::Counter,
            &[],
        ),
        1.0,
        "deadline-expired execution must emit one settled QueryProfile"
    );
    let prepared_tiles = profile_count_metric(&delta, PREPARED_TILES_CONSUMED_METRIC);
    let generic_spans = profile_count_metric(&delta, GENERIC_DECODE_SPANS_METRIC);
    assert!(
        prepared_tiles > 0.0,
        "deadline-expired execution itself must have activated prepared scalar ({PREPARED_TILES_CONSUMED_METRIC} > 0, got {prepared_tiles})"
    );
    assert_eq!(
        generic_spans, 0.0,
        "deadline-expired eligible execution must report {GENERIC_DECODE_SPANS_METRIC} == 0, got {generic_spans}"
    );

    // Subsequent normal prepared scalar query must succeed cleanly.
    let follow_cp = telemetry.checkpoint()?;
    let (_class, follow_batches) = run_scalar_query(rw.client(), &normal_sql).await?;
    let (cnt, total, avg, min_v, max_v) = extract_scalar_agg_tuple(&follow_batches, 0)?;
    assert_eq!((cnt, total, min_v, max_v), (2, 8, 2, 6));
    assert!((avg - 4.0).abs() < 1e-9, "follow-up avg={avg} expected 4.0");
    wait_for_spans(telemetry, &follow_cp, &["bifrost.oracle.stream"]).await?;
    let follow_delta = telemetry.delta_since(&follow_cp)?;
    assert!(
        profile_count_metric(&follow_delta, PREPARED_TILES_CONSUMED_METRIC) > 0.0,
        "subsequent prepared scalar query must report {PREPARED_TILES_CONSUMED_METRIC} > 0"
    );
    assert_eq!(
        profile_count_metric(&follow_delta, GENERIC_DECODE_SPANS_METRIC),
        0.0,
        "subsequent prepared scalar query must report {GENERIC_DECODE_SPANS_METRIC} == 0"
    );

    cluster.shutdown().await?;
    Ok(())
}

/// Tier-1 Acceptance 3.2 memory-pressure refusal journey:
///
/// Runs a prepared scalar aggregate on a compacted table, parks the admitted
/// query after its first batch frame via `park_next_query_after_rows`, and
/// exhausts the query's own admitted `MemoryPool` via `park.exhaust()`.
/// Asserts:
/// - the failed stream ends with the stable memory-exhausted terminal
///   (`WYRD_VALA_503_QUERY_RESOURCES_EXHAUSTED`, `QueryTerminalOutcome::Failed`),
/// - full resource settlement (`active_queries == 0` and
///   `reserved_memory_bytes == 0`) with healthy Oracle resource root,
/// - prepared scalar activation (`prepared_tiles_consumed > 0` and
///   `generic_decode_spans == 0`) directly on the refused execution's own
///   settled `QueryProfile`, and
/// - a subsequent normal prepared scalar query succeeds with exact results and
///   prepared activation.
///
/// # Panics
///
/// Panics if memory exhaustion does not surface the stable terminal, if
/// resources fail to settle, if prepared activation is absent, or if the
/// subsequent normal query fails.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn prepared_scalar_memory_pressure_refusal_settles_and_subsequent_query_succeeds() {
    prove_memory_pressure_refusal()
        .await
        .expect("prepared scalar memory-pressure refusal journey holds");
}

/// Drives [`prepared_scalar_memory_pressure_refusal_settles_and_subsequent_query_succeeds`].
///
/// # Errors
///
/// Returns cluster, ingest, compaction, SDK, memory-pressure, or telemetry
/// errors.
async fn prove_memory_pressure_refusal() -> Result<(), JourneyError> {
    let _work_diag = bifrost_oracle::oracle::enable_work_diagnostics_for_test().await;
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
    )
    .await?;
    let server = cluster.server(0).ok_or("missing mixed server")?;
    let tenant = cluster.data_tenant_id();
    let table = unique_table("prepared_scalar_oom");
    let fqn = format!("bifrost.bifrost.{table}");
    register_scalar_table(server, tenant, &table).await?;
    let rw = writer(server, "prepared-scalar-oom-writer").await?;

    rw.write(
        &fqn,
        &scalar_schema(),
        vec![
            scalar_row(1, Some(2)),
            scalar_row(2, Some(6)),
            scalar_row(3, None),
        ],
    )
    .await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 1).await?;
    cluster.refresh_oracle_snapshots().await?;

    let health = server
        .state()
        .bifrost_resources()
        .and_then(bifrost_oracle::resources::BifrostRoleResources::oracle)
        .ok_or("node hosts no Oracle")?
        .health();
    let sql = format!(
        "SELECT COUNT(val) AS cnt, SUM(val) AS total, AVG(val) AS avg_val, \
         MIN(val) AS min_val, MAX(val) AS max_val FROM {fqn} WHERE id >= 0"
    );
    let telemetry = cluster.telemetry();
    let cp = telemetry.checkpoint()?;

    // Park the prepared scalar query right after its first batch frame so
    // prepared execution is active on this execution, then refuse the next
    // allocation against the query's own admitted MemoryPool.
    let park = server.park_next_query_after_rows()?;
    let mut stream = wyrd_client::Bifrost::query_only(rw.client())
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql: sql.clone(),
            deadline_ms: Some(30_000),
            row_limit: None,
            profile: false,
        })
        .await?;

    tokio::time::timeout(Duration::from_secs(30), park.wait_entered())
        .await
        .map_err(|_| "prepared scalar query never reached post-batch memory park")?;

    let engine = server
        .state()
        .bifrost_query()
        .ok_or("missing Oracle engine")?
        .engine();
    let live_inspection = engine.runtime_inspection();
    assert!(
        live_inspection.active_queries >= 1,
        "parked prepared scalar query must retain active_queries >= 1, got {live_inspection:?}"
    );

    park.exhaust();

    let mut batches = Vec::new();
    let mut error_codes = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match stream.next_batch().await {
                Ok(Some(batch)) => {
                    if batch.num_rows() > 0 {
                        batches.push(batch);
                    }
                }
                Ok(None) => break,
                Err(err) => error_codes.push(sdk_code(&err).to_owned()),
            }
        }
    })
    .await
    .map_err(|_| "memory-exhausted scalar query must terminate, not hang")?;

    let (cnt, total, avg, min_v, max_v) = extract_scalar_agg_tuple(&batches, 0)?;
    assert_eq!((cnt, total, min_v, max_v), (2, 8, 2, 6));
    assert!((avg - 4.0).abs() < 1e-9, "pre-oom avg={avg} expected 4.0");
    assert_eq!(
        error_codes,
        vec![QUERY_RESOURCES_EXHAUSTED_CODE.to_owned()],
        "memory-exhausted scalar query must end with exactly one stable resource-exhausted terminal ({QUERY_RESOURCES_EXHAUSTED_CODE}) and then drain to None"
    );
    let terminal = stream
        .terminal()
        .ok_or("memory-exhausted stream must retain its terminal metadata")?;
    assert_eq!(
        terminal.outcome,
        QueryTerminalOutcome::Failed,
        "memory-exhausted terminal must have Failed outcome"
    );

    // Settlement must release all active queries and governed memory without
    // poisoning the Oracle resource root.
    wait_inspection(server, |inspection| {
        inspection.active_queries == 0 && inspection.reserved_memory_bytes == 0
    })
    .await?;
    let running = wyrd_client::Bifrost::query_only(rw.client())
        .running()
        .await?;
    assert!(
        running.is_empty(),
        "settled memory-exhausted query must leave running list empty, saw {running:?}"
    );
    assert!(
        health.reason().is_none(),
        "query-local memory exhaustion must not poison the Oracle root: {:?}",
        health.reason()
    );

    // Assert prepared scalar activation directly on the memory-refused
    // execution's own settled QueryProfile.
    wait_for_spans(telemetry, &cp, &["bifrost.oracle.stream"]).await?;
    let delta = telemetry.delta_since(&cp)?;
    assert_eq!(
        metric_value(
            &delta,
            "oracle_query_profiles_total",
            BifrostMetricKind::Counter,
            &[],
        ),
        1.0,
        "memory-exhausted execution must emit one settled QueryProfile"
    );
    let prepared_tiles = profile_count_metric(&delta, PREPARED_TILES_CONSUMED_METRIC);
    let generic_spans = profile_count_metric(&delta, GENERIC_DECODE_SPANS_METRIC);
    assert!(
        prepared_tiles > 0.0,
        "memory-exhausted execution itself must have activated prepared scalar ({PREPARED_TILES_CONSUMED_METRIC} > 0, got {prepared_tiles})"
    );
    assert_eq!(
        generic_spans, 0.0,
        "memory-exhausted eligible execution must report {GENERIC_DECODE_SPANS_METRIC} == 0, got {generic_spans}"
    );

    // Subsequent normal prepared scalar query must succeed cleanly.
    let follow_cp = telemetry.checkpoint()?;
    let (_class, follow_batches) = run_scalar_query(rw.client(), &sql).await?;
    let (cnt, total, avg, min_v, max_v) = extract_scalar_agg_tuple(&follow_batches, 0)?;
    assert_eq!((cnt, total, min_v, max_v), (2, 8, 2, 6));
    assert!((avg - 4.0).abs() < 1e-9, "follow-up avg={avg} expected 4.0");
    wait_for_spans(telemetry, &follow_cp, &["bifrost.oracle.stream"]).await?;
    let follow_delta = telemetry.delta_since(&follow_cp)?;
    assert!(
        profile_count_metric(&follow_delta, PREPARED_TILES_CONSUMED_METRIC) > 0.0,
        "subsequent prepared scalar query must report {PREPARED_TILES_CONSUMED_METRIC} > 0"
    );
    assert_eq!(
        profile_count_metric(&follow_delta, GENERIC_DECODE_SPANS_METRIC),
        0.0,
        "subsequent prepared scalar query must report {GENERIC_DECODE_SPANS_METRIC} == 0"
    );

    cluster.shutdown().await?;
    Ok(())
}
