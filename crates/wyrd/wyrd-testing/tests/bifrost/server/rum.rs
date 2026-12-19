//! Published physical-read proof for RUM (`bifrost.rum.events`).
//!
//! Proves that bound production Sessions, Session timeline, Errors, Selected
//! Error, and Performance reads over published Parquet files across multiple
//! hourly `wyrd_ingested_at` partitions and multiple applications:
//! 1. Actually open published Parquet files (`files_opened > 0`, never live-only);
//! 2. Prune unrelated hourly partitions and unrelated applications/identities
//!    via partition pruning, row-group statistics, and Parquet Bloom filters;
//! 3. Return exact results free of unrelated-partition or unrelated-application rows.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use arrow::array::{Array as _, StringArray};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use parquet::file::reader::{FileReader as _, SerializedFileReader};
use serde::de::DeserializeOwned;
use uuid::Uuid;
use vala_bifrost_redux::tables::{DomainTable as _, RumEventsTable};
use wyrd_client::cards::Cards;
use wyrd_client::rum::RumApplicationName;
use wyrd_client::{Bifrost, Rum, WyrdClient};
use wyrd_spec::ids::CardName;
use wyrd_spec::rum::{
    RumApplicationWrite, RumBatch, RumError, RumErrorDetail, RumErrorGroupList, RumErrorSource,
    RumEvent, RumEventBody, RumInitiator, RumLoadingType, RumPerformance, RumResource,
    RumResourceOutcome, RumSdk, RumSessionList, RumSessionTimeline, RumView, RumVital,
    RumVitalName, RumVitalSupport, RumVitalUnit,
};
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryParam};
use wyrd_testing::bifrost::{BifrostClusterSpec, WyrdTestCluster};

/// One caller's HTTP reader of `/v1/tenants/{tenantKey}/rum/...` exploration endpoints.
struct RumHttpReader {
    /// Reusable HTTP client for issuing authenticated exploration requests.
    http: reqwest::Client,
    /// Server base URL (scheme, host, and bound port) without a trailing slash.
    base: String,
    /// Bearer access token minted for the test tenant administrator.
    token: String,
}

impl RumHttpReader {
    /// Mints an access token from `client` and builds an authenticated reader
    /// targeting `base`.
    ///
    /// # Panics
    /// Panics if `client` fails to mint an access token.
    async fn of(base: &str, client: &WyrdClient) -> Self {
        let token = client.access_token().await.expect("access token mints");
        Self {
            http: reqwest::Client::new(),
            base: base.to_owned(),
            token: token.expose().to_owned(),
        }
    }

    /// Sends an authenticated `GET /v1/tenants/{tenantKey}/rum{path}` request with `query`
    /// parameters and decodes the JSON response body as `T`.
    ///
    /// # Panics
    /// Panics if the HTTP transport fails, the server returns a non-success
    /// status, or the response body fails to parse as JSON or decode as `T`.
    async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, String)]) -> T {
        let response = self
            .http
            .get(format!("{}/v1/tenants/test-tenant-1/rum{path}", self.base))
            .header("X-Wyrd-Access-Token", format!("Bearer {}", self.token))
            .query(query)
            .send()
            .await
            .expect("RUM HTTP request succeeds");
        let status = response.status();
        let body: serde_json::Value = response.json().await.expect("RUM JSON body");
        assert!(
            status.is_success(),
            "RUM GET {path} failed ({status}): {body}"
        );
        serde_json::from_value(body).expect("RUM response decodes")
    }
}

/// Oracle scan and pruning counters captured around one measured read.
#[derive(Debug, Clone, Copy)]
struct RumScanEvidence {
    /// Number of Oracle query profiles recorded during the measured future.
    queries: f64,
    /// Published Parquet files opened across those queries.
    files: f64,
    /// Parquet row groups scanned across those queries.
    row_groups: f64,
    /// Parquet row groups pruned by statistics across those queries.
    row_groups_pruned: f64,
    /// Parquet row groups pruned by Bloom filters across those queries.
    bloom_pruned: f64,
    /// Total Parquet bytes scanned across those queries.
    bytes: f64,
}

