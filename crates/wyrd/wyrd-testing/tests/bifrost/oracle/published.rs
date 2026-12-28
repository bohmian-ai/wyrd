//! Oracle journeys — published-cut governance: tenant-scoped reads, pruning,
//! bounded cancellation, and the process lifecycle failure.
//!
//! Module of the `oracle` binary; see `main.rs` for the capability it proves
//! and `support.rs` for the fixtures it shares.

use std::fmt::Display;
use std::sync::Arc;
use std::time::Duration;

use arrow::array::{Array, Int64Array};
use arrow::datatypes::{DataType, Field, Fields, Schema, SchemaRef, TimeUnit};
use arrow::record_batch::RecordBatch;
use bifrost_oracle::catalog::{TableRef, TenantTableBinding};
use bifrost_oracle::forge::ForgeConfig;
use bifrost_oracle::namespaces::BifrostNamespace;
use chrono::{DateTime, Utc};
use wyrd_client::WyrdClient;
use wyrd_runtime::Permission;
use wyrd_server_foundation::ServerTarget;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdProblem;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryClass, QueryParam};
use wyrd_spec::vala::error::BifrostError;
use wyrd_testing::WyrdTestServer;
use wyrd_testing::bifrost::canonical_signals::{Cell, Row, attributes, batch, spans};
use wyrd_testing::bifrost::telemetry::BifrostMetricKind;
use wyrd_testing::bifrost::{BifrostClusterSpec, ScribeCacheMode, WyrdTestCluster};

use crate::analytical_activation::{
    COORDINATOR, PEER_FOLLOWERS, PEER_SCRIBE, RemoteWork, sdk_code,
};
use crate::distributed::{FilterCase, expect_measure, run_case};
use crate::peer_cluster::PeerCluster;
use crate::support::*;

/// The published read path is governed end to end.
///
/// One fixture, several observations, each measured as a delta against a
/// checkpoint taken immediately before its phase. Together they state: tenants
/// read only their own rows, concurrent and repeated reads agree, every object
/// a query cannot need is excluded before its footer is read, and a stalled
/// backend ends in a terminal instead of a hang.
///
/// The cancellation observation runs against a separately bound server because
/// it needs `cancel_and_join_for_test` — a bound harness handle, not a cluster
/// pod — to cancel the process while a read is deliberately stalled.
///
/// # Panics
///
/// Panics when any phase's observation does not hold.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn published_cache_pruning_and_shutdown_are_production_governed() {
    prove_published_governance()
        .await
        .expect("the published governance journey holds");
}

/// Drives the seven published-governance observations in fixture order.
///
/// # Errors
///
/// Returns a client, Postgres, ingest, Forge-scheduling, telemetry, or
/// cluster-lifecycle error surfaced by any phase.
///
/// # Panics
///
/// Panics when a phase's observation does not hold: tenant-isolated reads,
/// pruning and storage-request counters, or settled shutdown reports.
async fn prove_published_governance() -> Result<(), JourneyError> {
    // Forge promotes each Scribe flush to Iceberg as soon as it is published
    // (REQ-002), but phases 1-3 and 5 observe hot objects. The pod's Forge
    // catalog is therefore wrapped in the production commit seam, and the
    // journey parks the first promotion commit before any write: promotion
    // runs inline on the coordinator's supervisor, so every later hint queues
    // behind the parked one and each published object stays hot until the
    // journey releases it. The parked supervisor skips its heartbeats, which
    // the 30 s leader term outlasts for these few-second phases.
    let cluster = WyrdTestCluster::start_spec_with_forge_config_and_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
        ForgeConfig::default(),
        false,
        true,
    )
    .await?;
    let promotion = cluster
        .commit_uncertainty_catalog()
        .ok_or("the pod wraps its Forge catalog in the commit seam")?;
    promotion.pause_before_commit();
    let server = cluster
        .server(0)
        .ok_or("the one-pod cluster runs one server")?;
    let owner_tenant = cluster.data_tenant_id();
    let neighbour_tenant = cluster.add_tenant("oracle-published-neighbour").await?;
    let table = unique_table("oracle_published");
    let fqn = format!("bifrost.bifrost.{table}");
    register_table(server, owner_tenant, &table).await?;
    register_table(server, neighbour_tenant, &table).await?;
    let owner = writer_for_tenant(server, owner_tenant, "published-owner").await?;
    let neighbour = writer_for_tenant(server, neighbour_tenant, "published-neighbour").await?;

    // 1. Tenant isolation. Two tenants publish under one logical table name;
    //    each public query must return its own rows and only its own rows.
    //    The owner's object holds two ids: a one-row object's footer bounds
    //    make every column a constant, which `DataFusion` answers without
    //    reading the column, and phase 1b proves scanned bytes.
    owner
        .write(
            &fqn,
            &journey_schema(),
            [journey_row(1, "row-1"), journey_row(6, "row-6")],
        )
        .await?;
    neighbour
        .write(&fqn, &journey_schema(), [journey_row(2, "row-2")])
        .await?;
    server.flush_bifrost().await?;
    cluster.refresh_oracle_snapshots().await?;
    let owner_rows = query_ids(owner.client(), &fqn, None).await?;
    let neighbour_rows = query_ids(neighbour.client(), &fqn, None).await?;
    assert_eq!(
        owner_rows,
        vec![1, 6],
        "the owning tenant reads only its rows"
    );
    assert_eq!(
        neighbour_rows,
        vec![2],
        "the neighbouring tenant reads only its row"
    );

    // 1b. Query stream telemetry. The same owner query is held open after its
    //     first batch, so request opening and stream completion are observed
    //     as the two separate production facts they are.
    prove_query_stream_telemetry(&cluster, server, owner.client(), &fqn, owner_tenant, &table)
        .await?;

    // 2. Concurrent and repeated reads. A second object is published; two
    //    concurrent identical queries and a repeat must read the same exact
    //    rows. The `wyrd_ingested_at` floor excludes the phase-1 object
    //    before its footer. Scribe stamps `wyrd_ingested_at` from PostgreSQL,
    //    so the floor is read from that same clock.
    let since_phase_one: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&cluster.pg_fixture().superuser_pool()?)
        .await?;
    owner
        .write(&fqn, &journey_schema(), [journey_row(3, "row-3")])
        .await?;
    server.flush_bifrost().await?;
    cluster.refresh_oracle_snapshots().await?;
    let (first_rows, second_rows) = tokio::try_join!(
        query_ids(owner.client(), &fqn, Some(since_phase_one)),
        query_ids(owner.client(), &fqn, Some(since_phase_one)),
    )?;
    assert_eq!(
        first_rows,
        vec![3],
        "the floor admits exactly the new object"
    );
    assert_eq!(
        second_rows, first_rows,
        "two concurrent callers of one identity read the same exact rows"
    );
    let repeated = query_ids(owner.client(), &fqn, Some(since_phase_one)).await?;
    assert_eq!(
        repeated, first_rows,
        "a repeated read returns the same exact rows"
    );

    // 3. A third object adds its rows beside the retained one.
    owner
        .write(&fqn, &journey_schema(), [journey_row(4, "row-4")])
        .await?;
    server.flush_bifrost().await?;
    cluster.refresh_oracle_snapshots().await?;
    let combined = query_ids(owner.client(), &fqn, Some(since_phase_one)).await?;
    assert_eq!(
        combined,
        vec![3, 4],
        "both admitted objects contribute rows"
    );

    // 4. Hot to Iceberg authority transition. The same rows must survive the
    //    move to snapshot authority exactly: no duplicate, no omission.
    //    The parked promotion is released to commit, the hints queued behind
    //    it follow, and the requested passes below promote any remaining debt.
    let before_promotion = query_ids(owner.client(), &fqn, None).await?;
    tokio::time::timeout(Duration::from_secs(30), promotion.wait_for_before_commit())
        .await
        .map_err(|_| "the first promotion never reached the parked commit")?;
    promotion.release_paused_before_commit();
    compact_sealed_batch(&cluster, owner_tenant, &table, 3).await?;
    cluster.refresh_oracle_snapshots().await?;
    let after_promotion = query_ids(owner.client(), &fqn, None).await?;
    assert_eq!(
        after_promotion, before_promotion,
        "promotion changes which leaf serves a row, never which rows exist"
    );

    // 5. Pre-footer pruning. One hot object and one current-snapshot object
    //    both declare bounds disjoint from the queried interval, so both are
    //    excluded before any footer is opened. Promotion is parked again so
    //    the new object stays hot; the parked commit is drained, unsettled,
    //    by the production shutdown in phase 7.
    promotion.pause_before_commit();
    owner
        .write(&fqn, &journey_schema(), [journey_row(5, "row-5")])
        .await?;
    server.flush_bifrost().await?;
    tokio::time::timeout(Duration::from_secs(30), promotion.wait_for_before_commit())
        .await
        .map_err(|_| "the new object's promotion never reached the parked commit")?;
    cluster.refresh_oracle_snapshots().await?;
    let (compacted, hot) = file_tier_counts(&cluster, owner_tenant, &table).await?;
    assert!(
        compacted > 0 && hot > 0,
        "the pruning phase needs both source variants present, saw {compacted} compacted \
         and {hot} hot"
    );
    let reads_before = server.object_reads_for_test().ranged_reads();
    let empty = query_ids_between(
        owner.client(),
        &fqn,
        "1970-01-01T00:00:00Z",
        "1970-01-02T00:00:00Z",
    )
    .await?;
    assert!(
        empty.is_empty(),
        "an interval no object overlaps returns exactly no rows, got {empty:?}"
    );
    assert_eq!(
        server.object_reads_for_test().ranged_reads(),
        reads_before,
        "an excluded object's footer is never read"
    );

    // 7. Production teardown drains the parked promotion commit.
    cluster.shutdown_and_inspect().await?;

    // 6. Unavailable backend cancellation. A governed read is stalled at the
    //    barrier, the process is cancelled
    //    underneath it, and the read must end in a stable terminal — never in
    //    rows, and never in a hang.
    prove_cancelled_read_terminates().await
}

/// Stalls one governed read, cancels the process under it, and reconciles.
///
/// # Errors
///
/// Returns a client, ingest, or lifecycle error, and a descriptive error when
/// the stalled read is not reached, does not terminate, or returns rows.
///
/// # Panics
///
/// Panics when the read cancelled under the stalled backend returns rows
/// instead of an error.
async fn prove_cancelled_read_terminates() -> Result<(), JourneyError> {
    let mut server = WyrdTestServer::builder()
        .with_shutdown_drain_for_test(CANCELLED_READ_DRAIN)
        .start_bound()
        .await
        .map_err(|error| format!("the bound production server starts: {error}"))?;
    let tenant = server.data_tenant_id();
    let table = unique_table("oracle_cancelled");
    let fqn = format!("bifrost.bifrost.{table}");
    register_table(&server, tenant, &table).await?;
    let reader = writer(&server, "cancelled-reader").await?;
    reader
        .write(&fqn, &journey_schema(), [journey_row(1, "row-1")])
        .await?;
    server.flush_bifrost().await?;

    let barrier = server.object_reads_for_test().arm_stall();
    let stalled = tokio::spawn({
        let client = reader.client().clone();
        let fqn = fqn.clone();
        async move { query_ids(&client, &fqn, None).await }
    });
    tokio::time::timeout(Duration::from_secs(30), barrier.wait_until_reached())
        .await
        .map_err(|_| "the read never reached the storage barrier")?;

    let _ = server.cancel_and_join_for_test().await;
    barrier.release();
    let outcome = tokio::time::timeout(Duration::from_mins(1), stalled)
        .await
        .map_err(|_| "a cancelled read must terminate, not hang")??;
    assert!(
        outcome.is_err(),
        "a read cancelled under an unavailable backend must not return rows, got {outcome:?}"
    );

    server
        .shutdown()
        .await
        .map_err(|error| format!("the harness releases its fixtures: {error}"))?;
    Ok(())
}

/// Shutdown budget the cancellation phase binds its server with.
///
/// The stalled read is released only once `cancel_and_join_for_test` returns,
/// and that join necessarily consumes the whole drain budget: the barrier holds
/// the one governed request the drain is waiting on. The production default is
/// sized for the verification runtime's own in-flight drain and exceeds an
/// Oracle query's first-batch timeout, so a server bound with it would let this
/// query reach its own deadline mid-drain — ending the read on a timeout rather
/// than on the cancellation this phase exists to observe. A budget inside the
/// query timeout keeps cancellation the cause of the terminal.
const CANCELLED_READ_DRAIN: Duration = Duration::from_secs(15);

/// A read stalled during physical planning's cold footer fetch ends at the
/// query deadline, for a `SELECT` and both of its explanations; a cancelled
/// analysis fails and cleans up.
///
/// Physical planning reads cold file metadata: for every Iceberg-published file
/// it keeps, the Oracle provider (`OracleTableProvider::cache_footers`) loads
/// the Vortex footer into the node's metadata cache before execution starts
/// (so `EXPLAIN` plans physically too, without executing the underlying
/// `SELECT`, and `EXPLAIN ANALYZE` plans before it executes). With that cache
/// enabled and cold, the first query's first ranged read is that planning
/// footer fetch; holding it must not hold the query past its deadline.
///
/// # Panics
///
/// Panics when the stalled query does not end in `QueryTimeout`.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn footer_read_stall_ends_at_query_deadline() {
    prove_footer_read_stall_times_out()
        .await
        .expect("a stalled footer read ends at the query deadline");
}

