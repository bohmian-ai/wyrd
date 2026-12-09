//! Oracle journeys — Journey 3.4 exact `COUNT(DISTINCT)` combined with ordinary
//! aggregate riders (`SUM`/`COUNT`/`AVG`) across local SDK execution, declined
//! shape fallback, and PeerCluster remote `Partial -> Final` execution.
//!
//! Module of the `oracle` binary; see `main.rs` for the capability it proves
//! and `support.rs` for the fixtures it shares.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{Float64Array, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use wyrd_client::WyrdClient;
use wyrd_server::config::ServerTarget;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryClass};
use wyrd_testing::bifrost::telemetry::{BifrostMetricKind, BifrostTelemetryDelta};
use wyrd_testing::bifrost::{BifrostClusterSpec, ScribeCacheMode, WyrdTestCluster};

use crate::analytical_activation::{COORDINATOR, PEER_FOLLOWERS, PEER_SCRIBE, RemoteWork};
use crate::peer_cluster::PeerCluster;
use crate::support::*;

/// Pinned REQ-011 work-diagnostic counter name for selected rows consumed by
/// fused `COUNT(DISTINCT)` + ordinary aggregate rider execution.
const FUSED_DISTINCT_RIDER_ROWS_METRIC: &str = "fused_distinct_rider_rows";

/// Schema for Journey 3.4 distinct + ordinary rider fixtures: non-null group
/// key `g`, nullable distinct key `k`, and non-null rider value `v`.
fn distinct_rider_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("g", DataType::Utf8, false),
        Field::new("k", DataType::Utf8, true),
        Field::new("v", DataType::Int64, false),
    ]))
}

/// Encodes one deterministic row for [`distinct_rider_schema`].
fn distinct_rider_row(g: &str, k: Option<&str>, v: i64) -> Vec<u8> {
    serde_json::json!({
        "g": g,
        "k": k,
        "v": v,
    })
    .to_string()
    .into_bytes()
}

