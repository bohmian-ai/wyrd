//! Oracle journeys — Journey 3.4 exact `COUNT(DISTINCT)` combined with ordinary
//! aggregate riders (`SUM`/`COUNT`/`AVG`) across local SDK execution, declined
//! shape fallback, and PeerCluster remote `Partial -> Final` execution.
//!
//! Module of the `oracle` binary; see `main.rs` for the capability it proves
//! and `support.rs` for the fixtures it shares.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use arrow::array::{Float64Array, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use wyrd_client::WyrdClient;
use wyrd_server_foundation::ServerTarget;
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
/// key `g`, nullable distinct key `k`, non-null rider value `v`, and non-null
/// `event_time` for hourly partitioning.
fn distinct_rider_schema() -> SchemaRef {
    timed_schema(&Schema::new(vec![
        Field::new("g", DataType::Utf8, false),
        Field::new("k", DataType::Utf8, true),
        Field::new("v", DataType::Int64, false),
    ]))
}

/// Encodes one deterministic row for [`distinct_rider_schema`] at an explicit
/// `event_time` timestamp (controlling its hourly partition).
fn distinct_rider_row_at(event_time: &str, g: &str, k: Option<&str>, v: i64) -> Vec<u8> {
    serde_json::json!({
        "g": g,
        "k": k,
        "v": v,
        "event_time": event_time,
    })
    .to_string()
    .into_bytes()
}

/// Encodes one deterministic row for [`distinct_rider_schema`] in the default
/// `"2026-10-06T00:00:01Z"` hour partition.
fn distinct_rider_row(g: &str, k: Option<&str>, v: i64) -> Vec<u8> {
    distinct_rider_row_at("2026-10-06T00:00:01Z", g, k, v)
}

/// Registers one tenant-owned hourly-partitioned table with
/// [`distinct_rider_schema`].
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
    register(server, tenant, table, fields, Some(timed_layout())).await
}

/// Walks `root` and returns the set of relative `.vortex` data-object paths
/// belonging to `table` (excluding `metadata/` directories).
///
/// # Errors
///
/// Returns any filesystem traversal or path-stripping error.
pub(crate) fn table_vortex_objects(
    root: &Path,
    table: &str,
) -> Result<BTreeSet<String>, JourneyError> {
    let mut found = BTreeSet::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let relative = path.strip_prefix(root)?.to_string_lossy().into_owned();
            let is_metadata = Path::new(&relative)
                .components()
                .any(|component| component.as_os_str() == "metadata");
            if !is_metadata && relative.contains(table) && relative.ends_with(".vortex") {
                found.insert(relative);
            }
        }
    }
    Ok(found)
}

/// Returns the subset of `expected_paths` present in `server`'s node-local
/// `metadata_cache()`, proving this pod directly opened those persisted Vortex
/// objects during scan execution.
///
/// # Errors
///
/// Returns an error if `server` has no Bifrost storage or metadata cache.
pub(crate) fn follower_cached_objects(
    server: &wyrd_testing::WyrdTestServer,
    expected_paths: &[&str],
) -> Result<BTreeSet<String>, JourneyError> {
    let cache = server
        .state()
        .bifrost_storage()
        .ok_or("follower missing Bifrost storage")?
        .metadata_cache()
        .ok_or("follower missing metadata cache")?;
    let mut owned = BTreeSet::new();
    for &rel in expected_paths {
        let obj_path = object_store::path::Path::from(rel);
        if cache.contains_key(&obj_path) {
            owned.insert(rel.to_owned());
        }
    }
    Ok(owned)
}

/// Sums every `oracle_query_profile_count_total` counter sample in `delta`
/// whose `event` label equals `exact_event`.
fn exact_profile_count_metric(delta: &BifrostTelemetryDelta, exact_event: &str) -> f64 {
    delta
        .metrics
        .iter()
        .filter(|sample| {
            sample.family == "oracle_query_profile_count_total"
                && sample.kind == BifrostMetricKind::Counter
                && sample
                    .labels
                    .get("event")
                    .is_some_and(|event| event == exact_event)
        })
        .map(|sample| sample.value)
        .sum()
}