/// Stalls the first cold planning footer read and requires a `QueryTimeout`,
/// for the `SELECT` and both of its explanations (`EXPLAIN` and
/// `EXPLAIN ANALYZE`), then cancels a running analysis.
///
/// Each statement reads its own table, written, promoted to Iceberg and
/// pinned, so each plans one published file whose Vortex footer is not yet
/// cached. The stall is held until the query has ended, so only the deadline
/// can end it; an outer bound turns a hang into a failure instead of a stuck
/// lane. A last analysis, its footer already cached, is held at its data read
/// after admission, found through the public running list and cancelled
/// through the public operation: it must fail rather than return a plan, and
/// release every query resource.
///
/// # Errors
///
/// Returns a client, ingest, Forge, or lifecycle error, and a descriptive error
/// when the stall is not reached, a query hangs, settles, or fails with any
/// problem other than the expected one.
async fn prove_footer_read_stall_times_out() -> Result<(), JourneyError> {
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
    )
    .await?;
    let server = cluster
        .server(0)
        .ok_or("the one-pod cluster runs one server")?;
    let tenant = cluster.data_tenant_id();
    let reader = writer(server, "footer-stall-reader").await?;
    for explain in ["", "EXPLAIN ", "EXPLAIN ANALYZE "] {
        let table = unique_table("oracle_footer_stall");
        let fqn = format!("bifrost.bifrost.{table}");
        register_table(server, tenant, &table).await?;
        reader
            .write(&fqn, &journey_schema(), [journey_row(1, "row-1")])
            .await?;
        server.flush_bifrost().await?;
        compact_sealed_batch(&cluster, tenant, &table, 1).await?;
        cluster.refresh_oracle_snapshots().await?;

        let stall = server.object_reads_for_test().arm_stall();
        let sql = format!("{explain}SELECT id FROM {fqn}");
        let query = tokio::spawn({
            let client = reader.client().clone();
            let sql = sql.clone();
            async move {
                let mut stream = wyrd_client::Bifrost::query_only(&client)
                    .query(&BifrostQueryRequest {
                        sql,
                        deadline_ms: Some(FOOTER_STALL_DEADLINE_MS),
                        params: Vec::new(),
                        profile: false,
                        row_limit: None,
                    })
                    .await?;
                while stream.next_batch().await?.is_some() {}
                Ok::<_, wyrd_client::bifrost::BifrostClientError>(())
            }
        });
        tokio::time::timeout(Duration::from_secs(30), stall.wait_until_reached())
            .await
            .map_err(|_| format!("{sql} never reached the footer read"))?;
        let outcome = tokio::time::timeout(Duration::from_secs(60), query)
            .await
            .map_err(|_| {
                format!("{sql} stalled at its footer read must end at its deadline, not hang")
            })??;
        let code = match &outcome {
            Err(error) => sdk_code(error),
            Ok(()) => return Err(format!("{sql} stalled at its footer read settled").into()),
        };
        if code != "WYRD_VALA_504_QUERY_TIMEOUT" {
            return Err(
                format!("{sql} stalled at its footer read failed as {code}: {outcome:?}").into(),
            );
        }
        stall.release();
    }

    // A cancelled analysis ends as a failure and releases what it held.
    // Its object holds two ids, so the analysis must read the `id` column:
    // a one-row object's footer bounds make it a constant, read from no
    // storage at all.
    let table = unique_table("oracle_cancelled_analysis");
    let fqn = format!("bifrost.bifrost.{table}");
    register_table(server, tenant, &table).await?;
    // Write enough incompressible rows (> 64 KiB compressed) so warming the
    // footer and `id` below leaves the `label` data segment uncached, ensuring
    // the analysis stalls on a real post-admission data read.
    let mix = |mut x: u64| {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    };
    let wide_rows: Vec<Vec<u8>> = (1_i64..=3_000)
        .map(|id| {
            let base = u64::try_from(id).unwrap_or(0);
            let label = format!(
                "{:016x}{:016x}{:016x}{:016x}",
                mix(base),
                mix(base.wrapping_mul(3).wrapping_add(1)),
                mix(base.wrapping_mul(7).wrapping_add(2)),
                mix(base.wrapping_mul(11).wrapping_add(3)),
            );
            journey_row(id, &label)
        })
        .collect();
    reader.write(&fqn, &journey_schema(), wide_rows).await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 1).await?;
    cluster.refresh_oracle_snapshots().await?;
    // A first read caches the file's footer and `id`, so the held read below is
    // the analysis's uncached `label` data read after admission, where it is
    // listed as running.
    run_bound(reader.client(), &format!("SELECT id FROM {fqn}"), &[]).await?;
    let barrier = server.object_reads_for_test().arm_stall();
    let analysis = tokio::spawn({
        let client = reader.client().clone();
        let sql = format!("EXPLAIN ANALYZE SELECT filter_key FROM {fqn}");
        async move {
            let mut stream = wyrd_client::Bifrost::query_only(&client)
                .query(&BifrostQueryRequest {
                    sql,
                    deadline_ms: Some(30_000),
                    params: Vec::new(),
                    profile: false,
                    row_limit: None,
                })
                .await?;
            let mut plans = 0_usize;
            while let Some(batch) = stream.next_batch().await? {
                plans += batch.num_rows();
            }
            Ok::<_, wyrd_client::bifrost::BifrostClientError>(plans)
        }
    });
    tokio::time::timeout(Duration::from_secs(30), barrier.wait_until_reached())
        .await
        .map_err(|_| "the analysis never reached its scan")?;
    // An analysis sends nothing until it has executed, so its id comes from
    // the public list of running queries. Poll briefly in case a background
    // Forge read reached the shared object-store barrier just ahead of the
    // analysis's admission.
    let query = wyrd_client::Bifrost::query_only(reader.client());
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
    .map_err(|_| "expected only the held analysis running, saw []")??;
    let request_id = held.request_id.clone();
    query.cancel(&request_id).await?;
    barrier.release();
    let ended = tokio::time::timeout(Duration::from_secs(30), analysis)
        .await
        .map_err(|_| "a cancelled analysis must end, not hang")??;
    match ended {
        Err(error) if sdk_code(&error) == CANCELLED_QUERY_CODE => {}
        Err(error) => return Err(format!("the cancelled analysis failed as {error}").into()),
        Ok(plans) => {
            return Err(format!("the cancelled analysis returned {plans} plan rows").into());
        }
    }
    // Settlement removes it from the running list and returns its admission
    // grant and governed memory.
    wait_inspection(server, |inspection| {
        inspection.active_queries == 0 && inspection.reserved_memory_bytes == 0
    })
    .await?;
    let running = query.running().await?;
    if !running.is_empty() {
        return Err(format!("the cancelled analysis is still running: {running:?}").into());
    }
    cluster.shutdown().await?;
    Ok(())
}

/// Stable error code of a stream cancelled through the public operation: the
/// stream settles a failure terminal, never a cancellation-specific code.
const CANCELLED_QUERY_CODE: &str = "WYRD_VALA_500_QUERY_EXECUTION_FAILED";

/// Deadline of the query whose footer read is stalled, well inside the
/// journey's outer bound.
const FOOTER_STALL_DEADLINE_MS: i64 = 2_000;

/// Gate and Oracle families the query-stream windows print as evidence.
const QUERY_STREAM_FAMILIES: [&str; 11] = [
    "bifrost_gate_requests_total",
    "bifrost_gate_query_streams_total",
    "bifrost_gate_query_stream_duration_seconds",
    "bifrost_gate_active_streams",
    "oracle_queries_active",
    "oracle_queries_queued",
    "oracle_admission_total",
    "oracle_query_duration_seconds",
    "oracle_query_files_scanned_total",
    "oracle_query_bytes_scanned_total",
    "oracle_query_rows_total",
];

/// Families retired as zero-only, duplicate, or telemetry-only work.
///
/// A sample of any of these in a real query window means a deleted emitter
/// came back: the production HPA and query report read
/// `oracle_query_duration_seconds`, and the rest never described real work.
const RETIRED_QUERY_FAMILIES: [&str; 6] = [
    "bifrost_query_duration_seconds",
    "oracle_tenant_budget_pressure",
    "oracle_query_spill_bytes_total",
    "oracle_query_spill_files_total",
    "oracle_query_logical_bytes_selected_total",
    "bifrost_oracle_analytical_exchanges_active",
];

/// Proves the Gate request, Gate stream, and Oracle query facts of one query.
///
/// The query is parked after its first batch frame, so the window taken while
/// it is parked shows the request opened successfully and no stream terminal
/// exists yet. The window taken after the client reads the terminal shows
/// exactly one successful stream and one Oracle execution, nested inside the
/// server-edge interval, which is itself inside the client's own clock. The
/// trace must be one causal story: the dispatch span is a child of the stream
/// span, and the Oracle stream span shares its trace and ends inside it.
///
/// # Errors
/// Returns a client, park, Postgres, or telemetry error.
///
/// # Panics
/// Panics when an emitted fact disagrees with the stream the client observed.
async fn prove_query_stream_telemetry(
    cluster: &WyrdTestCluster,
    server: &WyrdTestServer,
    client: &WyrdClient,
    fqn: &str,
    tenant: DataTenantId,
    table: &str,
) -> Result<(), JourneyError> {
    let telemetry = cluster.telemetry();
    let opened_window = telemetry.checkpoint()?;
    let final_window = telemetry.checkpoint()?;
    let park = server.park_next_query_after_rows()?;
    let client_clock = std::time::Instant::now();
    let mut stream = wyrd_client::Bifrost::query_only(client)
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql: format!("SELECT id FROM {fqn} ORDER BY id"),
            deadline_ms: None,
            profile: false,
            row_limit: None,
        })
        .await?;
    tokio::time::timeout(Duration::from_secs(30), park.wait_entered())
        .await
        .map_err(|_| "the query never parked after its first batch")?;

    let opened = telemetry.delta_since(&opened_window)?;
    eprintln!(
        "evidence query_opened client_rows_read=0 parked=true samples: {}",
        opened.evidence(&QUERY_STREAM_FAMILIES)
    );
    assert_eq!(
        metric_value(
            &opened,
            "bifrost_gate_requests_total",
            BifrostMetricKind::Counter,
            &[("operation", "query"), ("outcome", "success")],
        ),
        1.0,
        "an opened stream is one successful Gate query request"
    );
    assert_eq!(
        metric_value(
            &opened,
            "bifrost_gate_query_streams_total",
            BifrostMetricKind::Counter,
            &[],
        ),
        0.0,
        "an open, unconsumed stream has no terminal outcome yet"
    );
    assert_eq!(
        metric_value(
            &opened,
            "bifrost_gate_query_stream_duration_seconds",
            BifrostMetricKind::HistogramCount,
            &[],
        ),
        0.0,
        "an open stream has no server-edge duration yet"
    );
    let active: f64 = opened
        .gauge_final
        .iter()
        .filter(|sample| {
            sample.family == "oracle_queries_active"
                && sample.labels.get("class").map(String::as_str) == Some("interactive")
        })
        .map(|sample| sample.value)
        .sum();
    assert_eq!(
        active, 1.0,
        "the parked admitted query is the one active query"
    );
    assert!(
        !opened.spans.iter().any(|span| {
            span.name == "bifrost.gate.query.stream" || span.name == "bifrost.oracle.stream"
        }),
        "no query operation span closes while its stream is still open"
    );

    park.resume();
    let mut ids = Vec::new();
    while let Some(batch) = stream.next_batch().await? {
        let column = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or("the leading projected column is not Int64")?;
        ids.extend(column.iter().flatten());
    }
    stream.terminal().ok_or("query terminal missing")?;
    let client_elapsed = client_clock.elapsed().as_secs_f64();
    drop(stream);
    assert_eq!(
        ids,
        vec![1, 6],
        "the parked query returns the owner's exact rows"
    );
    wait_for_spans(
        telemetry,
        &final_window,
        &["bifrost.gate.query.stream", "bifrost.oracle.stream"],
    )
    .await?;

    let finished = telemetry.delta_since(&final_window)?;
    for outcome in ["success", "degraded", "rejected", "failed", "cancelled"] {
        let expected = if outcome == "success" { 1.0 } else { 0.0 };
        assert_eq!(
            metric_value(
                &finished,
                "bifrost_gate_query_streams_total",
                BifrostMetricKind::Counter,
                &[("outcome", outcome)],
            ),
            expected,
            "one consumed stream is exactly one {outcome} terminal when expected"
        );
    }
    let gate_count = metric_value(
        &finished,
        "bifrost_gate_query_stream_duration_seconds",
        BifrostMetricKind::HistogramCount,
        &[("outcome", "success")],
    );
    let gate_seconds = metric_value(
        &finished,
        "bifrost_gate_query_stream_duration_seconds",
        BifrostMetricKind::HistogramSum,
        &[("outcome", "success")],
    );
    let oracle_count = metric_value(
        &finished,
        "oracle_query_duration_seconds",
        BifrostMetricKind::HistogramCount,
        &[("class", "interactive"), ("outcome", "success")],
    );
    let oracle_seconds = metric_value(
        &finished,
        "oracle_query_duration_seconds",
        BifrostMetricKind::HistogramSum,
        &[("class", "interactive"), ("outcome", "success")],
    );
    assert_eq!(
        gate_count, 1.0,
        "one server-edge stream duration observation"
    );
    assert_eq!(
        oracle_count, 1.0,
        "one Oracle execution duration observation"
    );
    assert!(
        oracle_seconds <= gate_seconds && gate_seconds <= client_elapsed,
        "Oracle work ({oracle_seconds}s) starts after the Gate stream ({gate_seconds}s), \
         which the client clock ({client_elapsed}s) contains"
    );

    let (compacted, hot) = file_tier_counts(cluster, tenant, table).await?;
    let files = metric_value(
        &finished,
        "oracle_query_files_scanned_total",
        BifrostMetricKind::Counter,
        &[("class", "interactive")],
    );
    let bytes = metric_value(
        &finished,
        "oracle_query_bytes_scanned_total",
        BifrostMetricKind::Counter,
        &[("class", "interactive")],
    );
    assert_eq!(
        files,
        f64::from(u32::try_from(compacted + hot)?),
        "scanned files are the published objects the plan actually read"
    );
    assert!(bytes > 0.0, "a read of a published object scans its bytes");
    eprintln!(
        "evidence query_finished client_rows={} client_elapsed_seconds={client_elapsed} \
         published_objects={} samples: {}",
        ids.len(),
        compacted + hot,
        finished.evidence(&QUERY_STREAM_FAMILIES)
    );

    for family in RETIRED_QUERY_FAMILIES {
        assert!(
            !finished
                .metrics
                .iter()
                .chain(&finished.gauge_final)
                .any(|sample| sample.family == family && sample.value != 0.0),
            "retired family {family} must not be emitted"
        );
    }
    assert_eq!(
        metric_value(
            &finished,
            "oracle_query_profiles_total",
            BifrostMetricKind::Counter,
            &[],
        ),
        1.0,
        "one query emits one profile once its stream settles"
    );
    for event in [
        "Oracle.cut_read",
        "DataSourceExec.time_elapsed_scanning_total",
    ] {
        assert!(
            metric_value(
                &finished,
                "oracle_query_profile_nanoseconds_total",
                BifrostMetricKind::Counter,
                &[("event", event)],
            ) > 0.0,
            "the profile times {event}"
        );
    }

    let span = |name: &str| {
        finished
            .spans
            .iter()
            .filter(|span| span.name == name)
            .collect::<Vec<_>>()
    };
    let gate_streams = span("bifrost.gate.query.stream");
    let [gate_stream] = gate_streams.as_slice() else {
        panic!("one query has one Gate stream span, saw {gate_streams:?}");
    };
    assert_eq!(
        gate_stream.attributes.get("outcome").map(String::as_str),
        Some("success")
    );
    let dispatches = span("bifrost.gate.query");
    assert!(
        dispatches
            .iter()
            .any(|dispatch| dispatch.parent_span_id == gate_stream.span_id),
        "dispatch is causal child work of the client-facing stream"
    );
    let oracle_streams = span("bifrost.oracle.stream");
    let [oracle_stream] = oracle_streams.as_slice() else {
        panic!("one query has one Oracle stream span, saw {oracle_streams:?}");
    };
    assert_eq!(oracle_stream.trace_id, gate_stream.trace_id);
    assert_eq!(
        oracle_stream.attributes.get("outcome").map(String::as_str),
        Some("success")
    );
    for fact in ["rows_scanned", "bytes_scanned"] {
        let scanned = oracle_stream
            .attributes
            .get(fact)
            .and_then(|value| value.parse::<u64>().ok());
        assert!(
            scanned.is_some_and(|scanned| scanned > 0),
            "the published scan reports its executed-plan {fact} on its trace, saw {scanned:?}"
        );
    }
    assert!(
        oracle_stream.duration_nanos <= gate_stream.duration_nanos,
        "Oracle stream work ends inside the Gate stream lifetime"
    );
    for span in finished
        .spans
        .iter()
        .filter(|span| span.trace_id == gate_stream.trace_id)
    {
        eprintln!(
            "evidence query_trace trace={} span={} parent={} name={} duration_nanos={} outcome={:?}",
            span.trace_id,
            span.span_id,
            span.parent_span_id,
            span.name,
            span.duration_nanos,
            span.attributes.get("outcome")
        );
    }
    Ok(())
}

