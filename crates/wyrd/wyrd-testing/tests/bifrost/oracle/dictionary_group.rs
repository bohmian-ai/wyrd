//! Oracle journeys — Journey 3.3 string dictionary-domain grouped counts,
//! live-code transforms, deferred `MIN`, renamed-column typed lowering, and
//! REQ-011 work-diagnostic verification across single-pod cold/warm and
//! `PeerCluster` follower execution.
//!
//! Module of the `oracle` binary; see `main.rs` for the capability it proves
//! and `support.rs` for the fixtures it shares.

use std::sync::Arc;

use arrow::array::{Array, Int64Array, LargeStringArray, StringArray, StringViewArray};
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

/// Pinned REQ-011 work-diagnostic counter name for selected rows processed in
/// the dictionary code domain without per-row full-string decoding.
const CODE_DOMAIN_ROWS_METRIC: &str = "code_domain_rows";

/// Pinned REQ-011 work-diagnostic counter name for deferred dictionary-entry
/// materializations (`LOWER(val)` / `MIN(val)` evaluated on live codes).
const DEFERRED_MATERIALIZATIONS_METRIC: &str = "deferred_materializations";

/// Pinned REQ-011 work-diagnostic counter name for selected rows that fell back
/// to full-string processing on non-dictionary or ineligible inputs.
const FULL_STRING_FALLBACK_ROWS_METRIC: &str = "full_string_fallback_rows";

/// Process-launch environment variable that opts into Oracle query work
/// diagnostics capture.
const WORK_DIAGNOSTICS_ENV: &str = "WYRD_ORACLE_WORK_DIAGNOSTICS";

/// Schema for the cross-slice dictionary-group journey: non-null `id`,
/// non-null `keep`, and nullable `val`.
fn dict_group_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("keep", DataType::Boolean, false),
        Field::new("val", DataType::Utf8, true),
    ]))
}

/// Renamed-column schema proving typed lowering rather than column-name
/// matching: non-null `id`, non-null `active`, and nullable `label`.
fn renamed_dict_group_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("active", DataType::Boolean, false),
        Field::new("label", DataType::Utf8, true),
    ]))
}

/// Encodes one deterministic row for [`dict_group_schema`].
fn dict_group_row(id: i64, keep: bool, val: Option<&str>) -> Vec<u8> {
    serde_json::json!({
        "id": id,
        "keep": keep,
        "val": val,
    })
    .to_string()
    .into_bytes()
}

/// Encodes one deterministic row for [`renamed_dict_group_schema`].
fn renamed_dict_group_row(id: i64, active: bool, label: Option<&str>) -> Vec<u8> {
    serde_json::json!({
        "id": id,
        "active": active,
        "label": label,
    })
    .to_string()
    .into_bytes()
}

/// Builds File 1 rows (`["A", "a"]` dictionary with selected `A, a, NULL` plus
/// 4 unselected repeats so `NDV / rows <= 0.65`).
fn slice_one_rows(renamed: bool) -> Vec<Vec<u8>> {
    let entries = [
        (1_i64, true, Some("A")),
        (2, true, Some("a")),
        (3, true, None),
        (4, false, Some("A")),
        (5, false, Some("A")),
        (6, false, Some("a")),
        (7, false, Some("a")),
    ];
    entries
        .into_iter()
        .map(|(id, keep, val)| {
            if renamed {
                renamed_dict_group_row(id, keep, val)
            } else {
                dict_group_row(id, keep, val)
            }
        })
        .collect()
}

/// Builds File 2 rows (`["a", "b"]` dictionary with selected `a, b` plus 4
/// unselected repeats so `NDV / rows <= 0.65`).
fn slice_two_rows(renamed: bool) -> Vec<Vec<u8>> {
    let entries = [
        (8_i64, true, Some("a")),
        (9, true, Some("b")),
        (10, false, Some("a")),
        (11, false, Some("a")),
        (12, false, Some("b")),
        (13, false, Some("b")),
    ];
    entries
        .into_iter()
        .map(|(id, keep, val)| {
            if renamed {
                renamed_dict_group_row(id, keep, val)
            } else {
                dict_group_row(id, keep, val)
            }
        })
        .collect()
}