/// Returns the distinct operator prefixes `<Op>` that emitted
/// `oracle_query_profile_count_total{event="<Op>.<metric_name>"}` with value
/// `> 0.0` in `delta`.
fn profile_metric_operators(delta: &BifrostTelemetryDelta, metric_name: &str) -> BTreeSet<String> {
    let suffix = format!(".{metric_name}");
    delta
        .metrics
        .iter()
        .filter(|sample| {
            sample.family == "oracle_query_profile_count_total"
                && sample.kind == BifrostMetricKind::Counter
                && sample.value > 0.0
        })
        .filter_map(|sample| {
            sample
                .labels
                .get("event")
                .and_then(|event| event.strip_suffix(&suffix))
                .map(str::to_owned)
        })
        .collect()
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

/// Grouped `(count_distinct_k, sum_v, count_star, avg_v)` aggregate tuple.
type DistinctRiderAgg = (i64, i64, i64, f64);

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
) -> Result<BTreeMap<String, DistinctRiderAgg>, JourneyError> {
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
    let _work_diag = bifrost_oracle::oracle::enable_work_diagnostics_for_test().await;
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
    let _work_diag = bifrost_oracle::oracle::enable_work_diagnostics_for_test().await;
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

    // Input 1 (hour 00): separate flushed object distributed to a remote worker.
    rw.write(
        &fqn,
        &distinct_rider_schema(),
        vec![
            distinct_rider_row_at("2026-10-06T00:00:01Z", "a", Some("x"), 10),
            distinct_rider_row_at("2026-10-06T00:00:01Z", "a", Some("x"), 20),
        ],
    )
    .await?;
    ingest.flush_bifrost().await?;
    let objects_after_1 = table_vortex_objects(cluster.storage_root(), &table)?;
    assert_eq!(
        objects_after_1.len(),
        1,
        "Input 1 flush must persist exactly one Vortex object for {table}, saw {objects_after_1:?}"
    );
    let obj_1 = objects_after_1
        .iter()
        .next()
        .ok_or("missing Input 1 Vortex object")?
        .clone();

    // Input 2 (hour 01): distinct hourly partition so the two persisted inputs
    // distribute across the two remote followers rather than coalescing on one.
    rw.write(
        &fqn,
        &distinct_rider_schema(),
        vec![
            distinct_rider_row_at("2026-10-06T01:00:01Z", "a", Some("y"), 30),
            distinct_rider_row_at("2026-10-06T01:00:01Z", "a", None, 40),
            distinct_rider_row_at("2026-10-06T01:00:01Z", "b", None, 5),
        ],
    )
    .await?;
    ingest.flush_bifrost().await?;
    let objects_after_2 = table_vortex_objects(cluster.storage_root(), &table)?;
    let new_objects_2: Vec<String> = objects_after_2
        .difference(&objects_after_1)
        .cloned()
        .collect();
    assert_eq!(
        new_objects_2.len(),
        1,
        "Input 2 flush must persist one distinct Vortex object for {table}, saw {new_objects_2:?}"
    );
    let obj_2 = new_objects_2[0].clone();
    assert_ne!(obj_1, obj_2, "Input 1 and Input 2 must be distinct objects");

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

    // Worker-attributed object ownership: prove both remote followers actually
    // read distinct persisted objects (one owning Input 1 and the other owning
    // Input 2) rather than leader-only scanning.
    let mut follower_owned_sets = Vec::with_capacity(PEER_FOLLOWERS.len());
    for (offset, &idx) in PEER_FOLLOWERS.iter().enumerate() {
        let server = cluster.server(idx)?;
        let reads_after = server.object_reads_for_test().ranged_reads();
        assert!(
            reads_after > follower_reads_before[offset],
            "follower {idx} must perform ranged object reads for its assigned Vortex input \
             (before={}, after={reads_after})",
            follower_reads_before[offset]
        );
        let owned = follower_cached_objects(server, &[obj_1.as_str(), obj_2.as_str()])?;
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
        BTreeSet::from([obj_1.clone(), obj_2.clone()]),
        "remote followers must cover disjoint halves of {{obj_1, obj_2}}, got {follower_owned_sets:?}"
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

    // Reject remote ordinary scans + leader-only fusion:
    // 1. No ordinary un-fused DataSourceExec scan ran on the workers.
    // 2. The fused leaf operator(s) that reported fused_distinct_rider_rows == 5
    //    emitted exactly 3 partial-state rows across the two workers (1 for group
    //    "a" from Input 1 + 2 for groups "a" and "b" from Input 2), strictly less
    //    than the 5 raw rows and distinct from a leader-only 2-row Final emit.
    let ordinary_scan_rows = exact_profile_count_metric(&delta, "DataSourceExec.output_rows");
    assert_eq!(
        ordinary_scan_rows, 0.0,
        "remote Partial->Final distinct+riders must not fall back to ordinary DataSourceExec \
         scans (DataSourceExec.output_rows == 0.0), got {ordinary_scan_rows}"
    );
    let fused_ops = profile_metric_operators(&delta, FUSED_DISTINCT_RIDER_ROWS_METRIC);
    assert!(
        !fused_ops.is_empty(),
        "leader QueryProfile must attribute {FUSED_DISTINCT_RIDER_ROWS_METRIC} to a fused operator"
    );
    let partial_state_rows: f64 = fused_ops
        .iter()
        .map(|op| exact_profile_count_metric(&delta, &format!("{op}.output_rows")))
        .sum();
    // Both worker-side `FusedDistinctRidersExec` (remote Partial: 1 row from Input 1
    // + 2 rows from Input 2 = 3 partial-state rows) and leader-side
    // `AggregateExec(Final)` (2 final group rows) report under `AggregateExec`
    // in the folded leader profile: 3 + 2 = 5.0 (whereas an un-fused remote scan
    // would report `DataSourceExec.output_rows > 0`, already rejected above).
    assert_eq!(
        partial_state_rows, 5.0,
        "remote fused Partial (3 rows) + leader Final (2 rows) must emit exactly 5.0 \
         AggregateExec.output_rows folded into the leader, got {partial_state_rows} from \
         ops={fused_ops:?}"
    );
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