/// Reads one table's `id` column, optionally floored on `wyrd_ingested_at`.
///
/// Every journey table here declares no time column, so `wyrd_ingested_at`
/// is the time column its partitions and object bounds follow. The floor is
/// what lets a phase name exactly one object: an object whose
/// declared bounds end before it is excluded before its footer is opened.
///
/// # Errors
/// Returns a client or Arrow error, and an error when the stream carries no
/// terminal or emits a batch whose leading column is not a non-null `Int64`.
async fn query_ids(
    client: &WyrdClient,
    table: &str,
    since: Option<DateTime<Utc>>,
) -> Result<Vec<i64>, JourneyError> {
    let filter = since.map_or_else(String::new, |floor| {
        format!(
            " WHERE wyrd_ingested_at >= TIMESTAMP '{}'",
            floor.format("%Y-%m-%d %H:%M:%S%.6f")
        )
    });
    collect_ids(
        client,
        format!("SELECT id FROM {table}{filter} ORDER BY id"),
    )
    .await
}

/// Reads one table's `id` column inside a closed `wyrd_ingested_at` interval.
///
/// # Errors
/// Returns the same failures as [`query_ids`].
async fn query_ids_between(
    client: &WyrdClient,
    table: &str,
    lower: &str,
    upper: &str,
) -> Result<Vec<i64>, JourneyError> {
    let lower = DateTime::parse_from_rfc3339(lower)?.naive_utc();
    let upper = DateTime::parse_from_rfc3339(upper)?.naive_utc();
    collect_ids(
        client,
        format!(
            "SELECT id FROM {table} WHERE wyrd_ingested_at >= TIMESTAMP '{lower}' \
             AND wyrd_ingested_at <= TIMESTAMP '{upper}' ORDER BY id"
        ),
    )
    .await
}

/// Drains one public query stream into its `id` column, in stream order.
///
/// # Errors
/// Returns a client or Arrow error, and an error when the stream carries no
/// terminal frame or a leading column that is not a non-null `Int64`.
async fn collect_ids(client: &WyrdClient, sql: String) -> Result<Vec<i64>, JourneyError> {
    let mut stream = wyrd_client::Bifrost::query_only(client)
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql,
            deadline_ms: None,
            profile: false,
            row_limit: None,
        })
        .await?;
    let mut ids = Vec::new();
    while let Some(batch) = stream.next_batch().await? {
        let column = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or("the leading projected column is not Int64")?;
        for index in 0..column.len() {
            if column.is_null(index) {
                return Err("the journey writes no null ids".into());
            }
            ids.push(column.value(index));
        }
    }
    stream.terminal().ok_or("query terminal missing")?;
    Ok(ids)
}

/// An already-expired process drain reports the lifecycle failure.
///
/// The branch under test is the one a real pod takes when its supervisor drain
/// consumed the whole budget: production must not treat "no time left" as a
/// clean teardown, so the join returns the exact stable lifecycle failure.
///
/// # Panics
///
/// Panics when the bound server does not start, or when the join returns a
/// successful report or a different failure.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn expired_process_shutdown_returns_failure() {
    let mut server = WyrdTestServer::builder()
        .with_shutdown_drain_for_test(Duration::ZERO)
        .start_bound()
        .await
        .expect("the bound production server starts");

    let failure = server
        .cancel_and_join_for_test()
        .await
        .expect_err("an already-expired drain must not report a successful shutdown");
    let rendered = format!("{failure:?}");
    assert!(
        rendered.contains("Bifrost shutdown deadline elapsed before role drain"),
        "the expired branch must project its stable lifecycle failure, got {rendered}"
    );

    server
        .shutdown()
        .await
        .expect("the harness releases its fixtures");
}

/// One Variant value per fixture row, built from the row's own `filter_key`.
///
/// Deriving the document from a column keeps every Variant expression a
/// per-row computation the planner cannot fold to a constant, so it runs in
/// whichever session executes the scan: the leader for an Interactive query
/// and every worker for an Analytical one.
const ROW_VARIANT: &str = "parse_json('{\"k\":\"' || filter_key || \
     '\",\"n\":9007199254740993,\"o\":{\"a\":[1,\"x\",null]}}')";

/// Every production Oracle session exposes `DataFusion`'s Variant SQL.
///
/// One four-pod topology runs the same operator and function matrix through
/// the Interactive leader session and through an Analytical graph whose stages
/// round-trip the distributed plan to both followers, so each session decodes
/// and executes the Variant functions itself. Invalid `parse_json` text is the
/// generic query execution failure on both paths, before the first batch or
/// after a delivered one, while `try_parse_json` is null, and a Variant read
/// of a sensitive gateway payload is refused before any remote work.
///
/// # Panics
///
/// Panics when any session diverges from the Variant contract.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn variant_sql_registry_covers_every_session() {
    prove_variant_sql_sessions()
        .await
        .expect("Variant SQL session journey");
}

/// Drives the Variant matrix through every session of one peer topology.
///
/// # Errors
///
/// Returns the first claim that broke.
///
/// # Panics
///
/// Panics when the remote-work snapshot holds fewer lease counts than the
/// topology has followers.
async fn prove_variant_sql_sessions() -> Result<(), JourneyError> {
    let cluster = PeerCluster::start_with_slots(&[
        (ServerTarget::BifrostQuery, Some(2)),
        (ServerTarget::BifrostQuery, Some(2)),
        (ServerTarget::BifrostQuery, Some(2)),
        (ServerTarget::BifrostIngest, None),
    ])
    .await?;
    let suffix = uuid::Uuid::now_v7().simple();
    // Two published objects give the grouped statement remote work to
    // distribute; one object keeps the filtered read a leader-only leaf.
    let table = format!("variant_sql_{suffix}");
    cluster.register_table(PEER_SCRIBE, &table).await?;
    cluster.ingest_rows(PEER_SCRIBE, &table, 0, 12, 3).await?;
    cluster.ingest_rows(PEER_SCRIBE, &table, 0, 12, 3).await?;
    let ui_table = format!("variant_sql_ui_{suffix}");
    cluster.register_table(PEER_SCRIBE, &ui_table).await?;
    cluster
        .ingest_rows(PEER_SCRIBE, &ui_table, 0, 12, 3)
        .await?;
    let coordinator = cluster.server(COORDINATOR)?;
    coordinator
        .ensure_builtin_table_for_test(cluster.tenant(), "gateway", "calls")
        .await?;
    cluster.refresh_snapshots().await?;

    let api_key = cluster
        .provision_public_api_key("variant-sql-caller")
        .await?;
    let client = public_client(coordinator, &api_key)?;

    // Interactive: the leader session plans and executes every operator,
    // including a residual Variant predicate and exact Struct access.
    let (path, rows) = run_rows(
        &client,
        &format!(
            "SELECT {ROW_VARIANT} ->> 'k' AS k, \
             CAST({ROW_VARIANT} ->> 'n' AS BIGINT) AS n, \
             to_json({ROW_VARIANT} -> 'o') AS o, to_json({ROW_VARIANT}) AS root, \
             named_struct('m', filter_key)['m'] AS s, \
             try_parse_json('{{bad') IS NULL AS lenient \
             FROM bifrost.bifrost.{ui_table} WHERE ({ROW_VARIANT} ->> 'k') = 'group_0' ORDER BY id"
        ),
    )
    .await?;
    expect_path("Interactive matrix", path, QueryClass::Interactive)?;
    let expected = [
        "group_0",
        "9007199254740993",
        r#"{"a":[1,"x",null]}"#,
        r#"{"k":"group_0","n":9007199254740993,"o":{"a":[1,"x",null]}}"#,
        "group_0",
        "true",
    ]
    .map(str::to_owned)
    .to_vec();
    if rows != vec![expected; 4] {
        return Err(format!("the Interactive Variant matrix returned {rows:?}").into());
    }

    // Analytical: both followers decode the distributed plan, so the Variant
    // UDFs resolve in their worker sessions, not only on the leader.
    let remote_before = RemoteWork::observe(&cluster)?;
    let (path, rows) = run_rows(
        &client,
        &format!(
            "SELECT {ROW_VARIANT} ->> 'k' AS k, COUNT(*) AS matched, \
             MAX(to_json({ROW_VARIANT} -> 'o')) AS o \
             FROM bifrost.bifrost.{table} WHERE ({ROW_VARIANT} ->> 'n') IS NOT NULL \
             GROUP BY 1 ORDER BY 1"
        ),
    )
    .await?;
    expect_path("Analytical matrix", path, QueryClass::Analytical)?;
    remote_before.expect_advanced(&cluster, "Analytical Variant matrix")?;
    let expected: Vec<Vec<String>> = (0..3)
        .map(|group| {
            vec![
                format!("group_{group}"),
                "8".to_owned(),
                r#"{"a":[1,"x",null]}"#.to_owned(),
            ]
        })
        .collect();
    if rows != expected {
        return Err(format!("the Analytical Variant matrix returned {rows:?}").into());
    }

    // Invalid text is the generic execution failure whichever session meets
    // it, before any batch or after a valid one, and the whole result is
    // refused.
    let invalid_json =
        wyrd_spec::error::WyrdError::from(BifrostError::QueryExecutionFailed).problem();
    for (case, sql) in [
        (
            "Interactive invalid JSON",
            format!(
                "SELECT parse_json('{{bad' || filter_key) AS v FROM bifrost.bifrost.{ui_table}"
            ),
        ),
        (
            "Analytical invalid JSON",
            format!(
                "SELECT parse_json('{{bad' || filter_key) ->> 'k' AS k, COUNT(*) AS matched \
                 FROM bifrost.bifrost.{table} GROUP BY 1"
            ),
        ),
    ] {
        match run_rows(&client, &sql).await {
            Err(error) => {
                let problem = error
                    .downcast_ref::<wyrd_client::bifrost::BifrostClientError>()
                    .map(|error| wyrd_spec::error::WyrdError::from(error).problem());
                if problem.as_ref() != Some(&invalid_json) {
                    return Err(format!("{case} failed as {problem:?}: {error}").into());
                }
            }
            Ok(rows) => return Err(format!("{case} settled {rows:?}").into()),
        }
    }
    prove_late_failures(&cluster, &client, &suffix, &invalid_json).await?;
    prove_worker_tenant_refusal(&cluster, &client, &suffix).await?;

    // A caller without gateway payload authority is refused at the logical
    // plan, before any peer or provider work. Every builtin role reads
    // payloads, so the caller holds a seeded role with only table and query
    // reads.
    coordinator
        .seed_role(
            "variant_sql_no_payload",
            &[
                Permission::bifrost_table_read(),
                Permission::bifrost_query_read(),
            ],
        )
        .await?;
    let unprivileged = client_from_bootstrap(
        coordinator,
        coordinator
            .bootstrap_service_in_tenant(
                cluster.tenant(),
                "variant-sql-unprivileged",
                &["variant_sql_no_payload"],
            )
            .await?,
    )?;
    let remote_before = RemoteWork::observe(&cluster)?;
    match run_rows(
        &unprivileged,
        "SELECT request_payload ->> 'model' AS model FROM bifrost.gateway.calls",
    )
    .await
    {
        Err(error)
            if error
                .downcast_ref::<wyrd_client::bifrost::BifrostClientError>()
                .map(sdk_code)
                == Some("WYRD_VALA_403_QUERY_FORBIDDEN") => {}
        Err(error) => {
            return Err(format!("the sensitive Variant read failed as {error}").into());
        }
        Ok(rows) => return Err(format!("the sensitive Variant read settled {rows:?}").into()),
    }
    for (offset, index) in PEER_FOLLOWERS.into_iter().enumerate() {
        if cluster.graph_leases(index)?.0 != remote_before.leases[offset] {
            return Err(format!("the refused read leased a graph on follower {index}").into());
        }
    }

    cluster.shutdown().await?;
    Ok(())
}

/// `EXPLAIN` and `EXPLAIN ANALYZE` of real SELECTs go through the public
/// query operation with the SELECT's own selection and authority.
///
/// One peer topology serves a one-object Interactive read and a two-object
/// grouped read that selects the Analytical graph. Plain explanation returns
/// the logical and physical plans, including the selected distributed root,
/// without executing anything: no follower leases a graph, and a statement
/// that fails at execution still explains. Analysis runs on the SELECT's own
/// class, executes remote stages for the Analytical read, reports operator
/// metrics, and fails exactly as the SELECT does. A caller without payload
/// authority, a mutation, and a nested explanation are refused as they are
/// for the bare SELECT.
///
/// # Panics
///
/// Panics when an explanation diverges from that contract.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn explain_reports_the_selected_plan_with_select_authority() {
    prove_explanations().await.expect("EXPLAIN journey");
}