/// Registers one tenant-owned table with `schema`.
///
/// # Errors
///
/// Returns the catalog error when registration fails.
async fn register_schema_table(
    server: &wyrd_testing::WyrdTestServer,
    tenant: wyrd_spec::DataTenantId,
    table: &str,
    schema: &SchemaRef,
) -> Result<(), JourneyError> {
    let fields = schema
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
async fn run_dict_query(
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

/// Extracts an optional UTF-8 string from any Arrow string column at `row`.
///
/// # Errors
///
/// Returns an error when `col` is not a supported Arrow UTF-8 column.
fn opt_str_at(col: &dyn Array, row: usize) -> Result<Option<String>, JourneyError> {
    if col.is_null(row) {
        return Ok(None);
    }
    if let Some(arr) = col.as_any().downcast_ref::<StringArray>() {
        return Ok(Some(arr.value(row).to_owned()));
    }
    if let Some(arr) = col.as_any().downcast_ref::<StringViewArray>() {
        return Ok(Some(arr.value(row).to_owned()));
    }
    if let Some(arr) = col.as_any().downcast_ref::<LargeStringArray>() {
        return Ok(Some(arr.value(row).to_owned()));
    }
    Err(format!("expected UTF-8 string column, got {:?}", col.data_type()).into())
}

/// Collects `(key, count, min_val)` rows across `batches` and sorts them for
/// unordered multiset comparison.
///
/// # Errors
///
/// Returns an error when any column type does not match `(Utf8, Int64, Utf8)`.
fn collect_sorted_group_rows(
    batches: &[RecordBatch],
) -> Result<Vec<(Option<String>, i64, Option<String>)>, JourneyError> {
    let mut rows = Vec::new();
    for batch in batches {
        let counts = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or("COUNT(*) column must be Int64")?;
        for row in 0..batch.num_rows() {
            rows.push((
                opt_str_at(batch.column(0).as_ref(), row)?,
                counts.value(row),
                opt_str_at(batch.column(2).as_ref(), row)?,
            ));
        }
    }
    rows.sort();
    Ok(rows)
}

/// Tier-1 Acceptance 3.3 journey: cold, warm, and renamed-column/expression
/// dictionary-domain grouped `LOWER`/`UPPER` + `COUNT(*)` + deferred `MIN`.
///
/// Writes two separate compacted files whose real dictionaries have different
/// code orders (`["A", "a"]` and `["a", "b"]`), executes the cross-slice
/// lowercase + `MIN` query cold and warm, repeats with renamed columns and
/// `UPPER(label)` to prove typed lowering, and asserts exact multiset results
/// plus `code_domain_rows > 0`, `deferred_materializations > 0`, and
/// `full_string_fallback_rows == 0` on every settled `QueryProfile`.
///
/// # Panics
///
/// Panics if any SQL multiset, renamed-column lowering, or REQ-011
/// work-diagnostic assertion fails.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn dictionary_group_cold_warm_and_renamed_typed_lowering() {
    prove_cold_warm_and_renamed()
        .await
        .expect("dictionary group cold/warm/renamed journey holds");
}

/// Drives [`dictionary_group_cold_warm_and_renamed_typed_lowering`].
///
/// # Errors
///
/// Returns cluster, ingest, compaction, SDK, or telemetry errors.
async fn prove_cold_warm_and_renamed() -> Result<(), JourneyError> {
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
    )
    .await?;
    let server = cluster.server(0).ok_or("missing mixed server")?;
    let tenant = cluster.data_tenant_id();
    let table = unique_table("dict_group_lower");
    let fqn = format!("bifrost.bifrost.{table}");
    let schema = dict_group_schema();
    register_schema_table(server, tenant, &table, &schema).await?;
    let rw = writer(server, "dict-group-lower-writer").await?;

    // File 1: ["A", "a"] + unselected repeats.
    rw.write(&fqn, &schema, slice_one_rows(false)).await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 1).await?;

    // File 2: ["a", "b"] + unselected repeats.
    rw.write(&fqn, &schema, slice_two_rows(false)).await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 2).await?;
    cluster.refresh_oracle_snapshots().await?;

    let sql = format!(
        "SELECT LOWER(val) AS k, COUNT(*) AS c, MIN(val) AS m \
         FROM {fqn} WHERE keep = true GROUP BY LOWER(val)"
    );
    let expected = vec![
        (None, 1, None),
        (Some("a".to_owned()), 3, Some("A".to_owned())),
        (Some("b".to_owned()), 1, Some("b".to_owned())),
    ];
    let telemetry = cluster.telemetry();

    // 1. Cold execution.
    let cold_cp = telemetry.checkpoint()?;
    let (_class, cold_batches) = run_dict_query(rw.client(), &sql).await?;
    assert_eq!(
        collect_sorted_group_rows(&cold_batches)?,
        expected,
        "cold cross-slice LOWER+MIN multiset must match"
    );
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
    let cold_code_rows = profile_count_metric(&cold_delta, CODE_DOMAIN_ROWS_METRIC);
    let cold_deferred = profile_count_metric(&cold_delta, DEFERRED_MATERIALIZATIONS_METRIC);
    let cold_fallback = profile_count_metric(&cold_delta, FULL_STRING_FALLBACK_ROWS_METRIC);
    assert!(
        cold_code_rows > 0.0,
        "cold dictionary-group query must report {CODE_DOMAIN_ROWS_METRIC} > 0 ({WORK_DIAGNOSTICS_ENV}=1), got {cold_code_rows}"
    );
    assert!(
        cold_deferred > 0.0,
        "cold dictionary-group query must report {DEFERRED_MATERIALIZATIONS_METRIC} > 0, got {cold_deferred}"
    );
    assert_eq!(
        cold_fallback, 0.0,
        "cold eligible dictionary-group query must report {FULL_STRING_FALLBACK_ROWS_METRIC} == 0, got {cold_fallback}"
    );

    // 2. Warm repeat with identical SQL.
    let warm_cp = telemetry.checkpoint()?;
    let (_class, warm_batches) = run_dict_query(rw.client(), &sql).await?;
    assert_eq!(
        collect_sorted_group_rows(&warm_batches)?,
        expected,
        "warm cross-slice LOWER+MIN multiset must match"
    );
    wait_for_spans(telemetry, &warm_cp, &["bifrost.oracle.stream"]).await?;
    let warm_delta = telemetry.delta_since(&warm_cp)?;
    let warm_code_rows = profile_count_metric(&warm_delta, CODE_DOMAIN_ROWS_METRIC);
    let warm_deferred = profile_count_metric(&warm_delta, DEFERRED_MATERIALIZATIONS_METRIC);
    let warm_fallback = profile_count_metric(&warm_delta, FULL_STRING_FALLBACK_ROWS_METRIC);
    assert!(
        warm_code_rows > 0.0,
        "warm dictionary-group query must report {CODE_DOMAIN_ROWS_METRIC} > 0, got {warm_code_rows}"
    );
    assert!(
        warm_deferred > 0.0,
        "warm dictionary-group query must report {DEFERRED_MATERIALIZATIONS_METRIC} > 0, got {warm_deferred}"
    );
    assert_eq!(
        warm_fallback, 0.0,
        "warm eligible dictionary-group query must report {FULL_STRING_FALLBACK_ROWS_METRIC} == 0, got {warm_fallback}"
    );

    // 3. Renamed columns + changed eligible expression (`UPPER(label)`) to
    //    prove typed lowering rather than SQL/column-name matching.
    let renamed_table = unique_table("dict_group_renamed");
    let renamed_fqn = format!("bifrost.bifrost.{renamed_table}");
    let renamed_schema = renamed_dict_group_schema();
    register_schema_table(server, tenant, &renamed_table, &renamed_schema).await?;
    rw.write(&renamed_fqn, &renamed_schema, slice_one_rows(true))
        .await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &renamed_table, 1).await?;
    rw.write(&renamed_fqn, &renamed_schema, slice_two_rows(true))
        .await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &renamed_table, 2).await?;
    cluster.refresh_oracle_snapshots().await?;

    let renamed_sql = format!(
        "SELECT UPPER(label) AS uk, COUNT(*) AS cnt, MIN(label) AS first_raw \
         FROM {renamed_fqn} WHERE active = true GROUP BY UPPER(label)"
    );
    let renamed_cp = telemetry.checkpoint()?;
    let (_class, renamed_batches) = run_dict_query(rw.client(), &renamed_sql).await?;
    assert_eq!(
        collect_sorted_group_rows(&renamed_batches)?,
        vec![
            (None, 1, None),
            (Some("A".to_owned()), 3, Some("A".to_owned())),
            (Some("B".to_owned()), 1, Some("b".to_owned())),
        ],
        "renamed UPPER+MIN multiset must match"
    );
    wait_for_spans(telemetry, &renamed_cp, &["bifrost.oracle.stream"]).await?;
    let renamed_delta = telemetry.delta_since(&renamed_cp)?;
    assert!(
        profile_count_metric(&renamed_delta, CODE_DOMAIN_ROWS_METRIC) > 0.0,
        "renamed typed lowering must report {CODE_DOMAIN_ROWS_METRIC} > 0"
    );
    assert!(
        profile_count_metric(&renamed_delta, DEFERRED_MATERIALIZATIONS_METRIC) > 0.0,
        "renamed typed lowering must report {DEFERRED_MATERIALIZATIONS_METRIC} > 0"
    );
    assert_eq!(
        profile_count_metric(&renamed_delta, FULL_STRING_FALLBACK_ROWS_METRIC),
        0.0,
        "renamed eligible dictionary query must report {FULL_STRING_FALLBACK_ROWS_METRIC} == 0"
    );

    cluster.shutdown().await?;
    Ok(())
}