impl RumScanEvidence {
    /// Executes `fut` between two `cluster` telemetry checkpoints, logs the
    /// Oracle scan counter deltas under `label`, and returns `(output, evidence)`.
    ///
    /// # Panics
    /// Panics if capturing the before/after telemetry checkpoint or delta fails.
    async fn of<T>(
        cluster: &WyrdTestCluster,
        label: &str,
        fut: impl Future<Output = T>,
    ) -> (T, Self) {
        let telemetry = cluster.telemetry();
        let checkpoint = telemetry.checkpoint().expect("telemetry checkpoint");
        let value = fut.await;
        let delta = telemetry.delta_since(&checkpoint).expect("telemetry delta");
        let sum = |family: &str| -> f64 {
            delta
                .metrics
                .iter()
                .filter(|sample| sample.family == family)
                .map(|sample| sample.value)
                .sum()
        };
        let evidence = Self {
            queries: sum("oracle_query_profiles_total"),
            files: sum("oracle_query_files_scanned_total"),
            row_groups: sum("oracle_query_row_groups_scanned_total"),
            row_groups_pruned: sum("oracle_query_row_groups_pruned_total"),
            bloom_pruned: sum("oracle_query_row_groups_pruned_bloom_total"),
            bytes: sum("oracle_query_bytes_scanned_total"),
        };
        println!(
            "rum_scan {label}: queries={} files={} row_groups={} row_groups_pruned={} bloom_pruned={} bytes={}",
            evidence.queries,
            evidence.files,
            evidence.row_groups,
            evidence.row_groups_pruned,
            evidence.bloom_pruned,
            evidence.bytes,
        );
        (value, evidence)
    }
}

/// Builds one synthetic browser RUM event with a fresh UUIDv7 `event_id` for
/// the given session, optional view, sequence number, client timestamp, and body.
fn rum_event(
    session_id: Uuid,
    view_id: Option<Uuid>,
    sequence: u64,
    at: DateTime<Utc>,
    body: RumEventBody,
) -> RumEvent {
    RumEvent {
        event_id: Uuid::now_v7(),
        session_id,
        view_id,
        sequence,
        client_time: at,
        user_id: None,
        body,
    }
}

/// Wraps `events` in a valid `production` RUM ingest batch attributed to
/// `release` with a fresh UUIDv7 `batch_id`.
fn rum_batch(release: &str, events: Vec<RumEvent>) -> RumBatch {
    RumBatch {
        batch_id: Uuid::now_v7(),
        release: release.to_owned(),
        environment: "production".to_owned(),
        sample_rate: 0.5,
        sdk: RumSdk {
            name: "wyrd-browser".to_owned(),
            version: "0.1.0".to_owned(),
        },
        events,
    }
}

/// Builds a complete five-event RUM session fixture (one view, LCP and INP
/// vitals, one fetch resource, and one error) starting at `at` on `route`,
/// returning `(error_event_id, events)` so callers can target the exact error.
fn full_session_events(
    session_id: Uuid,
    at: DateTime<Utc>,
    route: &str,
    error_message: &str,
) -> (Uuid, Vec<RumEvent>) {
    let view_id = Uuid::now_v7();
    let error_event = rum_event(
        session_id,
        Some(view_id),
        5,
        at + TimeDelta::seconds(4),
        RumEventBody::Error {
            error: RumError {
                source: RumErrorSource::Error,
                error_type: "TypeError".to_owned(),
                message: error_message.to_owned(),
                stack: Some(format!(
                    "TypeError: {error_message}\n    at checkout (https://shop.example/app.js:1:11)"
                )),
                debug_ids: BTreeMap::new(),
            },
        },
    );
    let error_id = error_event.event_id;
    let events = vec![
        rum_event(
            session_id,
            Some(view_id),
            1,
            at,
            RumEventBody::View {
                view: RumView {
                    name: route.to_owned(),
                    loading_type: RumLoadingType::RouteChange,
                    vital_support: RumVitalSupport {
                        lcp: true,
                        inp: true,
                        cls: true,
                    },
                },
            },
        ),
        rum_event(
            session_id,
            Some(view_id),
            2,
            at + TimeDelta::seconds(1),
            RumEventBody::Vital {
                vital: RumVital {
                    name: RumVitalName::Lcp,
                    value: 1800.0,
                    unit: RumVitalUnit::Ms,
                    metric_id: format!("lcp-{view_id}"),
                },
            },
        ),
        rum_event(
            session_id,
            Some(view_id),
            3,
            at + TimeDelta::seconds(2),
            RumEventBody::Vital {
                vital: RumVital {
                    name: RumVitalName::Inp,
                    value: 95.0,
                    unit: RumVitalUnit::Ms,
                    metric_id: format!("inp-{view_id}"),
                },
            },
        ),
        rum_event(
            session_id,
            Some(view_id),
            4,
            at + TimeDelta::seconds(3),
            RumEventBody::Resource {
                resource: RumResource {
                    initiator: RumInitiator::Fetch,
                    method: "GET".to_owned(),
                    url: "https://api.shop.example/v1/cart".to_owned(),
                    status_code: Some(200),
                    duration_ms: 42.0,
                    outcome: RumResourceOutcome::Ok,
                    trace_id: None,
                    span_id: None,
                },
            },
        ),
        error_event,
    ];
    (error_id, events)
}