/// Drives [`explain_reports_the_selected_plan_with_select_authority`].
///
/// # Errors
///
/// Returns the first claim that broke.
async fn prove_explanations() -> Result<(), JourneyError> {
    let cluster = PeerCluster::start_with_slots(&[
        (ServerTarget::BifrostQuery, Some(2)),
        (ServerTarget::BifrostQuery, Some(2)),
        (ServerTarget::BifrostQuery, Some(2)),
        (ServerTarget::BifrostIngest, None),
    ])
    .await?;
    let suffix = uuid::Uuid::now_v7().simple();
    let grouped = format!("explain_grouped_{suffix}");
    cluster.register_table(PEER_SCRIBE, &grouped).await?;
    cluster.ingest_rows(PEER_SCRIBE, &grouped, 0, 12, 3).await?;
    cluster.ingest_rows(PEER_SCRIBE, &grouped, 0, 12, 3).await?;
    let single = format!("explain_single_{suffix}");
    cluster.register_table(PEER_SCRIBE, &single).await?;
    cluster.ingest_rows(PEER_SCRIBE, &single, 0, 12, 3).await?;
    let coordinator = cluster.server(COORDINATOR)?;
    coordinator
        .ensure_builtin_table_for_test(cluster.tenant(), "gateway", "calls")
        .await?;
    cluster.refresh_snapshots().await?;
    let api_key = cluster.provision_public_api_key("explain-caller").await?;
    let client = public_client(coordinator, &api_key)?;

    // Interactive: a bound CTE read explains on the class the SELECT selects.
    let interactive = format!(
        "WITH picked AS (SELECT id, filter_key FROM bifrost.bifrost.{single} WHERE filter_key = $1) \
         SELECT id FROM picked ORDER BY id"
    );
    let bound = [QueryParam::String("group_0".to_owned())];
    let (path, rows) = run_bound(&client, &interactive, &bound).await?;
    expect_path("Interactive SELECT", path, QueryClass::Interactive)?;
    if rows.len() != 4 {
        return Err(format!("the Interactive SELECT returned {rows:?}").into());
    }
    let (path, plans) = run_bound(&client, &format!("EXPLAIN {interactive}"), &bound).await?;
    expect_path("Interactive EXPLAIN", path, QueryClass::Interactive)?;
    expect_plan_kinds(
        "Interactive EXPLAIN",
        &plans,
        &["logical_plan", "physical_plan"],
    )?;
    if !plans[0][1].contains(&single) || !plans[0][1].contains("group_0") {
        return Err(format!("the logical plan omits the bound read: {}", plans[0][1]).into());
    }
    let (path, analyzed) =
        run_bound(&client, &format!("EXPLAIN ANALYZE {interactive}"), &bound).await?;
    expect_path("Interactive EXPLAIN ANALYZE", path, QueryClass::Interactive)?;
    expect_plan_kinds(
        "Interactive EXPLAIN ANALYZE",
        &analyzed,
        &["Plan with Metrics"],
    )?;
    if !analyzed[0][1].contains("output_rows=4") {
        return Err(format!(
            "the analyzed plan reports no executed rows: {}",
            analyzed[0][1]
        )
        .into());
    }

    // Analytical: plain explanation shows the distributed root without
    // executing it; analysis executes it on the graph.
    let analytical = format!(
        "SELECT filter_key, COUNT(*) AS matched FROM bifrost.bifrost.{grouped} \
         GROUP BY 1 ORDER BY 1"
    );
    let (path, _) = run_bound(&client, &analytical, &[]).await?;
    expect_path("Analytical SELECT", path, QueryClass::Analytical)?;
    let remote_before = RemoteWork::observe(&cluster)?;
    let (_, plans) = run_bound(&client, &format!("EXPLAIN {analytical}"), &[]).await?;
    expect_plan_kinds(
        "Analytical EXPLAIN",
        &plans,
        &["logical_plan", "physical_plan"],
    )?;
    if !plans[1][1].contains("DistributedExec") {
        return Err(format!(
            "the physical plan is not the selected root: {}",
            plans[1][1]
        )
        .into());
    }
    for (offset, index) in PEER_FOLLOWERS.into_iter().enumerate() {
        if cluster.graph_leases(index)?.0 != remote_before.leases[offset] {
            return Err(format!("plain EXPLAIN leased a graph on follower {index}").into());
        }
    }
    let remote_before = RemoteWork::observe(&cluster)?;
    let (path, analyzed) =
        run_bound(&client, &format!("EXPLAIN ANALYZE {analytical}"), &[]).await?;
    expect_path("Analytical EXPLAIN ANALYZE", path, QueryClass::Analytical)?;
    remote_before.expect_advanced(&cluster, "Analytical EXPLAIN ANALYZE")?;
    expect_plan_kinds(
        "Analytical EXPLAIN ANALYZE",
        &analyzed,
        &["Plan with Metrics"],
    )?;
    for row in plans.iter().chain(&analyzed) {
        if row[1].contains("tenants/") || row[1].contains(".vortex") {
            return Err(format!("{} exposes object locators: {}", row[0], row[1]).into());
        }
    }

    // A statement that fails at execution explains, and its analysis fails
    // exactly as the SELECT does.
    let failing =
        format!("SELECT parse_json('{{bad' || filter_key) AS v FROM bifrost.bifrost.{single}");
    let (_, plans) = run_bound(&client, &format!("EXPLAIN {failing}"), &[]).await?;
    expect_plan_kinds(
        "failing EXPLAIN",
        &plans,
        &["logical_plan", "physical_plan"],
    )?;
    for sql in [failing.clone(), format!("EXPLAIN ANALYZE {failing}")] {
        expect_refusal(&client, &sql, "WYRD_VALA_500_QUERY_EXECUTION_FAILED").await?;
    }

    // Unsupported explanations are invalid SQL.
    for sql in [
        format!("EXPLAIN VERBOSE {analytical}"),
        format!("EXPLAIN EXPLAIN {analytical}"),
        format!("EXPLAIN DELETE FROM bifrost.bifrost.{single}"),
    ] {
        expect_refusal(&client, &sql, "WYRD_VALA_400_QUERY_INVALID_SQL").await?;
    }

    // Payload authority covers the explained SELECT.
    coordinator
        .seed_role(
            "explain_no_payload",
            &[
                Permission::bifrost_table_read(),
                Permission::bifrost_query_read(),
            ],
        )
        .await?;
    let unprivileged = client_from_bootstrap(
        coordinator,
        coordinator
            .bootstrap_service_in_tenant(
                cluster.tenant(),
                "explain-unprivileged",
                &["explain_no_payload"],
            )
            .await?,
    )?;
    for sql in [
        "EXPLAIN SELECT request_payload FROM bifrost.gateway.calls",
        "EXPLAIN ANALYZE SELECT request_payload FROM bifrost.gateway.calls",
    ] {
        expect_refusal(&unprivileged, sql, "WYRD_VALA_403_QUERY_FORBIDDEN").await?;
    }

    // Table authority covers the explained SELECT: a caller granted only the
    // gateway schema is refused before any plan of another schema's table.
    coordinator
        .seed_role("explain_gateway_only", &[Permission::bifrost_query_read()])
        .await?;
    let tableless_account = coordinator
        .bootstrap_service_in_tenant(cluster.tenant(), "explain-tableless", &[])
        .await?;
    coordinator
        .grant_role_at(
            &tableless_account,
            "explain_gateway_only",
            &wyrd_runtime::PermissionScope::Bifrost(wyrd_runtime::BifrostPermissionScope::Schema(
                wyrd_runtime::BifrostSchemaScope {
                    catalog: "bifrost".to_owned(),
                    schema: "gateway".to_owned(),
                },
            )),
        )
        .await?;
    let tableless = client_from_bootstrap(coordinator, tableless_account)?;
    // Another tenant naming this tenant's table finds none, and no plan of it.
    let foreign = public_client(
        coordinator,
        &cluster
            .provision_foreign_public_api_key(&format!("explain-foreign-{suffix}"))
            .await?,
    )?;
    for (caller, case, code) in [
        (&tableless, "denied table", DENIED_TABLE_CODE),
        (&foreign, "foreign tenant", FOREIGN_TABLE_CODE),
    ] {
        for sql in [
            format!("EXPLAIN {interactive}"),
            format!("EXPLAIN ANALYZE {interactive}"),
        ] {
            match run_bound(caller, &sql, &bound).await {
                Err(error) => {
                    let text = error.to_string();
                    let refused = error
                        .downcast_ref::<wyrd_client::bifrost::BifrostClientError>()
                        .map(sdk_code);
                    if refused != Some(code)
                        || text.contains("TableScan")
                        || text.contains("DataSourceExec")
                    {
                        return Err(
                            format!("{case}: {sql} failed as {text}, not a bare {code}").into()
                        );
                    }
                }
                Ok(plans) => return Err(format!("{case}: {sql} disclosed {plans:?}").into()),
            }
        }
    }

    // An analysis that scans another tenant's file fails as the SELECT does,
    // with no plan, and every Oracle returns to its pre-query ownership.
    let mixed = format!("explain_mixed_{suffix}");
    cluster.register_table(PEER_SCRIBE, &mixed).await?;
    cluster.ingest_rows(PEER_SCRIBE, &mixed, 0, 12, 3).await?;
    cluster
        .seed_foreign_hot_row(
            PEER_SCRIBE,
            &mixed,
            &format!("explain-mixed-foreign-{suffix}"),
        )
        .await?;
    cluster.refresh_snapshots().await?;
    let baseline = cluster
        .indices_of(ServerTarget::BifrostQuery)
        .into_iter()
        .map(|index| Ok((index, cluster.ownership_snapshot(index)?)))
        .collect::<Result<Vec<_>, JourneyError>>()?;
    let sql = format!("EXPLAIN ANALYZE SELECT id FROM bifrost.bifrost.{mixed}");
    let error = match run_bound(&client, &sql, &[]).await {
        Err(error) => error,
        Ok(plans) => return Err(format!("{sql} returned {plans:?}").into()),
    };
    let problem = error
        .downcast_ref::<wyrd_client::bifrost::BifrostClientError>()
        .map(|error| wyrd_spec::error::WyrdError::from(error).problem());
    if problem
        != Some(wyrd_spec::error::WyrdError::from(BifrostError::QueryTenantInvariant).problem())
    {
        return Err(format!("{sql} failed as {error}").into());
    }
    for (index, before) in baseline {
        await_baseline(&cluster, index, before).await?;
    }

    cluster.shutdown().await?;
    Ok(())
}

/// Stable error code of a query naming a table its caller may not read.
const DENIED_TABLE_CODE: &str = "WYRD_VALA_403_QUERY_FORBIDDEN";

/// Stable error code of a query naming a table its caller's tenant lacks.
const FOREIGN_TABLE_CODE: &str = "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND";

/// Runs one bound statement through the public query operation and renders
/// its rows, returning the class its terminal reports.
///
/// # Errors
///
/// Returns the SDK error unchanged, or a message when no terminal arrives.
async fn run_bound(
    client: &WyrdClient,
    sql: &str,
    params: &[QueryParam],
) -> Result<(QueryClass, Vec<Vec<String>>), JourneyError> {
    let mut stream = wyrd_client::Bifrost::query_only(client)
        .query(&BifrostQueryRequest {
            sql: sql.to_owned(),
            deadline_ms: Some(30_000),
            params: params.to_vec(),
            profile: false,
            row_limit: None,
        })
        .await?;
    let mut rows = Vec::new();
    while let Some(batch) = stream.next_batch().await? {
        rows.extend(render_rows(&batch)?);
    }
    let terminal = stream
        .terminal()
        .ok_or("query produced no terminal frame")?;
    Ok((terminal.query_class, rows))
}

/// Requires `rows` to be exactly one plan of each kind in `kinds`, in order.
///
/// # Errors
///
/// Returns the case and rows when the kinds differ or a plan is empty.
fn expect_plan_kinds(case: &str, rows: &[Vec<String>], kinds: &[&str]) -> Result<(), JourneyError> {
    let actual: Vec<&str> = rows.iter().map(|row| row[0].as_str()).collect();
    if actual != kinds || rows.iter().any(|row| row[1].trim().is_empty()) {
        return Err(format!("{case}: expected plans {kinds:?}, received {rows:?}").into());
    }
    Ok(())
}

/// Requires `sql` to fail with the public error `code` and no result.
///
/// # Errors
///
/// Returns a message when the statement succeeds or fails otherwise.
async fn expect_refusal(client: &WyrdClient, sql: &str, code: &str) -> Result<(), JourneyError> {
    match run_bound(client, sql, &[]).await {
        Err(error)
            if error
                .downcast_ref::<wyrd_client::bifrost::BifrostClientError>()
                .map(sdk_code)
                == Some(code) =>
        {
            Ok(())
        }
        Err(error) => Err(format!("{sql} failed as {error}, not {code}").into()),
        Ok(rows) => Err(format!("{sql} settled {rows:?}, not {code}").into()),
    }
}

/// Proves a failure in a later batch refuses the whole result after the rows
/// before it were delivered.
///
/// Each failing expression is evaluated as a one-row window ordered by `id`,
/// so it runs on the single sorted stream the window reads: a plain projection
/// over more than one batch of rows is round-robined across partitions by
/// `DataFusion`, and its failing batch can then overtake the clean one. One
/// object read through the Interactive leader fails from id 8192, so exactly
/// one 8192-row batch is delivered first. Two objects of duplicated ids read
/// through a bounded sort run as an Analytical graph and fail from id 36864,
/// after 73728 rows. Each late Variant failure must carry `invalid_json`, a
/// late cast failure the generic execution failure, every terminal must report
/// its path and exact delivered rows, and no result is returned partially.
///
/// # Errors
///
/// Returns the first case that settled, failed before its stream opened, ran
/// on the wrong path, delivered other than its clean rows, or carried a
/// different problem.
async fn prove_late_failures(
    cluster: &PeerCluster,
    client: &WyrdClient,
    suffix: &impl Display,
    invalid_json: &WyrdProblem,
) -> Result<(), JourneyError> {
    let batch_size = bifrost_oracle::resources::ORACLE_BATCH_SIZE as u64;
    let interactive_rows = i64::try_from(batch_size + 2_000).expect("interactive row count");
    let analytical_cutoff = batch_size * 2;
    let analytical_delivered = analytical_cutoff * 2;
    let interactive = format!("variant_late_one_{suffix}");
    cluster.register_table(PEER_SCRIBE, &interactive).await?;
    cluster
        .ingest_rows(PEER_SCRIBE, &interactive, 0, interactive_rows, 3)
        .await?;
    let analytical = format!("variant_late_two_{suffix}");
    cluster.register_table(PEER_SCRIBE, &analytical).await?;
    for _ in 0..2 {
        cluster
            .ingest_rows(PEER_SCRIBE, &analytical, 0, 40_960, 3)
            .await?;
    }
    cluster.refresh_snapshots().await?;
    let generic = wyrd_spec::error::WyrdError::from(BifrostError::QueryExecutionFailed).problem();
    let sorted =
        format!("(SELECT id FROM bifrost.bifrost.{analytical} ORDER BY id LIMIT 81920) AS sorted");
    let late = |value: &str, source: &str| {
        format!(
            "SELECT id, FIRST_VALUE({value}) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW \
             AND CURRENT ROW) AS v FROM {source}"
        )
    };
    let interactive = format!("bifrost.bifrost.{interactive}");
    for (case, path, sql, delivered, expected) in [
        (
            "Interactive late invalid JSON",
            QueryClass::Interactive,
            late(
                &format!("parse_json(CASE WHEN id < {batch_size} THEN '1' ELSE '{{bad' END)"),
                &interactive,
            ),
            batch_size,
            invalid_json,
        ),
        (
            "Analytical late invalid JSON",
            QueryClass::Analytical,
            late(
                &format!(
                    "parse_json(CASE WHEN id < {analytical_cutoff} THEN '1' ELSE '{{bad' END)"
                ),
                &sorted,
            ),
            analytical_delivered,
            invalid_json,
        ),
        (
            "Interactive late cast failure",
            QueryClass::Interactive,
            late(
                &format!("CAST(CASE WHEN id < {batch_size} THEN '1' ELSE 'x' END AS BIGINT)"),
                &interactive,
            ),
            batch_size,
            &generic,
        ),
    ] {
        let error = match wyrd_client::Bifrost::query_only(client)
            .sql(&sql, &[])
            .await
        {
            Err(error) => error,
            Ok(result) => {
                return Err(format!("{case} returned {} rows", result.num_rows()).into());
            }
        };
        let terminal = error
            .terminal()
            .ok_or_else(|| format!("{case} failed before the stream opened: {error}"))?;
        expect_path(case, terminal.query_class, path)?;
        if terminal.row_count != delivered {
            return Err(format!(
                "{case} delivered {} rows before failing, not {delivered}",
                terminal.row_count
            )
            .into());
        }
        let problem = wyrd_spec::error::WyrdError::from(&error).problem();
        if &problem != expected {
            return Err(format!("{case} failed as {problem:?}").into());
        }
    }
    Ok(())
}