/// Registers one tenant-owned table with [`distinct_rider_schema`].
///
/// # Errors
///
/// Returns the catalog error when registration fails.
async fn register_distinct_rider_table(
    server: &wyrd_testing::WyrdTestServer,
    tenant: wyrd_spec::DataTenantId,
    table: &str,
) -> Result<(), JourneyError> {
    let fields = distinct_rider_schema()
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
async fn run_distinct_rider_query(
    client: &WyrdClient,
    sql: &str,
) -> Result<(QueryClass, Vec<RecordBatch>), JourneyError> {
    let mut stream = wyrd_client::Bifrost::query_only(client)
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql: sql.to_owned(),
            deadline_ms: Some(30_000),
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

/// Extracts `(g -> (count_distinct_k, sum_v, count_star, avg_v))` from grouped
/// distinct+rider result batches, asserting exact Arrow types and unique group
/// keys.
///
/// # Errors
///
/// Returns a descriptive error when column types do not match or a group key
/// repeats across output rows.
fn collect_distinct_rider_rows(
    batches: &[RecordBatch],
) -> Result<BTreeMap<String, (i64, i64, i64, f64)>, JourneyError> {
    let mut rows = BTreeMap::new();
    for batch in batches {
        let g_col = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or("g must be Utf8")?;
        let distinct_k = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or("COUNT(DISTINCT k) must be Int64")?;
        let sum_v = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or("SUM(v) must be Int64")?;
        let count_star = batch
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or("COUNT(*) must be Int64")?;
        let avg_v = batch
            .column(4)
            .as_any()
            .downcast_ref::<Float64Array>()
            .ok_or("AVG(v) must be Float64")?;

        for row in 0..batch.num_rows() {
            let group = g_col.value(row).to_owned();
            if rows
                .insert(
                    group.clone(),
                    (
                        distinct_k.value(row),
                        sum_v.value(row),
                        count_star.value(row),
                        avg_v.value(row),
                    ),
                )
                .is_some()
            {
                return Err(format!("duplicate output group {group:?}").into());
            }
        }
    }
    Ok(rows)
}

/// Asserts exact Acceptance 3.4 typed multiset results `("a", 2, 100, 4, 25.0)`
/// and `("b", 0, 5, 1, 5.0)`.
///
/// # Panics
///
/// Panics if any group key, distinct count, or rider aggregate disagrees.
fn assert_acceptance_3_4_results(rows: &BTreeMap<String, (i64, i64, i64, f64)>, context: &str) {
    assert_eq!(
        rows.len(),
        2,
        "{context}: expected groups 'a' and 'b', got {rows:?}"
    );
    let (a_distinct, a_sum, a_count, a_avg) = rows["a"];
    assert_eq!(
        (a_distinct, a_sum, a_count),
        (2, 100, 4),
        "{context}: group 'a' must count distinct once (2) while every row affects riders (100, 4)"
    );
    assert!(
        (a_avg - 25.0).abs() < 1e-9,
        "{context}: group 'a' avg={a_avg} expected 25.0"
    );

    let (b_distinct, b_sum, b_count, b_avg) = rows["b"];
    assert_eq!(
        (b_distinct, b_sum, b_count),
        (0, 5, 1),
        "{context}: group 'b' with only NULL distinct key must be preserved with (0, 5, 1)"
    );
    assert!(
        (b_avg - 5.0).abs() < 1e-9,
        "{context}: group 'b' avg={b_avg} expected 5.0"
    );
}

/// Tier-1 Acceptance 3.4 local SDK journey:
///
/// Persists the two-file fixture (`(a,x,10),(a,x,20)` and
/// `(a,y,30),(a,NULL,40),(b,NULL,5)`), executes the combined distinct+riders
/// SQL through the public SDK, asserts exact typed results
/// `("a", 2, 100, 4, 25.0)` and `("b", 0, 5, 1, 5.0)` and
/// `fused_distinct_rider_rows == 5`, and runs a declined distinct shape
/// (`SUM(DISTINCT v)`) asserting exact SQL output with
/// `fused_distinct_rider_rows == 0`.
///
/// # Panics
///
/// Panics if typed results, rider multiplicity, NULL-only group preservation,
/// or REQ-011 work-diagnostic accounting fail.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn distinct_with_riders_local_sdk_and_declined_shape() {
    prove_local_sdk_and_declined_shape()
        .await
        .expect("distinct with riders local SDK journey holds");
}

/// Drives [`distinct_with_riders_local_sdk_and_declined_shape`].
///
/// # Errors
///
/// Returns cluster, ingest, compaction, SDK, or telemetry errors.
async fn prove_local_sdk_and_declined_shape() -> Result<(), JourneyError> {
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
    )
    .await?;
    let server = cluster.server(0).ok_or("missing mixed server")?;
    let tenant = cluster.data_tenant_id();
    let table = unique_table("distinct_riders_local");
    let fqn = format!("bifrost.bifrost.{table}");
    register_distinct_rider_table(server, tenant, &table).await?;
    let rw = writer(server, "distinct-riders-local-writer").await?;

    // Input 1: repeated (a, x) pair with distinct rider values 10 and 20.
    rw.write(
        &fqn,
        &distinct_rider_schema(),
        vec![
            distinct_rider_row("a", Some("x"), 10),
            distinct_rider_row("a", Some("x"), 20),
        ],
    )
    .await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 1).await?;

    // Input 2: new key (a, y), NULL-key rider (a, NULL, 40), and NULL-only group (b, NULL, 5).
    rw.write(
        &fqn,
        &distinct_rider_schema(),
        vec![
            distinct_rider_row("a", Some("y"), 30),
            distinct_rider_row("a", None, 40),
            distinct_rider_row("b", None, 5),
        ],
    )
    .await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 2).await?;
    cluster.refresh_oracle_snapshots().await?;

    let telemetry = cluster.telemetry();

    // 1. Combined COUNT(DISTINCT k) + ordinary riders SUM/COUNT/AVG.
    let sql = format!(
        "SELECT g, COUNT(DISTINCT k) AS distinct_k, SUM(v) AS sum_v, \
         COUNT(*) AS row_count, AVG(v) AS avg_v FROM {fqn} GROUP BY g"
    );
    let cp = telemetry.checkpoint()?;
    let (_class, batches) = run_distinct_rider_query(rw.client(), &sql).await?;
    let rows = collect_distinct_rider_rows(&batches)?;
    assert_acceptance_3_4_results(&rows, "local SDK");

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
        "local distinct+riders query must emit one QueryProfile"
    );
    let fused_rows = profile_count_metric(&delta, FUSED_DISTINCT_RIDER_ROWS_METRIC);
    assert_eq!(
        fused_rows, 5.0,
        "local distinct+riders query must consume all 5 selected rows via fused state \
         ({FUSED_DISTINCT_RIDER_ROWS_METRIC} == 5.0), got {fused_rows}"
    );

    // 2. Declined distinct shape: SUM(DISTINCT v) alongside COUNT(DISTINCT k) + riders.
    let declined_sql = format!(
        "SELECT g, COUNT(DISTINCT k) AS distinct_k, SUM(DISTINCT v) AS sum_distinct_v, \
         SUM(v) AS sum_v, COUNT(*) AS row_count, AVG(v) AS avg_v FROM {fqn} GROUP BY g"
    );
    let declined_cp = telemetry.checkpoint()?;
    let (_declined_class, declined_batches) =
        run_distinct_rider_query(rw.client(), &declined_sql).await?;
    let mut declined_rows = BTreeMap::new();
    for batch in &declined_batches {
        let g_col = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or("g must be Utf8")?;
        let c_dk = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or("COUNT(DISTINCT k) must be Int64")?;
        let s_dv = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or("SUM(DISTINCT v) must be Int64")?;
        let s_v = batch
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or("SUM(v) must be Int64")?;
        let c_star = batch
            .column(4)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or("COUNT(*) must be Int64")?;
        let avg_v = batch
            .column(5)
            .as_any()
            .downcast_ref::<Float64Array>()
            .ok_or("AVG(v) must be Float64")?;
        for row in 0..batch.num_rows() {
            declined_rows.insert(
                g_col.value(row).to_owned(),
                (
                    c_dk.value(row),
                    s_dv.value(row),
                    s_v.value(row),
                    c_star.value(row),
                    avg_v.value(row),
                ),
            );
        }
    }
    assert_eq!(declined_rows.len(), 2);
    assert_eq!(
        (
            declined_rows["a"].0,
            declined_rows["a"].1,
            declined_rows["a"].2,
            declined_rows["a"].3
        ),
        (2, 100, 100, 4)
    );
    assert!((declined_rows["a"].4 - 25.0).abs() < 1e-9);
    assert_eq!(
        (
            declined_rows["b"].0,
            declined_rows["b"].1,
            declined_rows["b"].2,
            declined_rows["b"].3
        ),
        (0, 5, 5, 1)
    );
    assert!((declined_rows["b"].4 - 5.0).abs() < 1e-9);

    wait_for_spans(telemetry, &declined_cp, &["bifrost.oracle.stream"]).await?;
    let declined_delta = telemetry.delta_since(&declined_cp)?;
    let declined_fused = profile_count_metric(&declined_delta, FUSED_DISTINCT_RIDER_ROWS_METRIC);
    assert_eq!(
        declined_fused, 0.0,
        "declined distinct shape must stay on ordinary DataFusion \
         ({FUSED_DISTINCT_RIDER_ROWS_METRIC} == 0.0), got {declined_fused}"
    );

    cluster.shutdown().await?;
    Ok(())
}

