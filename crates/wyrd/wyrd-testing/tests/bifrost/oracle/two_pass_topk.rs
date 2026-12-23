//! Oracle journeys — Journey 3.5 exact grouped Top-K through restricted
//! two-pass admission and REQ-011 work-diagnostic verification across
//! single-pod complete-domain multi-file, singleton-tie `OFFSET` reverse-order,
//! and adversarial split-worker `PeerCluster` seams.
//!
//! Module of the `oracle` binary; see `main.rs` for the capability it proves
//! and `support.rs` for the fixtures it shares.

use std::collections::BTreeSet;
use std::sync::Arc;

use arrow::array::{Array, Int64Array, StringArray, StringViewArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use wyrd_client::WyrdClient;
use wyrd_server_foundation::ServerTarget;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryClass};
use wyrd_testing::bifrost::telemetry::{BifrostMetricKind, BifrostTelemetryDelta};
use wyrd_testing::bifrost::{BifrostClusterSpec, ScribeCacheMode, WyrdTestCluster};

use crate::analytical_activation::{COORDINATOR, PEER_FOLLOWERS, PEER_SCRIBE, RemoteWork};
use crate::distinct_riders::{follower_cached_objects, table_vortex_objects};
use crate::peer_cluster::PeerCluster;
use crate::support::*;

/// Pinned REQ-011 work-diagnostic counter name for scalar keys admitted by
/// restricted two-pass grouped Top-K pass 1.
const TWO_PASS_ADMITTED_KEYS_METRIC: &str = "two_pass_admitted_keys";

/// Pinned REQ-011 work-diagnostic counter name for selected rows eliminated by
/// restricted two-pass grouped Top-K before pass-2 composite aggregation.
const TWO_PASS_ELIMINATED_ROWS_METRIC: &str = "two_pass_eliminated_rows";

/// Pinned REQ-011 work-diagnostic counter name for queries where restricted
/// two-pass grouped Top-K declined elimination and executed ordinary
/// aggregation instead.
const TWO_PASS_DECLINED_METRIC: &str = "two_pass_declined";

/// Schema for Journey 3.5 grouped Top-K tables: nullable `scalar` key and
/// non-null `composite` secondary key.
fn two_pass_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("scalar", DataType::Utf8, true),
        Field::new("composite", DataType::Utf8, false),
    ]))
}

/// Encodes one deterministic JSON row for [`two_pass_schema`].
fn two_pass_row(scalar: Option<&str>, composite: &str) -> Vec<u8> {
    serde_json::json!({
        "scalar": scalar,
        "composite": composite,
    })
    .to_string()
    .into_bytes()
}