/// Proves a worker's tenant refusal reaches the caller with its full problem.
///
/// Two published objects plus one hot file whose footer names a foreign
/// tenant are read through a bounded sort, so the statement runs as an
/// Analytical graph whose remote leaf stage scans the foreign file on a
/// follower. The refusal is raised on that worker and must cross the peer
/// boundary as the complete `QueryTenantInvariant` problem, with no rows
/// returned and every Oracle back at its pre-query ownership.
///
/// The refusal is accepted on either surface: the footer check fails on the
/// first poll of the partition holding the foreign file, so whether a clean
/// batch is delivered first depends on scheduling, and ordering it
/// deterministically would need a new execution hook. When a terminal frame
/// is present it must report Analytical execution.
///
/// # Errors
///
/// Returns the first claim that broke: a settled query, a different problem,
/// a non-Analytical terminal, no remote work, or an Oracle that did not
/// settle.
async fn prove_worker_tenant_refusal(
    cluster: &PeerCluster,
    client: &WyrdClient,
    suffix: &impl Display,
) -> Result<(), JourneyError> {
    let table = format!("variant_late_tenant_{suffix}");
    cluster.register_table(PEER_SCRIBE, &table).await?;
    for _ in 0..2 {
        cluster
            .ingest_rows(PEER_SCRIBE, &table, 0, 4_096, 3)
            .await?;
    }
    cluster
        .seed_foreign_hot_row(
            PEER_SCRIBE,
            &table,
            &format!("variant-late-foreign-{suffix}"),
        )
        .await?;
    cluster.refresh_snapshots().await?;
    let baseline = cluster
        .indices_of(ServerTarget::BifrostQuery)
        .into_iter()
        .map(|index| Ok((index, cluster.ownership_snapshot(index)?)))
        .collect::<Result<Vec<_>, JourneyError>>()?;
    let remote_before = RemoteWork::observe(cluster)?;
    let case = "worker tenant refusal";
    let sql = format!(
        "SELECT id FROM (SELECT id FROM bifrost.bifrost.{table} ORDER BY id LIMIT 8193) AS sorted"
    );
    let error = match wyrd_client::Bifrost::query_only(client)
        .sql(&sql, &[])
        .await
    {
        Err(error) => error,
        Ok(result) => return Err(format!("{case} returned {} rows", result.num_rows()).into()),
    };
    if let Some(terminal) = error.terminal() {
        expect_path(case, terminal.query_class, QueryClass::Analytical)?;
    }
    let problem = wyrd_spec::error::WyrdError::from(&error).problem();
    let expected = wyrd_spec::error::WyrdError::from(BifrostError::QueryTenantInvariant).problem();
    if problem != expected {
        return Err(format!("{case} failed as {problem:?}").into());
    }
    // Every task of the scanning stage routes to one follower, so remote work
    // is proven by any follower leasing the graph.
    let mut leased = false;
    for (offset, index) in PEER_FOLLOWERS.into_iter().enumerate() {
        leased |= cluster.graph_leases(index)?.0 > remote_before.leases[offset];
    }
    if !leased {
        return Err(format!("{case} leased no graph on any follower").into());
    }
    for (index, before) in baseline {
        await_baseline(cluster, index, before).await?;
    }
    Ok(())
}

/// Requires a settled query to have run on the expected execution path.
///
/// # Errors
///
/// Returns a message naming `case` and both paths when they differ.
fn expect_path(case: &str, path: QueryClass, expected: QueryClass) -> Result<(), JourneyError> {
    if path == expected {
        Ok(())
    } else {
        Err(format!("{case}: expected {expected:?} execution, settled {path:?}").into())
    }
}

/// Rows each sealed file of the pushdown journey holds.
const PUSHDOWN_ROWS_PER_FILE: i64 = 2_000;

/// The key every pushdown filter looks up; it lives in the second file.
const PUSHDOWN_PROBE: i64 = PUSHDOWN_ROWS_PER_FILE + 500;

/// Forge row-group target for the pushdown table, small enough that the
/// rewrite of its three files closes several row groups.
const PUSHDOWN_ROW_GROUP_BYTES: u64 = 16 * 1024;

/// A Struct field and a shredded Variant path share one physical pushdown on
/// hot, promoted, and rewritten files.
///
/// One table carries the same key `a` twice: as Struct field `s.a` and as
/// Variant path `doc.a`, which Scribe shreds into a typed integer leaf. Three
/// files hold disjoint key ranges. In each cut a Struct filter and a Variant
/// filter on that key return the same exact row and the same physical
/// evidence, an unshredded Variant key reads null and matches nothing, and the
/// full content, Variant values included, equals what the hot objects return,
/// so Forge's promoted and rewritten files read identically to Scribe's:
///
/// - **hot** — the hot reader's per-file plan prunes the other files' row
///   groups by footer statistics;
/// - **promoted** — the same files, now read by the Iceberg reader, are
///   pruned identically through the published per-file plan;
/// - **rewritten** — one Forge output holds several row groups, and both
///   filters prune the same ones.
///
/// # Errors
///
/// Returns cluster, registration, write, catalog, Forge, telemetry, or query
/// errors, or a description of the first expectation that does not hold.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn struct_and_variant_share_physical_pushdown() -> Result<(), JourneyError> {
    // Promotion is parked at the commit seam before any write so the first
    // cut stays hot; see `prove_published_governance`.
    let cluster = WyrdTestCluster::start_spec_with_forge_config_and_completion_observer(
        BifrostClusterSpec::one_mixed(),
        ForgeConfig::default(),
        false,
        true,
    )
    .await?;
    let promotion = cluster
        .commit_uncertainty_catalog()
        .ok_or("the pod wraps its Forge catalog in the commit seam")?;
    promotion.pause_before_commit();
    let server = cluster
        .server(0)
        .ok_or("the one-pod cluster runs one server")?;
    let tenant = cluster.data_tenant_id();
    let table = unique_table("oracle_pushdown");
    let fqn = format!("bifrost.bifrost.{table}");
    let schema: SchemaRef = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new(
            "s",
            DataType::Struct(Fields::from(vec![Field::new("a", DataType::Int64, true)])),
            true,
        ),
        wyrd_types::variant::variant_field("doc", true),
    ]));
    register_table_with(
        server,
        tenant,
        &table,
        schema
            .fields()
            .iter()
            .map(|field| field.as_ref().clone())
            .collect(),
    )
    .await?;
    // Compaction stays off until the rewritten cut, so the promoted cut is
    // measured exactly as Scribe sealed it.
    let catalog = server
        .state()
        .bifrost_catalog()
        .ok_or("Scribe composition retains the shared catalog")?
        .iceberg_catalog();
    let binding =
        TenantTableBinding::resolve((tenant, TableRef::new(BifrostNamespace::Bifrost, &table)))?;
    set_table_property(&catalog, &binding, "wyrd.forge.enable-compaction", "false").await?;
    set_table_property(
        &catalog,
        &binding,
        iceberg::spec::TableProperties::PROPERTY_PARQUET_ROW_GROUP_SIZE_BYTES,
        &PUSHDOWN_ROW_GROUP_BYTES.to_string(),
    )
    .await?;
    let rows = writer(server, "pushdown-writer").await?;
    for file in 0..3 {
        let ids = file * PUSHDOWN_ROWS_PER_FILE..(file + 1) * PUSHDOWN_ROWS_PER_FILE;
        rows.write(
            &fqn,
            &schema,
            ids.map(|id| {
                serde_json::json!({"id": id, "s": {"a": id}, "doc": {"a": id}})
                    .to_string()
                    .into_bytes()
            }),
        )
        .await?;
        server.flush_bifrost().await?;
    }
    let reader = client(server, "pushdown-reader").await?;

    tokio::time::timeout(Duration::from_secs(30), promotion.wait_for_before_commit())
        .await
        .map_err(|_| "the first promotion never reached the parked commit")?;
    cluster.refresh_oracle_snapshots().await?;
    if file_tier_counts(&cluster, tenant, &table).await? != (0, 3) {
        return Err("the hot cut must hold three unpromoted files".into());
    }
    prove_pushdown_cut(&cluster, &reader, &fqn, PushdownCut::Hot).await?;
    // Every later cut must return exactly the content Scribe's hot objects
    // return, Variant values included.
    let contents = format!(
        "SELECT id, s['a'], to_json(doc) FROM {fqn} WHERE id < {} ORDER BY id",
        3 * PUSHDOWN_ROWS_PER_FILE
    );
    let (_, hot_rows) = run_rows(&reader, &contents).await?;
    if hot_rows.len() != usize::try_from(3 * PUSHDOWN_ROWS_PER_FILE)? {
        return Err(format!("the hot cut returned {} rows", hot_rows.len()).into());
    }

    promotion.release_paused_before_commit();
    compact_sealed_batch(&cluster, tenant, &table, 3).await?;
    cluster.refresh_oracle_snapshots().await?;
    let promoted = planned_paths(server, tenant, BifrostNamespace::Bifrost, &table).await?;
    if promoted.len() != 3
        || promoted
            .iter()
            .any(|path| path.contains(FORGE_DATA_SEGMENT))
    {
        return Err(
            format!("the promoted cut must plan the three Scribe files: {promoted:?}").into(),
        );
    }
    // Iceberg manifest planning must prune promoted Vortex files pre-open on
    // nested struct-field bounds, matching Parquet.
    let matched_promoted = super::support::planned_paths_filtered(
        server,
        tenant,
        BifrostNamespace::Bifrost,
        &table,
        Some(
            iceberg::expr::Reference::new("s.a")
                .equal_to(iceberg::spec::Datum::long(PUSHDOWN_PROBE)),
        ),
    )
    .await?;
    if matched_promoted.len() != 1 {
        return Err(format!(
            "struct-field manifest predicate must prune to 1 promoted file, planned {}: {matched_promoted:?}",
            matched_promoted.len()
        )
        .into());
    }
    let empty_promoted = super::support::planned_paths_filtered(
        server,
        tenant,
        BifrostNamespace::Bifrost,
        &table,
        Some(iceberg::expr::Reference::new("s.a").equal_to(iceberg::spec::Datum::long(-1))),
    )
    .await?;
    if !empty_promoted.is_empty() {
        return Err(format!(
            "out-of-range struct-field manifest predicate must prune all promoted files, planned {}: {empty_promoted:?}",
            empty_promoted.len()
        )
        .into());
    }
    prove_pushdown_cut(&cluster, &reader, &fqn, PushdownCut::Promoted).await?;
    if run_rows(&reader, &contents).await?.1 != hot_rows {
        return Err("the promoted cut's content differs from the hot cut's".into());
    }

    // Forge learns a table's settings from its own commits, so compaction is
    // re-enabled and one more file, outside the probe's range, is promoted
    // to carry that setting into the schedule.
    set_table_property(&catalog, &binding, "wyrd.forge.enable-compaction", "true").await?;
    let extra = 3 * PUSHDOWN_ROWS_PER_FILE;
    rows.write(
        &fqn,
        &schema,
        [
            serde_json::json!({"id": extra, "s": {"a": extra}, "doc": {"a": extra}})
                .to_string()
                .into_bytes(),
        ],
    )
    .await?;
    server.flush_bifrost().await?;
    compact_sealed_batch(&cluster, tenant, &table, 4).await?;
    await_rewrite(
        &cluster,
        server,
        &[(BifrostNamespace::Bifrost, table.as_str())],
    )
    .await?;
    cluster.refresh_oracle_snapshots().await?;
    let rewritten = planned_paths(server, tenant, BifrostNamespace::Bifrost, &table).await?;
    if rewritten.len() != 1 {
        return Err(format!("the rewrite must publish one output: {rewritten:?}").into());
    }
    prove_pushdown_cut(&cluster, &reader, &fqn, PushdownCut::Rewritten).await?;
    if run_rows(&reader, &contents).await?.1 != hot_rows {
        return Err("the rewritten cut's content differs from the hot cut's".into());
    }
    cluster.shutdown().await?;
    Ok(())
}

/// The physical cut one pushdown phase reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushdownCut {
    /// Three Scribe hot objects.
    Hot,
    /// The same three objects promoted into Iceberg unchanged.
    Promoted,
    /// One Forge output replacing them.
    Rewritten,
}

/// Runs the Struct, Variant, and unshredded-key filters against one cut and
/// asserts their rows and pruning evidence.
///
/// # Errors
///
/// Returns query or telemetry errors, and an error naming the first case whose
/// rows or evidence differ from the cut's expectation.
async fn prove_pushdown_cut(
    cluster: &WyrdTestCluster,
    reader: &WyrdClient,
    fqn: &str,
    cut: PushdownCut,
) -> Result<(), JourneyError> {
    let case = |name: &str, filter: &str, expected: Vec<i64>| FilterCase {
        name: format!("{cut:?} {name}"),
        sql: format!("SELECT id FROM {fqn} WHERE {filter} ORDER BY id"),
        expected,
    };
    let structs = run_case(
        cluster,
        reader,
        case(
            "struct",
            &format!("s['a'] = {PUSHDOWN_PROBE}"),
            vec![PUSHDOWN_PROBE],
        ),
    )
    .await?;
    let variant = run_case(
        cluster,
        reader,
        case(
            "variant",
            &format!("CAST(doc->>'a' AS BIGINT) = {PUSHDOWN_PROBE}"),
            vec![PUSHDOWN_PROBE],
        ),
    )
    .await?;
    run_case(
        cluster,
        reader,
        case(
            "unshredded key",
            "CAST(doc->>'zz' AS BIGINT) = 1",
            Vec::new(),
        ),
    )
    .await?;
    // Single-pass ScanSizer drops non-matching files before DataSourceExec when
    // footer/zone statistics prune them (`struct` -> 1 surviving file), while
    // preserving truthful pruning counts across both Struct and Variant.
    let max_files = match cut {
        PushdownCut::Hot | PushdownCut::Promoted => 3.0,
        PushdownCut::Rewritten => 1.0,
    };
    let pruned_enough = match cut {
        PushdownCut::Hot | PushdownCut::Promoted => structs.row_groups_pruned >= 2.0,
        PushdownCut::Rewritten => {
            structs.row_groups_pruned >= 2.0 || structs.page_rows_pruned >= 2_000.0
        }
    };
    if !pruned_enough {
        return Err(format!("{cut:?}: the Struct filter pruned too little: {structs:?}").into());
    }
    for (name, evidence) in [("struct", structs), ("variant", variant)] {
        if evidence.files < 1.0 || evidence.files > max_files {
            return Err(format!(
                "{name}: files expected in 1..={max_files}, saw {}",
                evidence.files
            )
            .into());
        }
        expect_measure(
            name,
            "pruned",
            evidence.row_groups_pruned,
            structs.row_groups_pruned,
        )?;
        expect_measure(
            name,
            "page_rows_pruned",
            evidence.page_rows_pruned,
            structs.page_rows_pruned,
        )?;
    }
    Ok(())
}