/// Tier-1 Acceptance 3.3 & REQ-011 `PeerCluster` follower journey:
///
/// Uses a 4-pod `PeerCluster` (coordinator + 2 followers + ingest) with two
/// persisted objects (`["A", "a"]` and `["a", "b"]`) so remote Oracle
/// followers execute the partial dictionary-domain grouped aggregate stage and
/// the leader merges cross-file value identities. Asserts exact multiset
/// output, real remote follower activation (`RemoteWork`), and nonzero
/// `code_domain_rows` and `deferred_materializations` with zero
/// `full_string_fallback_rows` on the leader's settled `QueryProfile`.
///
/// # Panics
///
/// Panics if remote execution does not activate, multiset results diverge, or
/// the leader's settled `QueryProfile` omits dictionary-domain work counts.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn dictionary_group_peer_cluster_follower_cross_slice_and_profile() {
    prove_peer_cluster_follower()
        .await
        .expect("dictionary group PeerCluster follower journey holds");
}

/// Drives [`dictionary_group_peer_cluster_follower_cross_slice_and_profile`].
///
/// # Errors
///
/// Returns cluster, ingest, SDK, remote-work, or telemetry errors.
async fn prove_peer_cluster_follower() -> Result<(), JourneyError> {
    let cluster = PeerCluster::start(&[
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostIngest,
    ])
    .await?;
    let api_key = cluster
        .provision_public_api_key("dict-group-peer-caller")
        .await?;
    let table = unique_table("dict_group_peer");
    let fqn = format!("bifrost.bifrost.{table}");
    let schema = dict_group_schema();
    let ingest = cluster.server(PEER_SCRIBE)?;
    register_schema_table(ingest, cluster.tenant(), &table, &schema).await?;
    let rw = writer_for_tenant(ingest, cluster.tenant(), "dict-group-peer-writer").await?;

    // Write two separate flushed objects so remote followers execute partial
    // stages over distinct slice-local dictionaries (["A", "a"] vs ["a", "b"]).
    rw.write(&fqn, &schema, slice_one_rows(false)).await?;
    ingest.flush_bifrost().await?;

    rw.write(&fqn, &schema, slice_two_rows(false)).await?;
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
        "SELECT LOWER(val) AS k, COUNT(*) AS c, MIN(val) AS m \
         FROM {fqn} WHERE keep = true GROUP BY LOWER(val)"
    );
    let (class, batches) = run_dict_query(&client, &sql).await?;
    assert_eq!(
        class,
        QueryClass::Analytical,
        "two-object dictionary-group query in PeerCluster must distribute as Analytical"
    );
    assert_eq!(
        collect_sorted_group_rows(&batches)?,
        vec![
            (None, 1, None),
            (Some("a".to_owned()), 3, Some("A".to_owned())),
            (Some("b".to_owned()), 1, Some("b".to_owned())),
        ],
        "distributed cross-slice LOWER+MIN multiset must match"
    );

    remote_before.expect_advanced(&cluster, "dictionary group peer cluster")?;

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
        "distributed dictionary-group query must emit one settled leader QueryProfile"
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

    let leader_code_rows = oracle_stream
        .attributes
        .get(CODE_DOMAIN_ROWS_METRIC)
        .and_then(|value| value.parse::<u64>().ok());
    let leader_deferred = oracle_stream
        .attributes
        .get(DEFERRED_MATERIALIZATIONS_METRIC)
        .and_then(|value| value.parse::<u64>().ok());
    let leader_fallback = oracle_stream
        .attributes
        .get(FULL_STRING_FALLBACK_ROWS_METRIC)
        .and_then(|value| value.parse::<u64>().ok());
    assert!(
        leader_code_rows.is_some_and(|v| v > 0),
        "leader settled bifrost.oracle.stream must fold {CODE_DOMAIN_ROWS_METRIC} > 0, got {leader_code_rows:?} (attrs={:?})",
        oracle_stream.attributes
    );
    assert!(
        leader_deferred.is_some_and(|v| v > 0),
        "leader settled bifrost.oracle.stream must fold {DEFERRED_MATERIALIZATIONS_METRIC} > 0, got {leader_deferred:?} (attrs={:?})",
        oracle_stream.attributes
    );
    assert_eq!(
        leader_fallback,
        Some(0),
        "leader settled bifrost.oracle.stream must record {FULL_STRING_FALLBACK_ROWS_METRIC} == 0, got {leader_fallback:?} (attrs={:?})",
        oracle_stream.attributes
    );

    assert!(
        profile_count_metric(&delta, CODE_DOMAIN_ROWS_METRIC) > 0.0,
        "leader QueryProfile counter must report {CODE_DOMAIN_ROWS_METRIC} > 0"
    );
    assert!(
        profile_count_metric(&delta, DEFERRED_MATERIALIZATIONS_METRIC) > 0.0,
        "leader QueryProfile counter must report {DEFERRED_MATERIALIZATIONS_METRIC} > 0"
    );
    assert_eq!(
        profile_count_metric(&delta, FULL_STRING_FALLBACK_ROWS_METRIC),
        0.0,
        "leader QueryProfile counter must report {FULL_STRING_FALLBACK_ROWS_METRIC} == 0"
    );

    cluster.shutdown().await?;
    Ok(())
}