/// Registers one tenant-owned table with [`two_pass_schema`].
///
/// # Errors
///
/// Returns the catalog error when registration fails.
async fn register_two_pass_table(
    server: &wyrd_testing::WyrdTestServer,
    tenant: wyrd_spec::DataTenantId,
    table: &str,
) -> Result<(), JourneyError> {
    let fields = two_pass_schema()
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
async fn run_two_pass_query(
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

/// Extracts an optional UTF-8 string value at `row` from either `StringArray`
/// or `StringViewArray`.
///
/// # Errors
///
/// Returns an error if `array` is neither `StringArray` nor `StringViewArray`.
fn extract_utf8_opt(array: &dyn Array, row: usize) -> Result<Option<String>, JourneyError> {
    if array.is_null(row) {
        return Ok(None);
    }
    if let Some(arr) = array.as_any().downcast_ref::<StringArray>() {
        return Ok(Some(arr.value(row).to_owned()));
    }
    if let Some(arr) = array.as_any().downcast_ref::<StringViewArray>() {
        return Ok(Some(arr.value(row).to_owned()));
    }
    Err(format!(
        "expected Utf8 or Utf8View array, got {:?}",
        array.data_type()
    )
    .into())
}

/// Collects `(scalar, composite, count)` tuples from executed `RecordBatch`es.
///
/// # Errors
///
/// Returns a descriptive error when column types do not match
/// `(Utf8?, Utf8, Int64)`.
fn collect_topk_rows(
    batches: &[RecordBatch],
) -> Result<Vec<(Option<String>, String, i64)>, JourneyError> {
    let mut rows = Vec::new();
    for batch in batches {
        let counts = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or("COUNT(*) must be Int64")?;
        for row in 0..batch.num_rows() {
            let scalar = extract_utf8_opt(batch.column(0).as_ref(), row)?;
            let composite = extract_utf8_opt(batch.column(1).as_ref(), row)?
                .ok_or("composite must be non-null")?;
            rows.push((scalar, composite, counts.value(row)));
        }
    }
    Ok(rows)
}

/// Builds deterministic JSON rows for singleton losers `"Z<start:03>"` through
/// `"Z<end:03>"` paired with composite `"p"`.
fn loser_rows(start: usize, end: usize) -> Vec<Vec<u8>> {
    (start..=end)
        .map(|i| {
            let key = format!("Z{i:03}");
            two_pass_row(Some(&key), "p")
        })
        .collect()
}

/// Tier-1 Acceptance 3.5 complete-domain multi-file and singleton-tie `OFFSET`
/// journey:
///
/// 1. Under one mixed Oracle admission owner across two persisted files:
///    - File 1 holds `("X", "p")`, `("A", "p")`, and `Z001..Z100`.
///    - File 2 holds `("X", "p")`, `("B", "p")`, and `Z101..Z200`.
///    Asserts exact winner `("X", "p", 2)`, `two_pass_admitted_keys > 0`,
///    `two_pass_eliminated_rows > 0`, and `two_pass_declined == 0`.
/// 2. Across three reverse-ordered persisted files (`C`, `B`, `A`) with
///    singleton tie and `LIMIT 1 OFFSET 1`, asserts exact winner `("B", "p", 1)`
///    with active two-pass admission and elimination.
///
/// # Panics
///
/// Panics if any SQL result or REQ-011 work-diagnostic assertion fails.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn two_pass_topk_complete_domain_multi_file_and_singleton_tie() {
    prove_complete_domain_and_singleton_tie()
        .await
        .expect("two-pass Top-K complete-domain and singleton-tie journey holds");
}

/// Drives [`two_pass_topk_complete_domain_multi_file_and_singleton_tie`].
///
/// # Errors
///
/// Returns cluster, ingest, compaction, SDK, or telemetry errors.
async fn prove_complete_domain_and_singleton_tie() -> Result<(), JourneyError> {
    let _work_diag = bifrost_oracle::oracle::enable_work_diagnostics_for_test().await;
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
    )
    .await?;
    let server = cluster.server(0).ok_or("missing mixed server")?;
    let tenant = cluster.data_tenant_id();
    let telemetry = cluster.telemetry();

    // 1. Eligible complete-domain multi-file fixture under one admission owner.
    let table = unique_table("two_pass_topk_complete");
    let fqn = format!("bifrost.bifrost.{table}");
    register_two_pass_table(server, tenant, &table).await?;
    let rw = writer(server, "two-pass-topk-complete-writer").await?;

    let mut batch_1 = vec![two_pass_row(Some("X"), "p"), two_pass_row(Some("A"), "p")];
    batch_1.extend(loser_rows(1, 100));
    rw.write(&fqn, &two_pass_schema(), batch_1).await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 1).await?;

    let mut batch_2 = vec![two_pass_row(Some("X"), "p"), two_pass_row(Some("B"), "p")];
    batch_2.extend(loser_rows(101, 200));
    rw.write(&fqn, &two_pass_schema(), batch_2).await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 2).await?;
    cluster.refresh_oracle_snapshots().await?;

    let sql = format!(
        "SELECT scalar, composite, COUNT(*) AS c \
         FROM {fqn} \
         GROUP BY scalar, composite \
         ORDER BY c DESC, scalar ASC \
         LIMIT 1"
    );
    let cp = telemetry.checkpoint()?;
    let (_class, batches) = run_two_pass_query(rw.client(), &sql).await?;
    let rows = collect_topk_rows(&batches)?;
    assert_eq!(
        rows,
        vec![(Some("X".to_owned()), "p".to_owned(), 2)],
        "complete-domain multi-file two-pass Top-K must aggregate both X contributions into (X, p, 2)"
    );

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
        "complete-domain query must emit one settled QueryProfile"
    );
    let admitted = profile_count_metric(&delta, TWO_PASS_ADMITTED_KEYS_METRIC);
    let eliminated = profile_count_metric(&delta, TWO_PASS_ELIMINATED_ROWS_METRIC);
    let declined = profile_count_metric(&delta, TWO_PASS_DECLINED_METRIC);
    assert!(
        admitted > 0.0,
        "eligible complete-domain query must report {TWO_PASS_ADMITTED_KEYS_METRIC} > 0, got {admitted}"
    );
    assert!(
        eliminated > 0.0,
        "eligible complete-domain query must eliminate losing singleton rows ({TWO_PASS_ELIMINATED_ROWS_METRIC} > 0), got {eliminated}"
    );
    assert_eq!(
        declined, 0.0,
        "eligible complete-domain query must report {TWO_PASS_DECLINED_METRIC} == 0, got {declined}"
    );

    // 2. Singleton tie + OFFSET + reverse file order (C, B, A).
    let tie_table = unique_table("two_pass_topk_tie");
    let tie_fqn = format!("bifrost.bifrost.{tie_table}");
    register_two_pass_table(server, tenant, &tie_table).await?;

    let mut tie_c = vec![two_pass_row(Some("C"), "p")];
    tie_c.extend(loser_rows(101, 200));
    rw.write(&tie_fqn, &two_pass_schema(), tie_c).await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &tie_table, 1).await?;

    let mut tie_b = vec![two_pass_row(Some("B"), "p")];
    tie_b.extend(loser_rows(1, 100));
    rw.write(&tie_fqn, &two_pass_schema(), tie_b).await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &tie_table, 2).await?;

    rw.write(
        &tie_fqn,
        &two_pass_schema(),
        vec![two_pass_row(Some("A"), "p")],
    )
    .await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &tie_table, 3).await?;
    cluster.refresh_oracle_snapshots().await?;

    let tie_sql = format!(
        "SELECT scalar, composite, COUNT(*) AS c \
         FROM {tie_fqn} \
         GROUP BY scalar, composite \
         ORDER BY c DESC, scalar ASC \
         LIMIT 1 OFFSET 1"
    );
    let tie_cp = telemetry.checkpoint()?;
    let (_tie_class, tie_batches) = run_two_pass_query(rw.client(), &tie_sql).await?;
    let tie_rows = collect_topk_rows(&tie_batches)?;
    assert_eq!(
        tie_rows,
        vec![(Some("B".to_owned()), "p".to_owned(), 1)],
        "reverse-order singleton tie with LIMIT 1 OFFSET 1 must return (B, p, 1)"
    );

    wait_for_spans(telemetry, &tie_cp, &["bifrost.oracle.stream"]).await?;
    let tie_delta = telemetry.delta_since(&tie_cp)?;
    let tie_admitted = profile_count_metric(&tie_delta, TWO_PASS_ADMITTED_KEYS_METRIC);
    let tie_eliminated = profile_count_metric(&tie_delta, TWO_PASS_ELIMINATED_ROWS_METRIC);
    let tie_declined = profile_count_metric(&tie_delta, TWO_PASS_DECLINED_METRIC);
    assert!(
        tie_admitted > 0.0,
        "singleton-tie query must report {TWO_PASS_ADMITTED_KEYS_METRIC} > 0, got {tie_admitted}"
    );
    assert!(
        tie_eliminated > 0.0,
        "singleton-tie query must report {TWO_PASS_ELIMINATED_ROWS_METRIC} > 0, got {tie_eliminated}"
    );
    assert_eq!(
        tie_declined, 0.0,
        "singleton-tie query must report {TWO_PASS_DECLINED_METRIC} == 0, got {tie_declined}"
    );

    cluster.shutdown().await?;
    Ok(())
}