/// `2026-10-06T00:00:01Z` in microseconds: row 1's time-column value.
const FIRST_ROW_MICROS: i64 = 1_791_244_801_000_000;
/// Five hours in microseconds: row 2 lies this far after row 1.
const FIVE_HOURS_MICROS: i64 = 5 * 3_600_000_000;

/// A range on a declared time column prunes hot and published files for every
/// time-column type.
///
/// One table per `timestamptz` and `timestamptz_ns` time column holds two
/// rows five hours apart; a time column must be zoned, so these are every
/// time-column type. Each table is
/// read while its objects are hot, then again after Forge publishes them: a
/// one-hour range returns exactly the row inside it, an unbounded read returns
/// both, and a range no row overlaps returns nothing without reading any
/// object, which holds only when partition values and file bounds decode for
/// that type.
///
/// # Panics
///
/// Panics when a read on either tier returns other rows or opens an excluded
/// object.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn time_column_range_prunes_published_files() {
    prove_time_column_pruning()
        .await
        .expect("every time-column type prunes on both tiers");
}

/// Registers, writes, and reads one table per time-column type on both tiers.
///
/// Promotion is parked before each table's writes so the first reads see hot
/// objects, then released and driven to completion so the second reads see
/// only published ones.
///
/// # Errors
///
/// Returns a registration, ingest, Forge, query, or cluster error.
///
/// # Panics
///
/// Panics when a read returns other rows or opens an excluded object.
async fn prove_time_column_pruning() -> Result<(), JourneyError> {
    let cluster = WyrdTestCluster::start_spec_with_forge_config_and_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
        ForgeConfig::default(),
        false,
        true,
    )
    .await?;
    let promotion = cluster
        .commit_uncertainty_catalog()
        .ok_or("the pod wraps its Forge catalog in the commit seam")?;
    let server = cluster
        .server(0)
        .ok_or("the one-pod cluster runs one server")?;
    let tenant = cluster.data_tenant_id();
    let writer = writer_for_tenant(server, tenant, "time-column-pruning").await?;
    for unit in [TimeUnit::Microsecond, TimeUnit::Nanosecond] {
        let time_type = DataType::Timestamp(unit, Some("+00:00".into()));
        let table = unique_table("oracle_time_column");
        let fqn = format!("bifrost.bifrost.{table}");
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new(EVENT_TIME, time_type.clone(), false),
        ]));
        register(
            server,
            tenant,
            &table,
            schema
                .fields()
                .iter()
                .map(|field| field.as_ref().clone())
                .collect(),
            Some(timed_layout()),
        )
        .await?;

        promotion.pause_before_commit();
        for (id, micros) in [
            (1, FIRST_ROW_MICROS),
            (2, FIRST_ROW_MICROS + FIVE_HOURS_MICROS),
        ] {
            let scale = if unit == TimeUnit::Nanosecond {
                1_000
            } else {
                1
            };
            let time = arrow::compute::cast(&Int64Array::from(vec![micros * scale]), &time_type)?;
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(Int64Array::from(vec![id])), time],
            )?;
            writer.write_batch(&fqn, &batch).await?;
            server.flush_bifrost().await?;
        }
        tokio::time::timeout(Duration::from_secs(30), promotion.wait_for_before_commit())
            .await
            .map_err(|_| "the first promotion never reached the parked commit")?;
        cluster.refresh_oracle_snapshots().await?;
        let (_, hot) = file_tier_counts(&cluster, tenant, &table).await?;
        assert!(
            hot >= 2,
            "{time_type}: both rows are hot before promotion, saw {hot}"
        );
        prove_time_range_reads(server, writer.client(), &fqn, &time_type, "hot").await?;

        promotion.release_paused_before_commit();
        compact_sealed_batch(&cluster, tenant, &table, hot).await?;
        cluster.refresh_oracle_snapshots().await?;
        let (_, hot) = file_tier_counts(&cluster, tenant, &table).await?;
        assert_eq!(hot, 0, "{time_type}: every object is published");
        prove_time_range_reads(server, writer.client(), &fqn, &time_type, "published").await?;
    }
    cluster.shutdown_and_inspect().await?;
    Ok(())
}

/// Reads `fqn` unbounded, over row 2's hour, and over an interval no row
/// overlaps, and asserts the rows and that the last read opens no object.
///
/// # Errors
///
/// Returns a query error.
///
/// # Panics
///
/// Panics when a read returns other rows or the disjoint read opens an
/// object.
async fn prove_time_range_reads(
    server: &WyrdTestServer,
    client: &WyrdClient,
    fqn: &str,
    time_type: &DataType,
    tier: &str,
) -> Result<(), JourneyError> {
    let between = |lower: &str, upper: &str| {
        format!(
            "SELECT id FROM {fqn} WHERE {EVENT_TIME} >= TIMESTAMP '{lower}' \
             AND {EVENT_TIME} < TIMESTAMP '{upper}' ORDER BY id"
        )
    };
    let all = collect_ids(client, format!("SELECT id FROM {fqn} ORDER BY id")).await?;
    let in_hour = collect_ids(
        client,
        between("2026-10-06 05:00:00", "2026-10-06 06:00:00"),
    )
    .await?;
    let reads_before = server.object_reads_for_test().ranged_reads();
    let disjoint = collect_ids(
        client,
        between("1970-01-01 00:00:00", "1970-01-02 00:00:00"),
    )
    .await?;

    assert_eq!(
        all,
        vec![1, 2],
        "{tier} {time_type}: an unbounded read returns both rows"
    );
    assert_eq!(
        in_hour,
        vec![2],
        "{tier} {time_type}: the range returns exactly its row"
    );
    assert!(
        disjoint.is_empty(),
        "{tier} {time_type}: a disjoint range returns no rows"
    );
    assert_eq!(
        server.object_reads_for_test().ranged_reads(),
        reads_before,
        "{tier} {time_type}: an object outside the range is never opened"
    );
    Ok(())
}

/// Observe's span predicates return exact rows across persisted and live
/// sources, prune what they exclude, and log no statistics warning.
///
/// Node 0's Scribe owns the spans; node 1's Oracle reads them over the peer
/// network, so live rows reach it through live Scribe routes dealt across its
/// output partitions. One hour of spans is flushed into objects and a later
/// hour stays live. Each hour holds a GenAI chat span, its tool-call child,
/// and a span with no GenAI operation. A neighbouring tenant writes its own
/// chat span under the same scope in between.
///
/// Each query filters by the Observe shape: a nanosecond time window, the
/// service, the numeric kind, and the GenAI operation. A matching filter
/// returns its span from both sources exactly once, a nonmatching kind or
/// operation returns only the other spans, an SQL-null operation matches
/// only `IS NULL`, and a window no span overlaps returns nothing and opens
/// no object. No statistics conversion warning reaches the production
/// telemetry while any of it runs.
///
/// # Panics
///
/// Panics when a query returns other rows, opens an excluded object, or a
/// statistics warning is captured.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn observe_predicates_preserve_rows_across_live_and_persisted_sources() {
    Box::pin(prove_observe_predicates())
        .await
        .expect("Observe predicates return exact rows on every source");
}

/// Drives [`observe_predicates_preserve_rows_across_live_and_persisted_sources`].
///
/// # Errors
///
/// Returns a cluster, provisioning, describe, ingest, flush, or query error,
/// or an error naming the case whose rows, reads, or warnings differ.
async fn prove_observe_predicates() -> Result<(), JourneyError> {
    /// Canonical span table every case writes and queries.
    const SPANS: &str = "bifrost.traces.spans";
    /// Owner tenant's writer principal; ingest stamps it as each owner span's
    /// service, so the service predicate filters by it.
    const OWNER: &str = "observe-owner";
    /// Neighbour tenant's writer principal and service; its reader sees only
    /// its own chat span.
    const NEIGHBOUR: &str = "observe-neighbour";
    /// One hour: the spacing between the persisted, neighbouring, and live
    /// spans, and the margin that pads or misses the queried windows.
    const HOUR_NANOS: i64 = 3_600_000_000_000;
    let persisted = 1_760_000_400_000_000_000_i64;
    let neighbouring = persisted + HOUR_NANOS;
    let live = persisted + 2 * HOUR_NANOS;

    let cluster = WyrdTestCluster::start_spec(BifrostClusterSpec::three_mixed()).await?;
    let writer_node = cluster.server(0).ok_or("missing node 0")?;
    let reader_node = cluster.server(1).ok_or("missing node 1")?;
    let owner_tenant = cluster.data_tenant_id();
    let neighbour_tenant = cluster.add_tenant("observe-predicates-neighbour").await?;
    for tenant in [owner_tenant, neighbour_tenant] {
        writer_node
            .ensure_builtin_table_for_test(tenant, "traces", "spans")
            .await?;
    }
    let owner = writer_for_tenant(writer_node, owner_tenant, OWNER).await?;
    let neighbour = writer_for_tenant(writer_node, neighbour_tenant, NEIGHBOUR).await?;
    let schema = wyrd_client::bifrost::TableConfig::describe_with(owner.client(), SPANS)
        .await?
        .user_schema()
        .clone();
    let scope = format!("wyrd.observe.{}", uuid::Uuid::now_v7().simple());
    // A span with no GenAI operation: the column is SQL null.
    let unnamed = |start: i64| {
        let row: Row = std::collections::BTreeMap::from([
            ("trace_id", Cell::Bytes(vec![7; 16])),
            ("span_id", Cell::Bytes(start.to_be_bytes().to_vec())),
            ("name", Cell::Text("unnamed".to_owned())),
            ("kind", Cell::Int32(1)),
            ("start_time_unix_nano", Cell::Int64(start)),
            ("end_time_unix_nano", Cell::Int64(start + 1_000_000)),
            ("duration_nano", Cell::Int64(1_000_000)),
            ("scope_present", Cell::Bool(true)),
            ("scope_name", Cell::Text(scope.clone())),
            ("resource_present", Cell::Bool(true)),
            (
                "resource_attributes",
                Cell::Variant(attributes(&[("service.name", "wyrd.fixture.service")])),
            ),
            (
                "service_name",
                Cell::Text("wyrd.fixture.service".to_owned()),
            ),
            ("gen_ai_operation_name", Cell::Null),
        ]);
        batch(&schema, &[row])
    };
    for anchor in [persisted, live] {
        if anchor == live {
            neighbour
                .write_batch(SPANS, &spans(&schema, &scope, neighbouring))
                .await?;
            writer_node.flush_bifrost().await?;
        }
        owner
            .write_batch(SPANS, &spans(&schema, &scope, anchor))
            .await?;
        owner.write_batch(SPANS, &unnamed(anchor + 200_000)).await?;
        if anchor == persisted {
            writer_node.flush_bifrost().await?;
        }
    }
    cluster.refresh_oracle_snapshots().await?;
    let owner_reader = client_for_tenant(reader_node, owner_tenant, "observe-owner-reader").await?;
    let neighbour_reader =
        client_for_tenant(reader_node, neighbour_tenant, "observe-neighbour-reader").await?;

    let nanos = |nanos: i64| {
        DateTime::<Utc>::from_timestamp_nanos(nanos)
            .format("%Y-%m-%d %H:%M:%S%.9f")
            .to_string()
    };
    let observe = |service: &str, lower: i64, upper: i64, filter: &str| {
        format!(
            "SELECT name, CAST(start_time_unix_nano AS BIGINT) AS started FROM {SPANS} \
             WHERE scope_name = '{scope}' \
             AND start_time_unix_nano >= TIMESTAMP '{}' \
             AND start_time_unix_nano < TIMESTAMP '{}' \
             AND service_name = '{service}' AND {filter} ORDER BY started, name",
            nanos(lower),
            nanos(upper),
        )
    };
    let window = |service: &str, filter: &str| {
        observe(service, persisted - HOUR_NANOS, live + HOUR_NANOS, filter)
    };
    let rows = |spans: &[(&str, i64)]| {
        spans
            .iter()
            .map(|(name, started)| vec![(*name).to_owned(), started.to_string()])
            .collect::<Vec<_>>()
    };
    let chat = "kind = 3 AND gen_ai_operation_name = 'chat'";
    let tool = "kind = 1 AND gen_ai_operation_name = 'execute_tool'";
    let cases = [
        (
            "chat spans",
            &owner_reader,
            window(OWNER, chat),
            rows(&[
                ("chat claude-opus-5", persisted),
                ("chat claude-opus-5", live),
            ]),
        ),
        (
            "tool-call spans",
            &owner_reader,
            window(OWNER, tool),
            rows(&[
                ("execute_tool search", persisted + 100_000),
                ("execute_tool search", live + 100_000),
            ]),
        ),
        (
            "spans without an operation",
            &owner_reader,
            window(OWNER, "kind = 1 AND gen_ai_operation_name IS NULL"),
            rows(&[
                ("unnamed", persisted + 200_000),
                ("unnamed", live + 200_000),
            ]),
        ),
        (
            "a chat kind with a tool operation",
            &owner_reader,
            window(OWNER, "kind = 3 AND gen_ai_operation_name = 'execute_tool'"),
            Vec::new(),
        ),
        (
            "the neighbour's chat span",
            &neighbour_reader,
            window(NEIGHBOUR, chat),
            rows(&[("chat claude-opus-5", neighbouring)]),
        ),
    ];

    let telemetry = cluster.telemetry();
    let checkpoint = telemetry.checkpoint()?;
    for (case, client, sql, expected) in &cases {
        let (_, actual) = run_rows(client, sql).await?;
        if &actual != expected {
            return Err(format!("{case}: expected {expected:?}, saw {actual:?}").into());
        }
    }
    let reads = |node: &WyrdTestServer| node.object_reads_for_test().ranged_reads();
    let reads_before = (reads(writer_node), reads(reader_node));
    let (_, disjoint) = run_rows(&owner_reader, &observe(OWNER, 0, HOUR_NANOS, chat)).await?;
    if !disjoint.is_empty() {
        return Err(format!("a window no span overlaps returned {disjoint:?}").into());
    }
    if (reads(writer_node), reads(reader_node)) != reads_before {
        return Err("a window no span overlaps opened an object".into());
    }
    let warnings = telemetry
        .spans_since(&checkpoint)
        .into_iter()
        .flat_map(|span| span.events)
        .filter(|event| {
            event
                .attributes
                .get("level")
                .is_some_and(|level| level == "WARN")
        })
        .filter(|event| event.name.contains("values to array"))
        .map(|event| event.name)
        .collect::<Vec<_>>();
    if !warnings.is_empty() {
        return Err(format!("statistics conversion warned: {warnings:?}").into());
    }
    cluster.shutdown().await?;
    Ok(())
}