/// Tier-1 Acceptance 3.4 & REQ-011 PeerCluster `Partial -> Final` journey:
///
/// Uses a 4-pod `PeerCluster` (coordinator + 2 followers + ingest) with the
/// two-file fixture so remote Oracle workers execute the partial distinct+rider
/// stage and fold into the leader's final result. Asserts exact typed results
/// `("a", 2, 100, 4, 25.0)` and `("b", 0, 5, 1, 5.0)`, real remote follower
/// activation (`RemoteWork`), and `fused_distinct_rider_rows == 5` on the
/// leader's settled `QueryProfile` without double-counting.
///
/// # Panics
///
/// Panics if remote execution does not activate, typed SQL output disagrees, or
/// the leader's settled `QueryProfile` does not record
/// `fused_distinct_rider_rows == 5` exactly once.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn distinct_with_riders_peer_cluster_partial_to_final() {
    prove_peer_cluster_partial_to_final()
        .await
        .expect("distinct with riders PeerCluster Partial->Final journey holds");
}

/// Drives [`distinct_with_riders_peer_cluster_partial_to_final`].
///
/// # Errors
///
/// Returns cluster, ingest, SDK, remote-work, or telemetry errors.
async fn prove_peer_cluster_partial_to_final() -> Result<(), JourneyError> {
    let cluster = PeerCluster::start(&[
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostIngest,
    ])
    .await?;
    let api_key = cluster
        .provision_public_api_key("distinct-riders-peer-caller")
        .await?;
    let table = unique_table("distinct_riders_peer");
    let fqn = format!("bifrost.bifrost.{table}");
    let ingest = cluster.server(PEER_SCRIBE)?;
    register_distinct_rider_table(ingest, cluster.tenant(), &table).await?;
    let rw = writer_for_tenant(ingest, cluster.tenant(), "distinct-riders-peer-writer").await?;

    // Input 1: separate flushed object distributed to a remote worker.
    rw.write(
        &fqn,
        &distinct_rider_schema(),
        vec![
            distinct_rider_row("a", Some("x"), 10),
            distinct_rider_row("a", Some("x"), 20),
        ],
    )
    .await?;
    ingest.flush_bifrost().await?;

    // Input 2: second flushed object distributed across remote workers.
    rw.write(
        &fqn,
        &distinct_rider_schema(),
        vec![
            distinct_rider_row("a", Some("y"), 30),
            distinct_rider_row("a", None, 40),
            distinct_rider_row("b", None, 5),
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
        "SELECT g, COUNT(DISTINCT k) AS distinct_k, SUM(v) AS sum_v, \
         COUNT(*) AS row_count, AVG(v) AS avg_v FROM {fqn} GROUP BY g"
    );
    let (class, batches) = run_distinct_rider_query(&client, &sql).await?;
    assert_eq!(
        class,
        QueryClass::Analytical,
        "two-object distinct+riders query in PeerCluster must distribute as Analytical"
    );
    let rows = collect_distinct_rider_rows(&batches)?;
    assert_acceptance_3_4_results(&rows, "PeerCluster Partial->Final");

    remote_before.expect_advanced(&cluster, "distinct riders peer cluster")?;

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
    let leader_fused_rows = oracle_stream
        .attributes
        .get(FUSED_DISTINCT_RIDER_ROWS_METRIC)
        .and_then(|value| value.parse::<u64>().ok());
    assert_eq!(
        leader_fused_rows,
        Some(5),
        "leader's settled bifrost.oracle.stream record must report \
         {FUSED_DISTINCT_RIDER_ROWS_METRIC} == 5, got {leader_fused_rows:?} (attrs={:?})",
        oracle_stream.attributes
    );

    let profile_fused_rows = profile_count_metric(&delta, FUSED_DISTINCT_RIDER_ROWS_METRIC);
    assert_eq!(
        profile_fused_rows, 5.0,
        "remote Partial->Final execution must emit {FUSED_DISTINCT_RIDER_ROWS_METRIC} == 5.0 \
         exactly once on the leader's settled QueryProfile without double-counting, got {profile_fused_rows}"
    );

    cluster.shutdown().await?;
    Ok(())
}