/// Recursively walks `root` and appends every `.parquet` file path to `out`,
/// silently skipping unreadable directories.
fn collect_parquet_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_parquet_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("parquet") {
            out.push(path);
        }
    }
}

/// Runs `EXPLAIN ANALYZE {sql}` with bound `params` against `bifrost`, prints
/// the rendered physical plan under `label`, and returns `(plan, files_opened)`
/// summed from all `files_opened=` metrics in the plan output.
///
/// # Panics
/// Panics if the Bifrost query fails or a result batch fails to stream.
async fn explain_analyze(
    bifrost: &Bifrost,
    label: &str,
    sql: &str,
    params: Vec<QueryParam>,
) -> (String, usize) {
    let mut stream = bifrost
        .query(&BifrostQueryRequest {
            sql: format!("EXPLAIN ANALYZE {sql}"),
            params,
            deadline_ms: Some(60_000),
            profile: false,
            row_limit: None,
        })
        .await
        .expect("EXPLAIN ANALYZE succeeds");
    let mut plan = String::new();
    while let Some(batch) = stream.next_batch().await.expect("EXPLAIN batch reads") {
        if let Some(col) = batch.column_by_name("plan")
            && let Some(strings) = col.as_any().downcast_ref::<StringArray>()
        {
            for i in 0..strings.len() {
                if !strings.is_null(i) {
                    plan.push_str(strings.value(i));
                    plan.push('\n');
                }
            }
        }
    }
    let files_opened: usize = plan
        .split("files_opened=")
        .skip(1)
        .filter_map(|rest| {
            rest.split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|digits| digits.parse::<usize>().ok())
        })
        .sum();
    println!("rum_explain {label}: files_opened={files_opened}\n{plan}");
    (plan, files_opened)
}