/// Bound on every source transition the source-consistency journeys wait for.
const SOURCE_TRANSITION_BOUND: Duration = Duration::from_mins(1);

/// Returns how many live captures the cluster's Scribes currently retain.
fn retained_captures(cluster: &WyrdTestCluster) -> usize {
    let mut retained = 0;
    for server in cluster.servers() {
        if let Some(scribe) = server.state().bifrost_ingest() {
            retained += scribe.tail_service().retained_captures_for_test();
        }
    }
    retained
}

/// Waits until every Scribe has released every capture.
///
/// A capture is released by a task its query's last plan spawns on drop, so
/// release follows the terminal shortly rather than synchronously.
///
/// # Errors
///
/// Returns an error naming `case` when a capture is still retained at the
/// bound.
async fn captures_released(cluster: &WyrdTestCluster, case: &str) -> Result<(), JourneyError> {
    let deadline = tokio::time::Instant::now() + SOURCE_TRANSITION_BOUND;
    loop {
        let retained = retained_captures(cluster);
        if retained == 0 {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("{case}: {retained} captures were never released").into());
        }
        tokio::time::sleep(crate::distributed::SETTLEMENT_INTERVAL).await;
    }
}

/// Drains one public query stream and returns its ids once it succeeds.
///
/// # Errors
///
/// Returns an error when the stream fails or ends other than `Success`.
async fn drained_ids(
    mut stream: wyrd_client::bifrost::QueryResultStream,
) -> Result<Vec<i64>, JourneyError> {
    let mut ids = Vec::new();
    while let Some(batch) = stream.next_batch().await? {
        let column = batch
            .column_by_name("id")
            .and_then(|column| column.as_any().downcast_ref::<Int64Array>())
            .ok_or("query result id column is not Int64")?;
        ids.extend(column.iter().flatten());
    }
    let terminal = stream.terminal().ok_or("query terminal missing")?;
    if terminal.outcome != wyrd_spec::vala::api::QueryTerminalOutcome::Success {
        return Err(format!("the query ended {:?}", terminal.error).into());
    }
    Ok(ids)
}

/// Requires `ids` to be exactly `expected`, each identity once, in any order.
///
/// Sorting without deduplicating keeps a repeated identity visible, so a
/// source read twice fails as surely as a source read never.
///
/// # Errors
///
/// Returns an error naming `case` when an identity is missing or repeated.
fn expect_exact(case: &str, mut ids: Vec<i64>, expected: &[i64]) -> Result<(), JourneyError> {
    ids.sort_unstable();
    if ids != expected {
        return Err(format!("{case}: expected each of {expected:?} once, saw {ids:?}").into());
    }
    Ok(())
}

/// A source change never changes which rows a query returns.
///
/// Node 0's Scribe owns every row; node 1's Oracle reads them over the peer
/// network, so each capture crosses the real private plane. Rows are
/// appended one batch at a time, then moved into published files at three
/// points of a query's life:
///
/// - before the query reads its cut, so the file alone supplies them;
/// - while the query holds its pinned cut, before it captures the live
///   sources — the publication removes the table's last live partition, so
///   the capture is empty and reports a newer publication revision than the
///   cached cut, so the Oracle evicts that cut and repins exactly once, the
///   only cut read of the query;
/// - after the selection is validated, while the Scribe is paused between
///   batches of an open read, so the retained capture keeps serving them.
///
/// Every case returns each acknowledged identity exactly once, and every
/// capture is released when its query ends.
///
/// # Panics
///
/// Panics when any case loses or repeats an identity.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn source_transitions_preserve_exact_rows() {
    Box::pin(prove_source_transitions())
        .await
        .expect("every source transition preserves exact rows");
}

/// Drives the three publication timings of
/// [`source_transitions_preserve_exact_rows`].
///
/// # Errors
///
/// Returns a cluster, client, ingest, flush, or query error, or an error
/// naming the case whose rows or retries differ.
async fn prove_source_transitions() -> Result<(), JourneyError> {
    let cluster = WyrdTestCluster::start_spec(BifrostClusterSpec::three_mixed()).await?;
    let tenant = cluster.data_tenant_id();
    let table = unique_table("source_transitions");
    let fqn = format!("bifrost.bifrost.{table}");
    let sql = format!("SELECT id FROM {fqn}");
    let writer_node = cluster.server(0).ok_or("missing node 0")?;
    register_table(writer_node, tenant, &table).await?;
    let writer = client(writer_node, "source-transitions-writer").await?;
    cluster.refresh_oracle_snapshots().await?;
    let reader_node = cluster.server(1).ok_or("missing node 1")?;
    let reader = client(reader_node, "source-transitions-reader").await?;
    let query = wyrd_client::Bifrost::query_only(&reader);

    // 1. Published before the cut is read.
    for id in 1..=3 {
        crate::distributed::append_live_row(&writer, &fqn, id, None).await?;
    }
    writer_node.flush_bifrost().await?;
    expect_exact(
        "published before the cut",
        query_ids(&reader, &fqn, None).await?,
        &[1, 2, 3],
    )?;

    // 2. Published while the query holds its pinned cut, before capture.
    for id in 11..=13 {
        crate::distributed::append_live_row(&writer, &fqn, id, None).await?;
    }
    let engine = reader_node
        .state()
        .bifrost_query()
        .map(|query| Arc::clone(query.engine()))
        .ok_or("node 1 composes no Oracle")?;
    let context = query_context(tenant)?;
    let pause = Arc::new(bifrost_oracle::oracle::OraclePreparationPause::new(
        context.request_id.clone(),
    ));
    // Forge promotes case 1's file on the publication hint; its settlement
    // marks the file compacted and evicts every Oracle's cached cut in the
    // same commit. Wait for it, then until a query is served from the warm
    // cache.
    tokio::time::timeout(SOURCE_TRANSITION_BOUND, async {
        while file_tier_counts(&cluster, tenant, &table).await?.1 != 0 {
            tokio::time::sleep(crate::distributed::SETTLEMENT_INTERVAL).await;
        }
        Ok::<_, JourneyError>(())
    })
    .await
    .map_err(|_| "published during acquisition: case 1's file was never promoted")??;
    tokio::time::timeout(SOURCE_TRANSITION_BOUND, async {
        loop {
            bifrost_oracle::catalog::reset_cut_reads_for_test();
            query_ids(&reader, &fqn, None).await?;
            if bifrost_oracle::catalog::reset_cut_reads_for_test() == 0 {
                return Ok::<_, JourneyError>(());
            }
        }
    })
    .await
    .map_err(|_| "published during acquisition: the cut never stayed cached")??;
    engine.bind_preparation_pause_for_test(Some(Arc::clone(&pause)))?;
    let held = crate::distributed::held_query_ids(&engine, context, sql.clone());
    let publish = async {
        tokio::time::timeout(SOURCE_TRANSITION_BOUND, async {
            while pause.observed_deadline_ms().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "the query never reached its post-pin hold")?;
        writer_node.flush_bifrost().await?;
        pause.release();
        Ok::<_, JourneyError>(())
    };
    let (ids, published) = tokio::join!(held, publish);
    engine.bind_preparation_pause_for_test(None)?;
    published?;
    expect_exact("published during acquisition", ids?, &[1, 2, 3, 11, 12, 13])?;
    let cut_reads = bifrost_oracle::catalog::reset_cut_reads_for_test();
    if cut_reads != 1 {
        return Err(format!(
            "published during acquisition: expected the warm cut to cost no read and \
             its one repin after the Scribe's newer revision one read, saw {cut_reads}"
        )
        .into());
    }
    captures_released(&cluster, "published during acquisition").await?;

    // 3. Published after validation, while an open read is paused.
    for id in 21..=23 {
        crate::distributed::append_live_row(&writer, &fqn, id, None).await?;
    }
    let stream =
        crate::distributed::open_paused_live_query(&query, &sql, "published after validation")
            .await?;
    let drain = tokio::spawn(drained_ids(stream));
    writer_node.flush_bifrost().await?;
    bifrost_oracle::scribe::tail_rpc::scribe_live_production_pause_for_test().release();
    expect_exact(
        "published after validation",
        drain.await??,
        &[1, 2, 3, 11, 12, 13, 21, 22, 23],
    )?;
    captures_released(&cluster, "published after validation").await?;

    // 4. Cross-shard transition: two Scribes hold live rows, then one shard
    //    publishes while the other remains live.
    let second_writer_node = cluster.server(2).ok_or("missing node 2")?;
    let second_writer = client(second_writer_node, "source-transitions-writer-2").await?;
    crate::distributed::append_live_row(&writer, &fqn, 31, None).await?;
    crate::distributed::append_live_row(&second_writer, &fqn, 32, None).await?;
    expect_exact(
        "cross-shard live rows",
        query_ids(&reader, &fqn, None).await?,
        &[1, 2, 3, 11, 12, 13, 21, 22, 23, 31, 32],
    )?;
    captures_released(&cluster, "cross-shard live rows").await?;
    writer_node.flush_bifrost().await?;
    expect_exact(
        "cross-shard partial publication",
        query_ids(&reader, &fqn, None).await?,
        &[1, 2, 3, 11, 12, 13, 21, 22, 23, 31, 32],
    )?;
    captures_released(&cluster, "cross-shard partial publication").await?;

    // 5. Unrelated-table publication never refuses or evicts this table's cut.
    let unrelated = unique_table("source_transitions_unrelated");
    let unrelated_fqn = format!("bifrost.bifrost.{unrelated}");
    register_table(writer_node, tenant, &unrelated).await?;
    tokio::time::timeout(SOURCE_TRANSITION_BOUND, async {
        loop {
            bifrost_oracle::catalog::reset_cut_reads_for_test();
            query_ids(&reader, &fqn, None).await?;
            if bifrost_oracle::catalog::reset_cut_reads_for_test() == 0 {
                return Ok::<_, JourneyError>(());
            }
        }
    })
    .await
    .map_err(|_| "unrelated publication: cut never warmed")??;
    crate::distributed::append_live_row(&writer, &unrelated_fqn, 999, None).await?;
    writer_node.flush_bifrost().await?;
    bifrost_oracle::catalog::reset_cut_reads_for_test();
    expect_exact(
        "unrelated-table publication",
        query_ids(&reader, &fqn, None).await?,
        &[1, 2, 3, 11, 12, 13, 21, 22, 23, 31, 32],
    )?;
    let unrelated_cut_reads = bifrost_oracle::catalog::reset_cut_reads_for_test();
    if unrelated_cut_reads != 0 {
        return Err(format!(
            "unrelated-table publication evicted or reread the queried table's cut: {unrelated_cut_reads}"
        )
        .into());
    }
    captures_released(&cluster, "unrelated-table publication").await?;
    cluster.shutdown().await?;
    Ok(())
}

/// Every statement selects its own sources on a TLS node, warm template or not.
///
/// Two mixed nodes with peer TLS run together (`node 0` owns the queried
/// Oracle and a co-located Scribe; `node 1` owns a remote Scribe). A bulk-only
/// starting cut (with zero prior Scribe generations) warms the persisted
/// physical template; then:
///
/// - the first Scribe appends ever land on both `node 0` (local) and `node 1`
///   (remote), and the next query on `node 0` captures its local Scribe
///   through the trusted in-process handle AND `node 1` over authenticated
///   peer transport in the same TLS statement, returning every row and
///   replanning instead of restoring the persisted-only template;
/// - both nodes flush while a query holds its pinned cut, so its captures
///   are empty yet report a newer publication revision: the Oracle evicts the
///   cut, repins once, and returns every identity exactly once.
///
/// Every capture is released when its query ends.
///
/// # Panics
///
/// Panics when a statement omits or repeats an identity, a co-located
/// participant is not captured in-process, a remote participant is not
/// captured over authenticated transport, or a capture leaks.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn tls_node_selects_local_sources_per_statement() {
    Box::pin(prove_tls_local_selection())
        .await
        .expect("every statement selects its own sources under TLS");
}

