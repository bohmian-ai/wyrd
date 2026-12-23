//! Oracle journeys — Journey 3.3 string dictionary-domain grouped counts,
//! live-code transforms, deferred `MIN`, renamed-column typed lowering, and
//! REQ-011 work-diagnostic verification across single-pod cold/warm and
//! `PeerCluster` follower execution.
//!
//! Module of the `oracle` binary; see `main.rs` for the capability it proves
//! and `support.rs` for the fixtures it shares.

use arrow::array::{Array, Int64Array, LargeStringArray, StringArray, StringViewArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use bifrost_oracle::catalog::{TableRef, TenantTableBinding};
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::oracle::{
    enable_work_diagnostics_for_test, inspect_persisted_vortex_dict_values,
};
use futures_util::TryStreamExt as _;
use wyrd_client::WyrdClient;
use wyrd_server_foundation::ServerTarget;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryClass};
use wyrd_testing::bifrost::telemetry::{BifrostMetricKind, BifrostTelemetryDelta};
use wyrd_testing::bifrost::{BifrostClusterSpec, ScribeCacheMode, WyrdTestCluster};

use crate::analytical_activation::{COORDINATOR, PEER_FOLLOWERS, PEER_SCRIBE};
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
/// non-null `keep`, nullable `val`, and non-null `event_time` for hourly
/// partitioning so two slices rewrite into two independent Forge files.
fn dict_group_schema() -> SchemaRef {
    timed_schema(&Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("keep", DataType::Boolean, false),
        Field::new("val", DataType::Utf8, true),
    ]))
}

/// Renamed-column schema proving typed lowering rather than column-name
/// matching: non-null `id`, non-null `active`, nullable `label`, and non-null
/// `event_time` for hourly partitioning.
fn renamed_dict_group_schema() -> SchemaRef {
    timed_schema(&Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("active", DataType::Boolean, false),
        Field::new("label", DataType::Utf8, true),
    ]))
}

/// Encodes one deterministic row for [`dict_group_schema`].
fn dict_group_row(event_time: &str, id: i64, keep: bool, val: Option<&str>) -> Vec<u8> {
    serde_json::json!({
        "id": id,
        "keep": keep,
        "val": val,
        "event_time": event_time,
    })
    .to_string()
    .into_bytes()
}

/// Encodes one deterministic row for [`renamed_dict_group_schema`].
fn renamed_dict_group_row(event_time: &str, id: i64, active: bool, label: Option<&str>) -> Vec<u8> {
    serde_json::json!({
        "id": id,
        "active": active,
        "label": label,
        "event_time": event_time,
    })
    .to_string()
    .into_bytes()
}

/// Builds File 1's two Scribe batches (`["A", "a"]` dictionary: batch 1 has
/// selected `A, a, NULL`; batch 2 has 4 unselected repeats so `NDV / rows <= 0.65`
/// and Forge's `SmallFiles` policy rewrites both files into one two-layer
/// compacted Vortex file).
fn slice_one_batches(renamed: bool, event_time: &str) -> [Vec<Vec<u8>>; 2] {
    let encode = |(id, keep, val)| {
        if renamed {
            renamed_dict_group_row(event_time, id, keep, val)
        } else {
            dict_group_row(event_time, id, keep, val)
        }
    };
    let selected = [
        (1_i64, true, Some("A")),
        (2, true, Some("a")),
        (3, true, None),
    ]
    .into_iter()
    .map(encode)
    .collect();
    let repeats = [
        (4_i64, false, Some("A")),
        (5, false, Some("A")),
        (6, false, Some("a")),
        (7, false, Some("a")),
    ]
    .into_iter()
    .map(encode)
    .collect();
    [selected, repeats]
}

/// Builds File 2's two Scribe batches (`["a", "b"]` dictionary: batch 1 has
/// selected `a, b`; batch 2 has 4 unselected repeats so `NDV / rows <= 0.65`
/// and Forge's `SmallFiles` policy rewrites both files into one two-layer
/// compacted Vortex file).
fn slice_two_batches(renamed: bool, event_time: &str) -> [Vec<Vec<u8>>; 2] {
    let encode = |(id, keep, val)| {
        if renamed {
            renamed_dict_group_row(event_time, id, keep, val)
        } else {
            dict_group_row(event_time, id, keep, val)
        }
    };
    let selected = [(8_i64, true, Some("a")), (9, true, Some("b"))]
        .into_iter()
        .map(encode)
        .collect();
    let repeats = [
        (10_i64, false, Some("a")),
        (11, false, Some("a")),
        (12, false, Some("b")),
        (13, false, Some("b")),
    ]
    .into_iter()
    .map(encode)
    .collect();
    [selected, repeats]
}