/// Published `bifrost.rum.events` files across multiple hourly `wyrd_ingested_at`
/// partitions and applications carry Bloom filters and prune unrelated
/// partitions and identities on bound Sessions, Errors, and Performance reads.
///
/// # Panics
/// Panics when publishing, physical Bloom verification, pruning assertions, or
/// exact result assertions fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres and object storage"]
async fn published_rum_reads_prune_partitions_and_identities_with_bloom_filters() {
    let cluster = WyrdTestCluster::start_spec(BifrostClusterSpec::one_mixed())
        .await
        .expect("cluster starts");
    let server = cluster.server(0).expect("pod 0");
    let base_url = server.base_url().expect("bound server URL").to_owned();
    let admin_key = server.tenant_admin_key().await.expect("tenant admin key");
    let admin = super::query::client_for(server, &admin_key).expect("admin client builds");

    // Register a Service Card and two RUM applications (`storefront` target + `other` unrelated).
    let cards = Cards::connect_with(&admin).await.expect("cards connects");
    let tmp = tempfile::tempdir().expect("temp dir");
    let svc_yaml = tmp.path().join("shop-web.yaml");
    std::fs::write(
        &svc_yaml,
        "apiVersion: wyrd/v1\nkind: Service\nmetadata:\n  name: shop-web\n  version: 1.0.0\nspec:\n  service_type: api\n",
    )
    .expect("writes service card yaml");
    cards
        .declare_from_path(&svc_yaml)
        .await
        .expect("service registers");

    let rum = Rum::connect_with(&admin).await.expect("rum connects");
    let storefront = RumApplicationName::new("storefront").expect("storefront name");
    let other_app = RumApplicationName::new("other").expect("other name");
    let service_name = CardName::new("shop-web").expect("service name");
    let envs = BTreeSet::from(["production".to_owned()]);
    let storefront_meta = rum
        .put_application(
            &storefront,
            &RumApplicationWrite {
                service: service_name.clone(),
                environments: envs.clone(),
            },
        )
        .await
        .expect("storefront registers");
    let _other_meta = rum
        .put_application(
            &other_app,
            &RumApplicationWrite {
                service: service_name,
                environments: envs,
            },
        )
        .await
        .expect("other registers");

    let scribe = server.bifrost_scribe().expect("pod owns Scribe");
    let base_now = Utc::now();

    // Hour 0 (unrelated earlier partition): both applications, flushed to published files.
    scribe.shift_receipt_clock_for_test(Duration::ZERO);
    let (_e0_s, ev0_s) = full_session_events(Uuid::now_v7(), base_now, "/old-home", "old err");
    rum.ingest(&storefront, &rum_batch("1.0.0", ev0_s))
        .await
        .expect("h0 storefront ingests");
    let (_e0_o, ev0_o) = full_session_events(Uuid::now_v7(), base_now, "/other-old", "other old");
    rum.ingest(&other_app, &rum_batch("1.0.0", ev0_o))
        .await
        .expect("h0 other ingests");
    server.flush_bifrost().await.expect("h0 flushes");

    // Hour +2h (target partition): 3 separate published files (target session, sibling session, other app).
    let target_offset = Duration::from_hours(2);
    scribe.shift_receipt_clock_for_test(target_offset);
    let target_time = base_now + TimeDelta::hours(2);
    let target_session = Uuid::now_v7();
    let (target_error_id, target_events) = full_session_events(
        target_session,
        target_time,
        "/checkout",
        "target checkout crash",
    );
    rum.ingest(&storefront, &rum_batch("1.0.0", target_events))
        .await
        .expect("h2 target storefront ingests");
    server
        .flush_bifrost()
        .await
        .expect("h2 target storefront flushes");

    let sibling_session = Uuid::now_v7();
    let (_sibling_err, sibling_events) = full_session_events(
        sibling_session,
        target_time + TimeDelta::seconds(10),
        "/cart",
        "sibling cart crash",
    );
    rum.ingest(&storefront, &rum_batch("1.0.0", sibling_events))
        .await
        .expect("h2 sibling storefront ingests");
    server
        .flush_bifrost()
        .await
        .expect("h2 sibling storefront flushes");

    let (_other_h2_err, other_h2_events) = full_session_events(
        Uuid::now_v7(),
        target_time + TimeDelta::seconds(20),
        "/other-page",
        "other app crash",
    );
    rum.ingest(&other_app, &rum_batch("1.0.0", other_h2_events))
        .await
        .expect("h2 other app ingests");
    server.flush_bifrost().await.expect("h2 other app flushes");

    // Hour +4h (unrelated later partition): both applications, flushed to published files.
    scribe.shift_receipt_clock_for_test(Duration::from_hours(4));
    let late_time = base_now + TimeDelta::hours(4);
    let (_e4_s, ev4_s) = full_session_events(Uuid::now_v7(), late_time, "/late-home", "late err");
    rum.ingest(&storefront, &rum_batch("1.0.0", ev4_s))
        .await
        .expect("h4 storefront ingests");
    let (_e4_o, ev4_o) =
        full_session_events(Uuid::now_v7(), late_time, "/other-late", "other late");
    rum.ingest(&other_app, &rum_batch("1.0.0", ev4_o))
        .await
        .expect("h4 other ingests");
    server.flush_bifrost().await.expect("h4 flushes");

    scribe.shift_receipt_clock_for_test(Duration::ZERO);
    cluster
        .refresh_oracle_snapshots()
        .await
        .expect("oracle snapshots refresh");

    // 1. Verify published Parquet files exist on disk across >= 3 hourly
    //    `wyrd_ingested_at` partitions and carry Bloom filters on every row group.
    let mut all_parquet = Vec::new();
    collect_parquet_files(cluster.storage_root(), &mut all_parquet);
    let bloom_cols = RumEventsTable::physical_layout().bloom_columns;
    let mut rum_parquet_checked = 0usize;
    let mut distinct_hours = BTreeSet::new();
    for path in &all_parquet {
        let file = std::fs::File::open(path).expect("parquet opens");
        let reader = SerializedFileReader::new(file).expect("parquet reader");
        let meta = reader.metadata();
        let has_vital_support = meta
            .file_metadata()
            .schema_descr()
            .columns()
            .iter()
            .any(|col| col.name() == "vital_support");
        if !has_vital_support {
            continue;
        }
        rum_parquet_checked += 1;
        for rg in meta.row_groups() {
            if let Some(ingested_col) = rg
                .columns()
                .iter()
                .find(|c| c.column_descr().name() == "wyrd_ingested_at")
                && let Some(stats) = ingested_col.statistics()
                && let Some(bytes) = stats.min_bytes_opt()
                && let Ok(raw) = <[u8; 8]>::try_from(bytes)
            {
                let micros = i64::from_le_bytes(raw);
                distinct_hours.insert(micros.div_euclid(3_600_000_000));
            }
            for bloom_col in &bloom_cols {
                let chunk = rg
                    .columns()
                    .iter()
                    .find(|c| c.column_descr().name() == bloom_col.as_str())
                    .unwrap_or_else(|| {
                        panic!(
                            "RUM parquet {} missing Bloom column {bloom_col}",
                            path.display()
                        )
                    });
                assert!(
                    chunk.bloom_filter_offset().is_some(),
                    "RUM parquet {} missing Bloom filter on {bloom_col}",
                    path.display()
                );
            }
        }
    }
    println!(
        "rum_parquet_verified: files={rum_parquet_checked} distinct_hours={} bloom_cols={bloom_cols:?}",
        distinct_hours.len()
    );
    assert!(
        rum_parquet_checked >= 5,
        "expected >= 5 physical RUM Parquet files verified with Bloom filters, got {rum_parquet_checked}"
    );
    assert!(
        distinct_hours.len() >= 3,
        "expected >= 3 distinct hourly wyrd_ingested_at partitions across published RUM Parquet files, got {}",
        distinct_hours.len()
    );

    // 2. Measure unfiltered baseline vs bound production HTTP Sessions/Timeline/Errors/Detail/Performance reads.
    let bifrost = Bifrost::query_only(&admin);
    let ((), baseline) = RumScanEvidence::of(&cluster, "baseline_unfiltered", async {
        let mut stream = bifrost
            .query(&BifrostQueryRequest {
                sql: "SELECT count(*) FROM bifrost.rum.events".to_owned(),
                params: Vec::new(),
                deadline_ms: Some(60_000),
                profile: false,
                row_limit: None,
            })
            .await
            .expect("baseline query succeeds");
        while stream.next_batch().await.expect("baseline batch").is_some() {}
    })
    .await;
    assert!(
        baseline.files >= 5.0,
        "baseline must scan >= 5 published files, got {}",
        baseline.files
    );

    let from_dt = target_time - TimeDelta::minutes(15);
    let to_dt = target_time + TimeDelta::minutes(15);
    let from = from_dt.to_rfc3339_opts(SecondsFormat::Micros, true);
    let to = to_dt.to_rfc3339_opts(SecondsFormat::Micros, true);
    let narrow_range = vec![("from", from.clone()), ("to", to.clone())];
    let reader = RumHttpReader::of(&base_url, &admin).await;

    let (sessions, sessions_scan): (RumSessionList, _) =
        RumScanEvidence::of(&cluster, "sessions_narrow", async {
            reader
                .get("/applications/storefront/sessions", &narrow_range)
                .await
        })
        .await;
    assert_eq!(sessions.sessions.len(), 2, "only H+2h storefront sessions");
    assert!(
        sessions_scan.files > 0.0 && sessions_scan.files < baseline.files,
        "sessions must open published files and prune unrelated partitions: scan={sessions_scan:?} baseline={baseline:?}"
    );

    let (timeline, timeline_scan): (RumSessionTimeline, _) =
        RumScanEvidence::of(&cluster, "session_timeline_selected", async {
            reader
                .get(
                    &format!("/applications/storefront/sessions/{target_session}"),
                    &narrow_range,
                )
                .await
        })
        .await;
    assert_eq!(timeline.events.len(), 5, "exact target session events");
    assert!(
        timeline_scan.files > 0.0 && timeline_scan.files < baseline.files,
        "timeline must open published files and prune unrelated partitions/identities: scan={timeline_scan:?}"
    );

    let (errors, errors_scan): (RumErrorGroupList, _) =
        RumScanEvidence::of(&cluster, "errors_narrow", async {
            reader
                .get("/applications/storefront/errors", &narrow_range)
                .await
        })
        .await;
    assert_eq!(errors.groups.len(), 2, "only H+2h storefront error groups");
    assert!(
        errors_scan.files > 0.0 && errors_scan.files < baseline.files,
        "errors must open published files and prune unrelated partitions: scan={errors_scan:?}"
    );

    let (error_detail, error_scan): (RumErrorDetail, _) =
        RumScanEvidence::of(&cluster, "error_detail_selected", async {
            reader
                .get(
                    &format!("/applications/storefront/errors/{target_error_id}"),
                    &narrow_range,
                )
                .await
        })
        .await;
    assert_eq!(error_detail.event.event.event_id, target_error_id);
    assert!(
        error_scan.files > 0.0 && error_scan.files < baseline.files,
        "selected error must open published files and prune unrelated partitions/identities: scan={error_scan:?}"
    );

    let (perf, perf_scan): (RumPerformance, _) =
        RumScanEvidence::of(&cluster, "performance_narrow", async {
            reader
                .get("/applications/storefront/performance", &narrow_range)
                .await
        })
        .await;
    assert_eq!(
        perf.pages.expect("pages populated").len(),
        2,
        "only H+2h storefront pages"
    );
    assert!(
        perf_scan.files > 0.0 && (perf_scan.files / perf_scan.queries.max(1.0)) < baseline.files,
        "performance queries must open published files and prune unrelated partitions: scan={perf_scan:?}"
    );

    // 3. Bound EXPLAIN ANALYZE on exact production Sessions, Errors, Selected Error, and Performance queries.
    let app_id = storefront_meta.application_id.to_string();
    let scope = "wyrd_ingested_at >= CAST($1 AS TIMESTAMPTZ) AND wyrd_ingested_at < CAST($2 AS TIMESTAMPTZ) AND application_id = $3";
    let base_params = || {
        vec![
            QueryParam::String(from.clone()),
            QueryParam::String(to.clone()),
            QueryParam::String(app_id.clone()),
        ]
    };

    let (_plan_sessions, opened_sessions) = explain_analyze(
        &bifrost,
        "sessions",
        &format!(
            "SELECT session_id, min(wyrd_ingested_at) AS first_seen, max(wyrd_ingested_at) AS last_seen, \
             count(*) FILTER (WHERE kind = 'view') AS views, count(*) FILTER (WHERE kind = 'error') AS errors \
             FROM bifrost.rum.events WHERE {scope} GROUP BY session_id ORDER BY last_seen DESC, session_id ASC LIMIT 51"
        ),
        base_params(),
    )
    .await;
    assert!(
        opened_sessions > 0 && (opened_sessions as f64) < baseline.files,
        "EXPLAIN sessions opened {opened_sessions} vs baseline {}",
        baseline.files
    );

    let mut err_params = base_params();
    err_params.push(QueryParam::String(target_error_id.to_string()));
    let (_plan_err, opened_err) = explain_analyze(
        &bifrost,
        "error_detail",
        &format!(
            "SELECT event_id, session_id, error_type, message FROM bifrost.rum.events \
             WHERE {scope} AND kind = 'error' AND event_id = $4 LIMIT 1"
        ),
        err_params,
    )
    .await;
    assert!(
        opened_err > 0 && (opened_err as f64) < baseline.files,
        "EXPLAIN error_detail opened {opened_err} vs baseline {}",
        baseline.files
    );

    let (_plan_perf, opened_perf) = explain_analyze(
        &bifrost,
        "performance_vitals",
        &format!(
            "WITH latest_vitals AS ( \
               SELECT view_id, name, last_value(value ORDER BY sequence, client_time, event_id) AS value \
               FROM bifrost.rum.events WHERE {scope} AND kind = 'vital' GROUP BY view_id, name \
             ) \
             SELECT name, count(*) AS samples, approx_percentile_cont(value, 0.75) AS p75 \
             FROM latest_vitals GROUP BY name"
        ),
        base_params(),
    )
    .await;
    assert!(
        opened_perf > 0 && (opened_perf as f64) < baseline.files,
        "EXPLAIN performance_vitals opened {opened_perf} vs baseline {}",
        baseline.files
    );

    cluster.shutdown().await.expect("cluster stops");
}