/// Drives [`tls_node_selects_local_sources_per_statement`].
///
/// # Errors
///
/// Returns a cluster, client, ingest, flush, or query error, or an error
/// naming the observation that differs.
async fn prove_tls_local_selection() -> Result<(), JourneyError> {
    let cluster = WyrdTestCluster::start_spec(BifrostClusterSpec::for_targets(&[
        ServerTarget::Combined,
        ServerTarget::BifrostIngest,
    ]))
    .await?;
    let tenant = cluster.data_tenant_id();
    let table = unique_table("tls_local_selection");
    let fqn = format!("bifrost.bifrost.{table}");
    let node = cluster.server(0).ok_or("missing node 0")?;
    let peer = cluster.server(1).ok_or("missing node 1")?;
    register_table(node, tenant, &table).await?;
    let caller = client(node, "tls-local-selection").await?;
    let peer_writer = client(peer, "tls-local-selection-peer").await?;

    // Seed a bulk-only starting cut before any Scribe generation exists.
    let bulk_schema = journey_schema();
    let bulk_batch = RecordBatch::try_new(
        Arc::clone(&bulk_schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3])),
            Arc::new(arrow::array::StringArray::from(vec!["one", "two", "three"])),
            Arc::new(arrow::array::StringArray::from(vec![
                unused_payload(1),
                unused_payload(2),
                unused_payload(3),
            ])),
        ],
    )?;
    let bifrost = wyrd_client::Bifrost::connect_with(
        &caller,
        wyrd_client::bifrost::BifrostOptions {
            table: Some(wyrd_client::bifrost::TableConfig::from_arrow(
                &fqn,
                Arc::clone(&bulk_schema),
            )?),
            ..wyrd_client::bifrost::BifrostOptions::default()
        },
    )
    .await?;
    bifrost
        .bulk_load(
            &wyrd_spec::vala::api::BifrostTableName::new(fqn.clone()),
            &bulk_schema,
            futures_util::stream::iter([Ok::<_, std::io::Error>(bulk_batch)]),
            wyrd_client::bifrost::BulkLoadOptions::default(),
        )
        .await?;
    cluster.refresh_oracle_snapshots().await?;

    tokio::time::timeout(SOURCE_TRANSITION_BOUND, async {
        bifrost_oracle::oracle::reset_physical_template_restores_for_test();
        loop {
            expect_exact(
                "warm persisted template",
                query_ids(&caller, &fqn, None).await?,
                &[1, 2, 3],
            )?;
            if bifrost_oracle::oracle::reset_physical_template_restores_for_test() > 0 {
                return Ok::<_, JourneyError>(());
            }
        }
    })
    .await
    .map_err(|_| "the persisted physical template was never restored")??;

    // 1. First Scribe appends ever (local on node 0 + remote on node 1) are
    //    both read on the warm path in the same TLS statement, by a principal
    //    who did not warm it and whose authority is of a later revision. Each
    //    fragment presents that authority, so a listing taken under any other
    //    would refuse it.
    let peer_footers_before = peer
        .state()
        .bifrost_ingest()
        .ok_or("node 1 composes no Scribe")?
        .fragment_inspection()
        .1;
    wyrd_server_bifrost::oracle::reset_local_tail_captures_for_test();
    crate::distributed::append_live_row(&caller, &fqn, 4, None).await?;
    crate::distributed::append_live_row(&peer_writer, &fqn, 5, None).await?;
    let second_reader = client(node, "tls-local-selection-second").await?;
    expect_exact(
        "first small acknowledged row",
        query_ids(&second_reader, &fqn, None).await?,
        &[1, 2, 3, 4, 5],
    )?;
    if wyrd_server_bifrost::oracle::reset_local_tail_captures_for_test() == 0 {
        return Err("the co-located Scribe was not captured in-process under TLS".into());
    }
    let peer_footers_after = peer
        .state()
        .bifrost_ingest()
        .ok_or("node 1 composes no Scribe")?
        .fragment_inspection()
        .1;
    if peer_footers_after <= peer_footers_before {
        return Err(
            "the remote Scribe was not captured over authenticated peer transport under TLS".into(),
        );
    }
    captures_released(&cluster, "first small acknowledged row").await?;

    // 2. An empty capture at a newer publication revision repins once.
    let engine = node
        .state()
        .bifrost_query()
        .map(|query| Arc::clone(query.engine()))
        .ok_or("node 0 composes no Oracle")?;
    tokio::time::timeout(SOURCE_TRANSITION_BOUND, async {
        loop {
            bifrost_oracle::catalog::reset_cut_reads_for_test();
            query_ids(&caller, &fqn, None).await?;
            if bifrost_oracle::catalog::reset_cut_reads_for_test() == 0 {
                return Ok::<_, JourneyError>(());
            }
        }
    })
    .await
    .map_err(|_| "empty newer capture: the cut never stayed cached")??;
    let context = query_context(tenant)?;
    let pause = Arc::new(bifrost_oracle::oracle::OraclePreparationPause::new(
        context.request_id.clone(),
    ));
    engine.bind_preparation_pause_for_test(Some(Arc::clone(&pause)))?;
    let held =
        crate::distributed::held_query_ids(&engine, context, format!("SELECT id FROM {fqn}"));
    let publish = async {
        tokio::time::timeout(SOURCE_TRANSITION_BOUND, async {
            while pause.observed_deadline_ms().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "the query never reached its post-pin hold")?;
        node.flush_bifrost().await?;
        peer.flush_bifrost().await?;
        pause.release();
        Ok::<_, JourneyError>(())
    };
    let (ids, published) = tokio::join!(held, publish);
    engine.bind_preparation_pause_for_test(None)?;
    published?;
    expect_exact("empty newer capture", ids?, &[1, 2, 3, 4, 5])?;
    let cut_reads = bifrost_oracle::catalog::reset_cut_reads_for_test();
    if cut_reads != 1 {
        return Err(format!(
            "empty newer capture: expected exactly the one repin read, saw {cut_reads}"
        )
        .into());
    }
    captures_released(&cluster, "empty newer capture").await?;
    cluster.shutdown().await?;
    Ok(())
}

/// A selection that is invalid, refused, lost, or abandoned never becomes a
/// successful read, and every capture it took is released.
///
/// Node 0's Scribe owns live rows; node 1's Oracle reads them. In turn:
///
/// - a selection whose publication revision moved during acquisition is
///   discarded and repinned before any row, so the query still succeeds;
/// - a capture lost when its fragment opens fails the query with no row
///   accepted, and no fresh live read replaces it;
/// - a query cancelled while its open read is paused stops its Scribe
///   producer;
/// - a listing that fails on one table releases nothing it holds.
///
/// After each case the Scribe retains no capture. A foreign or substituted
/// capture reference is refused at the Scribe by
/// `scribe::tail_rpc::tests::a_capture_is_opened_only_by_its_query`, and an
/// unreleased capture expires by
/// `scribe::tail_rpc::tests::an_unreleased_capture_expires_at_its_deadline`,
/// because neither needs cross-boundary state to observe; a publication whose outcome is unknown refuses
/// capture by `scribe::hot_source::tests::a_publishing_generation_refuses_capture_until_it_settles`,
/// because an unknown commit outcome cannot be forced through a real
/// Postgres commit from a journey.
///
/// # Panics
///
/// Panics when a case reaches another terminal or leaks a capture.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn unvalidated_captures_fail_before_rows_and_release_resources() {
    Box::pin(prove_unvalidated_captures())
        .await
        .expect("unvalidated captures fail and release");
}

/// Drives the cases of
/// [`unvalidated_captures_fail_before_rows_and_release_resources`].
///
/// # Errors
///
/// Returns a cluster, client, ingest, or query error, or an error naming the
/// case whose terminal or retained captures differ.
async fn prove_unvalidated_captures() -> Result<(), JourneyError> {
    let cluster = WyrdTestCluster::start_spec(BifrostClusterSpec::three_mixed()).await?;
    let tenant = cluster.data_tenant_id();
    let table = unique_table("unvalidated_captures");
    let fqn = format!("bifrost.bifrost.{table}");
    let sql = format!("SELECT id FROM {fqn}");
    let writer_node = cluster.server(0).ok_or("missing node 0")?;
    register_table(writer_node, tenant, &table).await?;
    let writer = client(writer_node, "unvalidated-captures-writer").await?;
    cluster.refresh_oracle_snapshots().await?;
    let reader_node = cluster.server(1).ok_or("missing node 1")?;
    let reader = client(reader_node, "unvalidated-captures-reader").await?;
    let query = wyrd_client::Bifrost::query_only(&reader);
    for id in 1..=3 {
        crate::distributed::append_live_row(&writer, &fqn, id, None).await?;
    }

    // A moved revision is retried before output under the same deadline.
    let engine = reader_node
        .state()
        .bifrost_query()
        .map(|query| Arc::clone(query.engine()))
        .ok_or("node 1 composes no Oracle")?;
    let context = query_context(tenant)?;
    let pause = Arc::new(bifrost_oracle::oracle::OraclePreparationPause::new(
        context.request_id.clone(),
    ));
    engine.bind_preparation_pause_for_test(Some(Arc::clone(&pause)))?;
    for id in 4..=5 {
        crate::distributed::append_live_row(&writer, &fqn, id, None).await?;
    }
    let held = crate::distributed::held_query_ids(&engine, context, sql.clone());
    let publish = async {
        tokio::time::timeout(SOURCE_TRANSITION_BOUND, async {
            while pause.observed_deadline_ms().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "the query never reached its post-pin hold")?;
        // Publishes 1..=5 while 6 stays live, so the moved revision is
        // detected with a non-empty capture.
        writer_node.flush_bifrost().await?;
        crate::distributed::append_live_row(&writer, &fqn, 6, None).await?;
        pause.release();
        Ok::<_, JourneyError>(())
    };
    let (ids, published) = tokio::join!(held, publish);
    engine.bind_preparation_pause_for_test(None)?;
    published?;
    expect_exact("moved revision", ids?, &[1, 2, 3, 4, 5, 6])?;
    captures_released(&cluster, "moved revision").await?;

    // A capture lost when its fragment opens fails the query before a row.
    wyrd_server_bifrost::oracle::arm_scribe_fragment_fault_for_test(
        wyrd_server_bifrost::oracle::ScribeFragmentFault::UnavailableBeforeRows,
    );
    let lost = crate::distributed::observe_query(&reader, &sql).await?;
    crate::distributed::expect_failed("capture lost at open", &lost)?;
    if lost.ids.iter().any(|id| *id >= 6) {
        return Err(format!(
            "capture lost at open: live rows were accepted {:?}",
            lost.ids
        )
        .into());
    }
    captures_released(&cluster, "capture lost at open").await?;

    // Cancelling a query with a paused open read releases its capture. The
    // producer pauses after its first batch, holding the read open.
    crate::distributed::append_live_row(&writer, &fqn, 7, None).await?;
    let stream = crate::distributed::open_paused_live_query(&query, &sql, "cancelled read").await?;
    if retained_captures(&cluster) == 0 {
        return Err("cancelled read: the open query retains no capture".into());
    }
    drop(stream);
    bifrost_oracle::scribe::tail_rpc::scribe_live_production_pause_for_test().release();
    captures_released(&cluster, "cancelled read").await?;

    // A listing failure fails over to the listing-time degrade and leaks
    // nothing it captured.
    reader_node.set_tail_discovery_unavailable_for_test(true);
    let degraded = crate::distributed::observe_query(&reader, &sql).await;
    reader_node.set_tail_discovery_unavailable_for_test(false);
    let degraded = degraded?;
    if degraded.outcome != wyrd_spec::vala::api::QueryTerminalOutcome::Degraded {
        return Err(format!(
            "failed listing: expected Degraded, saw {:?}",
            degraded.outcome
        )
        .into());
    }
    captures_released(&cluster, "failed listing").await?;
    cluster.shutdown().await?;
    Ok(())
}

/// Scenario 3.1: `wyrd.bloom.v2` single-pass `ScanSizer` pruning drops
/// non-matching files before `DataSourceExec` on warm caches, collapses
/// scanned files to surviving files, and preserves truthful pruning metrics
/// across `=`, `IN (...)`, and absent-key lookups.
#[tokio::test]
async fn bloom_v2_single_pass_pruning_drops_non_matching_files() -> Result<(), JourneyError> {
    let cluster = WyrdTestCluster::start_spec(BifrostClusterSpec::one_mixed()).await?;
    let server = cluster.server(0).ok_or("missing node 0")?;
    let tenant = cluster.data_tenant_id();
    let table = unique_table("bloom_v2_pruning");
    let fqn = format!("bifrost.bifrost.{table}");

    let schema = Arc::new(Schema::new(vec![
        Field::new(
            EVENT_TIME,
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("id", DataType::Int64, false),
        Field::new("trace_id", DataType::Utf8, false),
    ]));
    super::support::register(
        server,
        tenant,
        &table,
        schema
            .fields()
            .iter()
            .map(|field| field.as_ref().clone())
            .collect(),
        Some(timed_layout_with(Vec::new(), vec!["trace_id".to_owned()])),
    )
    .await?;

    let rows = writer(server, "bloom-v2-writer").await?;
    let reader = client(server, "bloom-v2-reader").await?;

    // Publish 4 separate files whose `trace_id` min/max bounds all span
    // ["trace-0000", "trace-zzzz"] so min/max statistics cannot prune any file;
    // only `wyrd.bloom.v2` can drop the 3 non-matching files.
    for file_idx in 0_i64..4 {
        let base_id = file_idx * 100;
        let payload = [
            serde_json::json!({
                "event_time": "2026-10-06T00:00:01Z",
                "id": base_id,
                "trace_id": "trace-0000",
            }),
            serde_json::json!({
                "event_time": "2026-10-06T00:00:02Z",
                "id": base_id + 1,
                "trace_id": format!("trace-file-{file_idx}-0001"),
            }),
            serde_json::json!({
                "event_time": "2026-10-06T00:00:03Z",
                "id": base_id + 2,
                "trace_id": "trace-zzzz",
            }),
        ]
        .into_iter()
        .map(|row| row.to_string().into_bytes())
        .collect::<Vec<_>>();
        rows.write(&fqn, &schema, payload).await?;
        server.flush_bifrost().await?;
    }
    cluster.refresh_oracle_snapshots().await?;

    // Cold query warms footers, RangeCache (single packed wyrd.bloom.v2 segment
    // per file), and the cross-query OpenedVortexFileCache.
    let target_sql =
        format!("SELECT id FROM {fqn} WHERE trace_id = 'trace-file-2-0001' ORDER BY id");
    run_case(
        &cluster,
        &reader,
        FilterCase {
            name: "cold equality".to_owned(),
            sql: target_sql.clone(),
            expected: vec![201],
        },
    )
    .await?;

    // Warm equality: 3 of 4 files dropped before DataSourceExec; 1 file scanned.
    let warm_eq = run_case(
        &cluster,
        &reader,
        FilterCase {
            name: "warm equality".to_owned(),
            sql: target_sql,
            expected: vec![201],
        },
    )
    .await?;
    expect_measure("warm equality", "files", warm_eq.files, 1.0)?;
    if warm_eq.row_groups_pruned < 3.0 {
        return Err(format!(
            "warm equality must preserve truthful pruning metrics (>= 3), got {warm_eq:?}"
        )
        .into());
    }

    // Warm IN (...): 2 of 4 files survive; 2 dropped before DataSourceExec.
    let warm_in = run_case(
        &cluster,
        &reader,
        FilterCase {
            name: "warm IN".to_owned(),
            sql: format!(
                "SELECT id FROM {fqn} WHERE trace_id IN ('trace-file-1-0001', 'trace-file-3-0001') ORDER BY id"
            ),
            expected: vec![101, 301],
        },
    )
    .await?;
    expect_measure("warm IN", "files", warm_in.files, 2.0)?;
    if warm_in.row_groups_pruned < 2.0 {
        return Err(format!(
            "warm IN must preserve truthful pruning metrics (>= 2), got {warm_in:?}"
        )
        .into());
    }

    // Warm absent key within min/max bounds: all 4 files dropped before DataSourceExec.
    let warm_absent = run_case(
        &cluster,
        &reader,
        FilterCase {
            name: "warm absent".to_owned(),
            sql: format!("SELECT id FROM {fqn} WHERE trace_id = 'trace-5000-absent' ORDER BY id"),
            expected: Vec::new(),
        },
    )
    .await?;
    expect_measure("warm absent", "files", warm_absent.files, 0.0)?;
    if warm_absent.row_groups_pruned < 4.0 {
        return Err(format!(
            "warm absent must preserve truthful pruning metrics (>= 4), got {warm_absent:?}"
        )
        .into());
    }

    cluster.shutdown().await?;
    Ok(())
}