/// Registers one tenant-owned hourly-partitioned table with `schema`.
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
    register(server, tenant, table, fields, Some(timed_layout())).await
}

/// Writes two distinct hourly partitions of two Scribe batches each, promotes
/// all four sealed inputs, and waits for Forge to rewrite each partition into
/// one two-layer compacted Vortex file (`["A", "a"]` and `["a", "b"]`).
///
/// # Errors
///
/// Returns ingest, flush, promotion, or Forge rewrite errors.
#[expect(
    clippy::too_many_arguments,
    reason = "test fixture helper passing cluster, server, writer, and table identity"
)]
async fn write_and_rewrite_cross_slice_files(
    cluster: &WyrdTestCluster,
    server: &wyrd_testing::WyrdTestServer,
    rw: &wyrd_testing::bifrost::write::BifrostWriter,
    tenant: wyrd_spec::DataTenantId,
    table: &str,
    fqn: &str,
    schema: &SchemaRef,
    renamed: bool,
) -> Result<(), JourneyError> {
    for batch in slice_one_batches(renamed, "2026-10-06T00:00:01Z") {
        rw.write(fqn, schema, batch).await?;
        server.flush_bifrost().await?;
    }
    for batch in slice_two_batches(renamed, "2026-10-06T01:00:01Z") {
        rw.write(fqn, schema, batch).await?;
        server.flush_bifrost().await?;
    }
    compact_sealed_batch(cluster, tenant, table, 4).await?;
    await_rewrite(cluster, server, &[(BifrostNamespace::Bifrost, table)]).await?;
    Ok(())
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

/// One `(key, count, min_val)` row produced by dictionary-domain grouped queries.
type DictGroupRow = (Option<String>, i64, Option<String>);

/// Collects `(key, count, min_val)` rows across `batches` and sorts them for
/// unordered multiset comparison.
///
/// # Errors
///
/// Returns an error when any column type does not match `(Utf8, Int64, Utf8)`.
fn collect_sorted_group_rows(batches: &[RecordBatch]) -> Result<Vec<DictGroupRow>, JourneyError> {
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

/// Inspects every promoted compacted data file of `table` in Iceberg and
/// asserts that exactly two real sorted front-coded `DictLayout` files exist on
/// `col_name` with non-null dictionary orders `["A", "a"]` and `["a", "b"]`,
/// proving `"a"` has different local codes across slices and code `0` denotes
/// different values across slices.
///
/// # Errors
///
/// Returns an error if catalog loading, file reading, or Vortex dictionary
/// inspection fails, or if the persisted dictionaries do not match.
async fn assert_persisted_cross_slice_dictionaries(
    server: &wyrd_testing::WyrdTestServer,
    tenant: wyrd_spec::DataTenantId,
    table: &str,
    col_name: &str,
) -> Result<(), JourneyError> {
    let catalog = server
        .state()
        .bifrost_catalog()
        .ok_or("server missing Bifrost catalog")?
        .iceberg_catalog();
    let binding =
        TenantTableBinding::resolve((tenant, TableRef::new(BifrostNamespace::Bifrost, table)))?;
    let promoted = catalog.load_table(&binding.table_ident()).await?;
    let mut tasks = promoted.scan().select_all().build()?.plan_files().await?;
    let mut dicts: Vec<Vec<Option<String>>> = Vec::new();
    while let Some(task) = tasks.try_next().await? {
        let bytes = promoted
            .file_io()
            .new_input(&task.data_file_path)?
            .read()
            .await?;
        let values = inspect_persisted_vortex_dict_values(&bytes, col_name)
            .await
            .map_err(JourneyError::from)?;
        dicts.push(values);
    }
    assert_eq!(
        dicts.len(),
        2,
        "{table}: expected 2 compacted two-layer dictionary files, found {}",
        dicts.len()
    );
    let non_null_sets: Vec<Vec<&str>> = dicts
        .iter()
        .map(|d| d.iter().filter_map(Option::as_deref).collect())
        .collect();
    let (dict_aa, dict_ab) = if non_null_sets[0] == vec!["A", "a"] {
        (&dicts[0], &dicts[1])
    } else {
        (&dicts[1], &dicts[0])
    };
    let aa_non_null: Vec<&str> = dict_aa.iter().filter_map(Option::as_deref).collect();
    let ab_non_null: Vec<&str> = dict_ab.iter().filter_map(Option::as_deref).collect();
    assert_eq!(
        aa_non_null,
        vec!["A", "a"],
        "{table}: first compacted dictionary must be [\"A\", \"a\"] (full={dict_aa:?})"
    );
    assert_eq!(
        ab_non_null,
        vec!["a", "b"],
        "{table}: second compacted dictionary must be [\"a\", \"b\"] (full={dict_ab:?})"
    );
    let code_a_one = dict_aa
        .iter()
        .position(|v| v.as_deref() == Some("a"))
        .ok_or("\"a\" missing from [\"A\", \"a\"] dictionary")?;
    let code_a_two = dict_ab
        .iter()
        .position(|v| v.as_deref() == Some("a"))
        .ok_or("\"a\" missing from [\"a\", \"b\"] dictionary")?;
    assert_ne!(
        code_a_one, code_a_two,
        "{table}: \"a\" must have different local codes across slices ({code_a_one} vs {code_a_two})"
    );
    assert_ne!(
        dict_aa[0], dict_ab[0],
        "{table}: code 0 must denote different values across slices ({:?} vs {:?})",
        dict_aa[0], dict_ab[0]
    );
    Ok(())
}

/// Drives [`dictionary_group_cold_warm_and_renamed_typed_lowering`].
///
/// # Errors
///
/// Returns cluster, ingest, compaction, SDK, or telemetry errors.
async fn prove_cold_warm_and_renamed() -> Result<(), JourneyError> {
    let _work_diag = enable_work_diagnostics_for_test().await;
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

    // Two hourly partitions of 2 Scribe batches each -> Forge rewrites into 2
    // two-layer compacted Vortex files (["A", "a"] and ["a", "b"]).
    write_and_rewrite_cross_slice_files(
        &cluster, server, &rw, tenant, &table, &fqn, &schema, false,
    )
    .await?;
    assert_persisted_cross_slice_dictionaries(server, tenant, &table, "val").await?;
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
    write_and_rewrite_cross_slice_files(
        &cluster,
        server,
        &rw,
        tenant,
        &renamed_table,
        &renamed_fqn,
        &renamed_schema,
        true,
    )
    .await?;
    assert_persisted_cross_slice_dictionaries(server, tenant, &renamed_table, "label").await?;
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
/// Returns cluster, ingest, compaction, SDK, remote-work, or telemetry errors.
async fn prove_peer_cluster_follower() -> Result<(), JourneyError> {
    let _work_diag = enable_work_diagnostics_for_test().await;
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(
        BifrostClusterSpec::for_targets(&[
            ServerTarget::BifrostQuery,
            ServerTarget::BifrostQuery,
            ServerTarget::BifrostQuery,
            ServerTarget::BifrostIngest,
            ServerTarget::BifrostMaintenance,
        ]),
    )
    .await?;
    let tenant = cluster.data_tenant_id();
    let table = unique_table("dict_group_peer");
    let fqn = format!("bifrost.bifrost.{table}");
    let schema = dict_group_schema();
    let ingest = cluster.server(PEER_SCRIBE).ok_or("missing ingest pod")?;
    register_schema_table(ingest, tenant, &table, &schema).await?;
    let rw = writer_for_tenant(ingest, tenant, "dict-group-peer-writer").await?;

    // Write and Forge-rewrite two separate two-layer Vortex objects in distinct
    // hourly partitions so remote followers execute partial stages over real
    // distinct slice-local dictionaries (["A", "a"] vs ["a", "b"]).
    write_and_rewrite_cross_slice_files(
        &cluster, ingest, &rw, tenant, &table, &fqn, &schema, false,
    )
    .await?;
    assert_persisted_cross_slice_dictionaries(ingest, tenant, &table, "val").await?;
    cluster.refresh_oracle_snapshots().await?;

    let follower_leases_before: Vec<u64> = PEER_FOLLOWERS
        .iter()
        .map(|&idx| {
            let server = cluster.server(idx).ok_or("missing follower pod")?;
            Ok(server
                .state()
                .bifrost_query()
                .map_or((0, 0), |oracle| oracle.engine().graph_lease_counts())
                .0)
        })
        .collect::<Result<_, JourneyError>>()?;
    let peer_polls_before = wyrd_server::grpc::peer_body_polls();

    let telemetry = cluster.telemetry();
    let cp = telemetry.checkpoint()?;

    let coordinator = cluster
        .server(COORDINATOR)
        .ok_or("missing coordinator pod")?;
    let client = client(coordinator, "dict-group-peer-caller").await?;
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

    for (offset, &idx) in PEER_FOLLOWERS.iter().enumerate() {
        let server = cluster.server(idx).ok_or("missing follower pod")?;
        let activated = server
            .state()
            .bifrost_query()
            .map_or((0, 0), |oracle| oracle.engine().graph_lease_counts())
            .0;
        assert!(
            activated > follower_leases_before[offset],
            "follower {idx} must execute a remote graph lease (was {}, now {activated})",
            follower_leases_before[offset]
        );
    }
    assert!(
        wyrd_server::grpc::peer_body_polls() > peer_polls_before,
        "peer body polls must advance on distributed dictionary-group query"
    );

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