/// Tier-1 Acceptance 3.5 & REQ-011 adversarial split-worker `PeerCluster`
/// journey:
///
/// Uses a 4-pod `PeerCluster` (coordinator + 2 followers + ingest) with two
/// persisted objects split across remote Oracle workers:
/// - Object 1: `("X", "p")`, `("A", "p")`, and `Z001..Z100`.
/// - Object 2: `("X", "p")`, `("B", "p")`, and `Z101..Z200`.
///
/// Because neither worker owns the complete selected domain, worker-local
/// two-pass admission would falsely eliminate `X` in favor of `A` or `B`.
/// Asserts real remote worker split (`QueryClass::Analytical` and
/// `RemoteWork`), `two_pass_declined > 0`, `two_pass_eliminated_rows == 0`,
/// ordinary aggregation execution, and exact global winner `("X", "p", 2)`.
///
/// # Panics
///
/// Panics if worker distribution does not activate, two-pass is not declined,
/// or the global winner is wrong.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn two_pass_topk_split_worker_peer_cluster_declines_and_wins_globally() {
    prove_split_worker_peer_cluster_decline()
        .await
        .expect("two-pass Top-K split-worker PeerCluster decline journey holds");
}

/// Drives [`two_pass_topk_split_worker_peer_cluster_declines_and_wins_globally`].
///
/// # Errors
///
/// Returns cluster, ingest, SDK, remote-work, or telemetry errors.
async fn prove_split_worker_peer_cluster_decline() -> Result<(), JourneyError> {
    let _work_diag = bifrost_oracle::oracle::enable_work_diagnostics_for_test().await;
    let cluster = PeerCluster::start(&[
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostIngest,
    ])
    .await?;
    let api_key = cluster
        .provision_public_api_key("two-pass-topk-peer-caller")
        .await?;
    let table = unique_table("two_pass_topk_split_peer");
    let fqn = format!("bifrost.bifrost.{table}");
    let ingest = cluster.server(PEER_SCRIBE)?;
    register_two_pass_table(ingest, cluster.tenant(), &table).await?;
    let rw = writer_for_tenant(ingest, cluster.tenant(), "two-pass-topk-peer-writer").await?;

    // Two separate flushed objects so the scan distributes across remote Oracle
    // followers: each worker sees X only once alongside an earlier singleton.
    let mut obj_1 = vec![two_pass_row(Some("X"), "p"), two_pass_row(Some("A"), "p")];
    obj_1.extend(loser_rows(1, 100));
    rw.write(&fqn, &two_pass_schema(), obj_1).await?;
    ingest.flush_bifrost().await?;
    let objects_after_1 = table_vortex_objects(cluster.storage_root(), &table)?;
    assert_eq!(
        objects_after_1.len(),
        1,
        "Object 1 flush ((X,p),(A,p)) must persist one Vortex object for {table}, saw {objects_after_1:?}"
    );
    let obj_1_path = objects_after_1
        .iter()
        .next()
        .ok_or("missing Object 1 Vortex path")?
        .clone();

    let mut obj_2 = vec![two_pass_row(Some("X"), "p"), two_pass_row(Some("B"), "p")];
    obj_2.extend(loser_rows(101, 200));
    rw.write(&fqn, &two_pass_schema(), obj_2).await?;
    ingest.flush_bifrost().await?;
    let objects_after_2 = table_vortex_objects(cluster.storage_root(), &table)?;
    let new_objects_2: Vec<String> = objects_after_2
        .difference(&objects_after_1)
        .cloned()
        .collect();
    assert_eq!(
        new_objects_2.len(),
        1,
        "Object 2 flush ((X,p),(B,p)) must persist one distinct Vortex object for {table}, saw {new_objects_2:?}"
    );
    let obj_2_path = new_objects_2[0].clone();
    assert_ne!(
        obj_1_path, obj_2_path,
        "Object 1 and Object 2 must have distinct persisted paths"
    );

    for index in [
        COORDINATOR,
        PEER_FOLLOWERS[0],
        PEER_FOLLOWERS[1],
        PEER_SCRIBE,
    ] {
        cluster.refresh_snapshot(index).await?;
    }

    let follower_reads_before: Vec<usize> = PEER_FOLLOWERS
        .iter()
        .map(|&idx| Ok(cluster.server(idx)?.object_reads_for_test().ranged_reads()))
        .collect::<Result<_, JourneyError>>()?;
    let remote_before = RemoteWork::observe(&cluster)?;
    let telemetry = cluster.telemetry();
    let cp = telemetry.checkpoint()?;

    let client = public_client(cluster.server(COORDINATOR)?, &api_key)?;
    let sql = format!(
        "SELECT scalar, composite, COUNT(*) AS c \
         FROM {fqn} \
         GROUP BY scalar, composite \
         ORDER BY c DESC, scalar ASC \
         LIMIT 1"
    );
    let (class, batches) = run_two_pass_query(&client, &sql).await?;
    assert_eq!(
        class,
        QueryClass::Analytical,
        "two-object grouped Top-K in PeerCluster must distribute as Analytical across split workers"
    );
    let rows = collect_topk_rows(&batches)?;
    assert_eq!(
        rows,
        vec![(Some("X".to_owned()), "p".to_owned(), 2)],
        "split-worker grouped Top-K must decline worker-local elimination and return global winner (X, p, 2)"
    );

    remote_before.expect_advanced(&cluster, "two-pass top-k split worker")?;

    // Worker-specific input ownership proof: confirm one Oracle follower
    // directly opened and read Object 1 ((X,p),(A,p)) while the other follower
    // directly opened and read Object 2 ((X,p),(B,p)), with disjoint per-pod
    // object ownership across the two followers.
    let mut follower_owned_sets = Vec::with_capacity(PEER_FOLLOWERS.len());
    for (offset, &idx) in PEER_FOLLOWERS.iter().enumerate() {
        let server = cluster.server(idx)?;
        let reads_after = server.object_reads_for_test().ranged_reads();
        assert!(
            reads_after > follower_reads_before[offset],
            "follower {idx} must perform ranged object reads on its assigned split object \
             (before={}, after={reads_after})",
            follower_reads_before[offset]
        );
        let owned = follower_cached_objects(server, &[obj_1_path.as_str(), obj_2_path.as_str()])?;
        assert!(
            !owned.is_empty(),
            "follower {idx} must directly read persisted input(s) from {{obj_1, obj_2}}, got {owned:?}"
        );
        follower_owned_sets.push(owned);
    }
    let union_owned: BTreeSet<String> = follower_owned_sets
        .iter()
        .flat_map(|set| set.iter().cloned())
        .collect();
    assert_eq!(
        union_owned,
        BTreeSet::from([obj_1_path.clone(), obj_2_path.clone()]),
        "one follower must consume Object 1 ((X,p),(A,p)) and the other must consume \
         Object 2 ((X,p),(B,p)); got per-follower ownership {follower_owned_sets:?}"
    );

    wait_for_spans(
        telemetry,
        &cp,
        &[
            "bifrost.gate.query.stream",
            "bifrost.oracle.stream",
            "bifrost.oracle.analytical.stage",
        ],
    )
    .await?;
    let delta = telemetry.delta_since(&cp)?;
    for &idx in &PEER_FOLLOWERS {
        let expected_node = cluster.node_id(idx).as_uuid().to_string();
        let executed_stage = delta.spans.iter().any(|span| {
            span.name == "bifrost.oracle.analytical.stage"
                && span.attributes.get("node_id").map(String::as_str)
                    == Some(expected_node.as_str())
                && span.attributes.get("operation").map(String::as_str) == Some("execute_task")
                && span.attributes.get("outcome").map(String::as_str) == Some("authorized")
        });
        assert!(
            executed_stage,
            "follower {idx} ({expected_node}) must execute an authorized remote ExecuteTask stage"
        );
    }
    assert_eq!(
        metric_value(
            &delta,
            "oracle_query_profiles_total",
            BifrostMetricKind::Counter,
            &[],
        ),
        1.0,
        "distributed split-worker query must emit one settled leader QueryProfile"
    );
    let declined = profile_count_metric(&delta, TWO_PASS_DECLINED_METRIC);
    let eliminated = profile_count_metric(&delta, TWO_PASS_ELIMINATED_ROWS_METRIC);
    assert!(
        declined > 0.0,
        "split-worker grouped Top-K must record {TWO_PASS_DECLINED_METRIC} > 0, got {declined}"
    );
    assert_eq!(
        eliminated, 0.0,
        "split-worker grouped Top-K must not eliminate rows ({TWO_PASS_ELIMINATED_ROWS_METRIC} == 0), got {eliminated}"
    );

    cluster.shutdown().await?;
    Ok(())
}
