//! Platform telemetry journeys: a server self-collects safe diagnostics of
//! tenant work, and a platform administrator reads them, and the fleet metric
//! panels, through the public platform client.
//!
//! Each journey boots a real bound server and drives it with the public
//! tenant SDK and `wyrd_client::Platform`. Stored diagnostics are inspected by
//! replaying the acknowledged Scribe WAL, the durable record of what the
//! server wrote under the system owner.

use std::collections::HashMap;
use std::time::Duration;

use arrow::array::AsArray as _;
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use chrono::{TimeDelta, Utc};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_client::bifrost::{Bifrost, BifrostOptions};
use wyrd_client::platform::{
    MetricPanel, MetricsQueryRequest, PanelOutcome, PanelRead, Platform, ServerTraceDetail,
    TraceSearchRequest,
};
use wyrd_server_platform::platform::telemetry::trace_search_under;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::platform_telemetry::{
    OPERATIONS, RETENTION_DAYS, SERVER_SERVICE_NAME, SourceState, Subsystem, TraceOrder,
};
use wyrd_spec::vala::ids::TraceId;
use wyrd_telemetry::CapturedSpan;
use wyrd_testing::WyrdTestServer;
use wyrd_testing::bifrost::shared_process_telemetry_for_test;
use wyrd_testing::bifrost::telemetry::{BifrostTelemetryCapture, BifrostTelemetryCheckpoint};

use super::query::{ServerJourneyError, client_for};

/// A recognizable tenant value every journey injects; it must never reach
/// stored diagnostics or a platform response.
const TENANT_SECRET: &str = "zqtenantsecret7319";

/// Trace and span id of a span a tenant's own application exported.
const CUSTOMER_TRACE: &str = "c0570e4a11ce4c0dba5e5ca1ab1e0001";
const CUSTOMER_SPAN: &str = "c0570e4a11ce0001";

/// Longest a journey waits for the outbox to make a diagnostic readable.
const VISIBLE_DEADLINE: Duration = Duration::from_secs(30);

/// Bearer token the controlled metrics backend requires.
const BACKEND_TOKEN: &str = "backend-token-4417";

/// Every column of every system-owner row of `table` the server's WAL
/// acknowledged, each rendered as text.
///
/// # Errors
/// Returns the replay or decode failure.
fn stored_system_rows(
    server: &WyrdTestServer,
    table: &str,
) -> Result<Vec<Vec<String>>, ServerJourneyError> {
    let root = server
        .scribe_wal_root_for_test()
        .ok_or("the server composes no Scribe WAL")?;
    let replayed = bifrost_oracle::scribe::replay::replay_wal_directory(root)?;
    let mut rows = Vec::new();
    for stream in replayed.values().filter(|stream| {
        stream.seal_key.tenant == DataTenantId::SYSTEM_OWNER && stream.seal_key.table.name == table
    }) {
        for record in &stream.data_records {
            let reader =
                arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(record), None)?;
            for batch in reader {
                let batch = batch?;
                for row in 0..batch.num_rows() {
                    rows.push(
                        batch
                            .columns()
                            .iter()
                            .map(|column| arrow::util::display::array_value_to_string(column, row))
                            .collect::<Result<_, _>>()?,
                    );
                }
            }
        }
    }
    Ok(rows)
}

/// The handler spans, by name, that finished since `checkpoint`, and every
/// span of their traces, once `handler` has finished.
///
/// # Errors
/// Returns a timeout when `handler` does not finish.
async fn finished_request(
    telemetry: &BifrostTelemetryCapture,
    checkpoint: &BifrostTelemetryCheckpoint,
    handler: &str,
) -> Result<(CapturedSpan, Vec<CapturedSpan>), ServerJourneyError> {
    for _ in 0..500 {
        let spans = telemetry.spans_since(checkpoint);
        if let Some(root) = spans.iter().find(|span| span.name == handler).cloned() {
            let trace = spans
                .into_iter()
                .filter(|span| span.trace_id == root.trace_id)
                .collect();
            return Ok((root, trace));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err(format!("the {handler} span never finished").into())
}

/// The SQL statements, full text and sqlx summary, recorded on `root` and the spans under it, leaving out
/// the subtree of each `skip`-named span.
fn statements_under(root: &CapturedSpan, trace: &[CapturedSpan], skip: &str) -> Vec<String> {
    let under = |span: &CapturedSpan| {
        let mut at = Some(span);
        while let Some(current) = at {
            if current.span_id == root.span_id {
                return true;
            }
            if current.name == skip {
                return false;
            }
            at = trace
                .iter()
                .find(|parent| parent.span_id == current.parent_span_id);
        }
        false
    };
    trace
        .iter()
        .filter(|span| under(span))
        .flat_map(|span| &span.events)
        .filter(|event| event.attributes.contains_key("db.statement"))
        .map(|event| {
            ["db.statement", "summary"]
                .iter()
                .filter_map(|key| event.attributes.get(*key).map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

/// A platform client holding a session for the deployment's root.
///
/// # Errors
/// Returns the initialization or session-exchange failure.
async fn platform_admin(server: &WyrdTestServer) -> Result<Platform, ServerJourneyError> {
    let root = server.initialize_platform_root().await?;
    Ok(Platform::connect_with(&client_for(server, &root)?).await?)
}

/// Polls the platform search until a trace matching `found` is readable.
///
/// # Errors
/// Returns the search failure, or a timeout when no trace appears.
async fn await_trace(
    server: &WyrdTestServer,
    platform: &Platform,
    request: &TraceSearchRequest,
    found: impl Fn(&ServerTraceDetail) -> bool,
) -> Result<ServerTraceDetail, ServerJourneyError> {
    let deadline = tokio::time::Instant::now() + VISIBLE_DEADLINE;
    loop {
        server.settle_bifrost_outbox().await?;
        for summary in platform.search_traces(request).await?.traces {
            let detail = platform.server_trace(&summary.trace_id, None).await?;
            if found(&detail) {
                return Ok(detail);
            }
        }
        if tokio::time::Instant::now() > deadline {
            return Err("no matching server trace became readable".into());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A self-collecting server turns a tenant's SDK work into a safe server
/// trace that a platform administrator reads with no tenant credential.
///
/// The tenant injects a recognizable value through SQL, a table name, a URL
/// path and query, baggage, trace state and a fake service name, and exports a
/// span of its own application carrying it. Neither the stored rows nor any
/// platform response carries it; every stored span is a catalog operation of
/// `wyrd-server`, and the tenant's exported trace does not exist to the
/// platform. Reading diagnostics stages no
/// diagnostic of the read itself, while the read's audit decisions remain.
///
/// # Errors
/// Returns the server, SDK or platform failure.
///
/// # Panics
/// Panics when the trace is missing, unsafe, duplicated or recursive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn tenant_work_reads_back_as_a_safe_platform_trace() -> Result<(), ServerJourneyError> {
    let server = WyrdTestServer::builder()
        .with_server_trace_self_collection_for_test()
        .start_bound()
        .await?;
    let tenant = server.data_tenant_id();
    let key = server
        .bootstrap_service_in_tenant(tenant, "telemetry-journey", &["admin"])
        .await?
        .api_key()
        .ok_or("the service has an API key")?
        .clone();
    let client = client_for(&server, &key)?;
    let bifrost = Bifrost::connect_with(&client, BifrostOptions::default()).await?;
    bifrost.list_tables().await?;
    let missing = bifrost
        .describe_table("bifrost.events", TENANT_SECRET)
        .await;
    assert!(missing.is_err(), "the injected table does not exist");
    let _ = bifrost
        .sql(&format!("SELECT '{TENANT_SECRET}' AS secret"), &[])
        .await;

    let caller_trace = TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736")?;
    let tenant_token = server.exchange_api_key(&key).await?;
    let base = server.base_url().ok_or("bound HTTP URL")?;
    let http = reqwest::Client::new();
    let injected = http
        .get(format!(
            "{base}/v1/tenants/test-tenant-1/cards/{TENANT_SECRET}?q={TENANT_SECRET}"
        ))
        .header("x-wyrd-access-token", format!("Bearer {tenant_token}"))
        .header(
            "traceparent",
            format!("00-{}-00f067aa0ba902b7-01", caller_trace.to_hex()),
        )
        .header("tracestate", format!("tenant={TENANT_SECRET}"))
        .header("baggage", format!("tenant={TENANT_SECRET}"))
        .header("x-service-name", "customer-app")
        .send()
        .await?;
    assert!(
        !injected.status().is_success(),
        "the injected card does not exist"
    );
    // One distributed client trace makes two separate Wyrd requests.
    let distributed = TraceId::from_hex("5c0a3f6e8d214b7c9e1f2a3b4c5d6e7f")?;
    for parent in ["1111111111111111", "2222222222222222"] {
        http.get(format!("{base}/v1/tenants/test-tenant-1/cards"))
            .header("x-wyrd-access-token", format!("Bearer {tenant_token}"))
            .header(
                "traceparent",
                format!("00-{}-{parent}-01", distributed.to_hex()),
            )
            .send()
            .await?;
    }

    // A trace whose first entry is quick and whose later one is the slowest of
    // all, and a trace whose only entry is in between. Each request lasts at
    // least as long as its body takes to arrive.
    let lasting = |trace: TraceId, wait: Duration| {
        http.post(format!("{base}/v1/tenants/test-tenant-1/cards"))
            .header("x-wyrd-access-token", format!("Bearer {tenant_token}"))
            .header("content-type", "application/json")
            .header(
                "traceparent",
                format!("00-{}-3333333333333333-01", trace.to_hex()),
            )
            .body(reqwest::Body::wrap_stream(futures_util::stream::once(
                async move {
                    tokio::time::sleep(wait).await;
                    Ok::<_, std::io::Error>("{}")
                },
            )))
            .send()
    };
    let quick_first = TraceId::from_hex("6d1b4a7f9e325c8d0f2a3b4c5d6e7f80")?;
    let steady = TraceId::from_hex("7e2c5b8a0f436d9e1a3b4c5d6e7f8091")?;
    lasting(quick_first, Duration::ZERO).await?;
    lasting(quick_first, Duration::from_millis(2_500)).await?;
    lasting(steady, Duration::from_millis(1_200)).await?;

    // The tenant's own application exports a span, which stays the tenant's.
    let started = Utc::now().timestamp_nanos_opt().ok_or("a current time")?;
    http.post(format!("{base}/v1/traces"))
        .header("x-wyrd-access-token", format!("Bearer {tenant_token}"))
        .json(&json!({ "resourceSpans": [{
            "resource": { "attributes": [
                { "key": "service.name", "value": { "stringValue": "customer-app" } }
            ] },
            "scopeSpans": [{ "spans": [{
                "traceId": CUSTOMER_TRACE,
                "spanId": CUSTOMER_SPAN,
                "name": TENANT_SECRET,
                "kind": 2,
                "startTimeUnixNano": started.to_string(),
                "endTimeUnixNano": (started + 1_000_000).to_string(),
                "attributes": [
                    { "key": "customer.prompt", "value": { "stringValue": TENANT_SECRET } }
                ]
            }] }]
        }] }))
        .send()
        .await?
        .error_for_status()?;
    server.settle_bifrost_outbox().await?;
    let exported = server
        .retained_span_records(
            tenant,
            "name",
            &format!("encode(trace_id, 'hex') = '{CUSTOMER_TRACE}'"),
        )
        .await?;
    assert_eq!(
        exported,
        [[Some(TENANT_SECRET.to_owned())]],
        "the tenant holds the span it exported"
    );

    let root = server.initialize_platform_root().await?;
    let platform = Platform::connect_with(&client_for(&server, &root)?).await?;
    let unknown = platform
        .server_trace(&TraceId::from_hex(CUSTOMER_TRACE)?, None)
        .await;
    assert!(
        matches!(unknown, Err(WyrdError::NotFound { .. })),
        "a tenant's exported trace is unknown to the platform: {unknown:?}"
    );
    let status = platform.telemetry_status().await?;
    assert_eq!(status.traces.state, SourceState::Available);
    assert_eq!(status.metrics, SourceState::Unconfigured);
    assert_eq!(status.traces.retention_days, RETENTION_DAYS);

    let caller = await_trace(
        &server,
        &platform,
        &TraceSearchRequest::default(),
        |trace| trace.trace_id == caller_trace,
    )
    .await?;
    let edge = caller
        .spans
        .iter()
        .find(|span| span.operation == "request")
        .expect("the injected request has its edge span");
    assert_eq!(edge.subsystem, Subsystem::Http);
    assert_eq!(edge.http_method.as_deref(), Some("GET"));
    assert!(
        edge.http_status_code.is_some_and(|code| code >= 400),
        "the edge records the refusal: {edge:?}"
    );
    assert!(
        caller.coverage.missing_parents >= 1,
        "the caller's own parent span is reported missing, not filled in"
    );
    let gate_query = await_trace(
        &server,
        &platform,
        &TraceSearchRequest::default(),
        |trace| {
            trace
                .spans
                .iter()
                .any(|span| span.operation == "bifrost.gate.query")
        },
    )
    .await?;

    await_trace(
        &server,
        &platform,
        &TraceSearchRequest::default(),
        |trace| {
            trace.trace_id == distributed
                && trace
                    .spans
                    .iter()
                    .filter(|span| span.operation == "request")
                    .count()
                    == 2
        },
    )
    .await?;

    // A subsystem finds a trace by any of its spans: the SQL request's root
    // is its HTTP edge, and its Bifrost work sits under it. Another
    // subsystem's search leaves it out.
    let by_subsystem = |subsystem| {
        let platform = &platform;
        async move {
            Ok::<_, ServerJourneyError>(
                platform
                    .search_traces(&TraceSearchRequest {
                        subsystem: Some(subsystem),
                        limit: Some(200),
                        ..TraceSearchRequest::default()
                    })
                    .await?
                    .traces
                    .into_iter()
                    .map(|trace| trace.trace_id)
                    .collect::<Vec<_>>(),
            )
        }
    };
    let bifrost_traces = by_subsystem(Subsystem::Bifrost).await?;
    assert!(
        bifrost_traces.contains(&gate_query.trace_id),
        "the SQL request is Bifrost work: {bifrost_traces:?}"
    );
    let gateway_traces = by_subsystem(Subsystem::Gateway).await?;
    assert!(
        !gateway_traces.contains(&gate_query.trace_id) && !gateway_traces.contains(&caller_trace),
        "no Gateway work was done: {gateway_traces:?}"
    );
    let http_traces = by_subsystem(Subsystem::Http).await?;
    assert_eq!(
        http_traces
            .iter()
            .filter(|trace| **trace == distributed)
            .count(),
        1,
        "a trace with two remote entries answers once: {http_traces:?}"
    );
    let opened = platform.server_trace(&bifrost_traces[0], None).await?;
    assert!(!opened.spans.is_empty(), "a found trace opens");

    let search = platform
        .search_traces(&TraceSearchRequest {
            from: Some(Utc::now() - TimeDelta::days(8)),
            to: Some(Utc::now() - TimeDelta::days(6)),
            ..TraceSearchRequest::default()
        })
        .await?;
    assert!(
        search.from
            >= Utc::now() - TimeDelta::days(i64::from(RETENTION_DAYS)) - TimeDelta::minutes(1),
        "reads never reach behind the seven-day window: {}",
        search.from
    );

    // Reads are themselves request edges, so the pages share a fixed end.
    server.settle_bifrost_outbox().await?;
    let window = TraceSearchRequest {
        to: Some(Utc::now()),
        ..TraceSearchRequest::default()
    };
    let recent = platform.search_traces(&window).await?;
    let first = platform
        .search_traces(&TraceSearchRequest {
            limit: Some(1),
            ..window.clone()
        })
        .await?;
    let cursor = first.next_cursor.clone().expect("more traces follow one");
    let second = platform
        .search_traces(&TraceSearchRequest {
            limit: Some(1),
            cursor: Some(cursor),
            ..window.clone()
        })
        .await?;
    assert_eq!(
        [first.traces.as_slice(), second.traces.as_slice()].concat(),
        recent.traces[..2],
        "pages continue the newest-first order without gaps or repeats"
    );
    let slowest = platform
        .search_traces(&TraceSearchRequest {
            order: Some(TraceOrder::Slowest),
            limit: Some(3),
            ..window.clone()
        })
        .await?;
    // Newest first lists a trace by its newest entry, slowest first by its
    // first, so each trace's first entry is read from its own spans. A
    // span is an entry when it has no parent or its retained OTLP flags mark
    // the parent remote; a `request` span under a local parent is not one.
    let flags: HashMap<String, i64> = server
        .retained_span_records(
            DataTenantId::SYSTEM_OWNER,
            "encode(span_id, 'hex'), CAST(flags AS VARCHAR)",
            "flags IS NOT NULL",
        )
        .await?
        .into_iter()
        .map(|row| match &row[..] {
            [Some(span), Some(flags)] => Ok((span.clone(), flags.parse::<i64>()?)),
            other => Err(ServerJourneyError::from(format!(
                "a malformed span row: {other:?}"
            ))),
        })
        .collect::<Result<_, _>>()?;
    let remote = |span: &str| flags.get(span).is_some_and(|flags| flags & 0x300 == 0x300);
    let mut first_entries = Vec::with_capacity(recent.traces.len());
    for trace in &recent.traces {
        let detail = platform.server_trace(&trace.trace_id, None).await?;
        first_entries.push(
            detail
                .spans
                .iter()
                .filter(|span| span.parent_span_id.is_none() || remote(&span.span_id.to_hex()))
                .min_by_key(|span| (span.start_time, span.span_id.to_hex()))
                .map(|span| span.duration_ns)
                .ok_or("a listed trace has an entry span")?,
        );
    }
    first_entries.sort_unstable_by_key(|duration| std::cmp::Reverse(*duration));
    first_entries.truncate(3);
    assert_eq!(
        slowest
            .traces
            .iter()
            .map(|trace| trace.duration_ns)
            .collect::<Vec<_>>(),
        first_entries,
        "slowest first is the longest first entry spans of the window"
    );
    assert!(slowest.next_cursor.is_none(), "slowest first is one page");
    let refused = platform
        .search_traces(&TraceSearchRequest {
            order: Some(TraceOrder::Slowest),
            cursor: first.next_cursor.clone(),
            ..window.clone()
        })
        .await;
    assert!(
        matches!(refused, Err(WyrdError::Validation { .. })),
        "a slowest-first search takes no cursor: {refused:?}"
    );
    // One-trace pages over the fixed window visit every trace exactly once,
    // the two-request distributed trace included.
    let mut paged = Vec::new();
    let mut cursor = None;
    loop {
        let page = platform
            .search_traces(&TraceSearchRequest {
                limit: Some(1),
                cursor: cursor.take(),
                ..window.clone()
            })
            .await?;
        paged.extend(page.traces.iter().map(|trace| trace.trace_id));
        match page.next_cursor {
            Some(next) if paged.len() < 500 => cursor = Some(next),
            _ => break,
        }
    }
    let mut trace_ids = paged.clone();
    trace_ids.sort_unstable_by_key(TraceId::to_hex);
    trace_ids.dedup();
    assert_eq!(
        trace_ids.len(),
        paged.len(),
        "each trace is listed once: {paged:?}"
    );
    assert!(
        paged.contains(&distributed) && paged.contains(&caller_trace),
        "every trace stays reachable: {paged:?}"
    );
    assert_eq!(
        recent.traces,
        recent
            .traces
            .iter()
            .filter(|trace| paged.contains(&trace.trace_id))
            .cloned()
            .collect::<Vec<_>>(),
        "one-trace pages agree with the full page"
    );
    for detail in [&caller, &gate_query] {
        let mut span_ids: Vec<_> = detail
            .spans
            .iter()
            .map(|span| span.span_id.to_hex())
            .collect();
        span_ids.sort_unstable();
        span_ids.dedup();
        assert_eq!(
            span_ids.len(),
            detail.spans.len(),
            "each span is shown once"
        );
        for span in &detail.spans {
            assert!(OPERATIONS.iter().any(|op| op.name == span.operation));
            assert!(!span.replica.is_empty() && !span.version.is_empty());
        }
    }
    // Inspect the unprojected bodies too. SDK decoding may discard extra fields.
    let grant: Value = http
        .post(format!("{base}/auth/platform/token"))
        .form(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", root.expose_secret()),
            ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let token = grant["access_token"].as_str().ok_or("platform session")?;
    let trace = caller.trace_id.to_hex();
    for request in [
        http.post(format!("{base}/platform/telemetry/traces/search"))
            .json(&window),
        http.get(format!("{base}/platform/telemetry/traces/{trace}")),
    ] {
        let raw = request
            .header("x-wyrd-access-token", format!("Bearer {token}"))
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        assert!(
            raw.contains(&trace),
            "operational trace missing from raw response"
        );
        for private in [
            TENANT_SECRET,
            "customer-app",
            CUSTOMER_TRACE,
            CUSTOMER_SPAN,
            tenant_token.as_str(),
            key.expose_secret(),
        ] {
            assert!(
                !raw.contains(private),
                "platform response contains customer data"
            );
        }
    }
    let responses = serde_json::to_string(&(&status, &recent, &caller, &gate_query))?;
    assert!(
        !responses.contains(TENANT_SECRET) && !responses.contains("customer-app"),
        "platform responses carry no tenant value"
    );

    let stored = stored_system_rows(&server, "spans")?;
    assert!(!stored.is_empty(), "the server stored its diagnostics");
    for row in &stored {
        let text = row.join("\u{1f}");
        assert!(
            !text.contains(TENANT_SECRET) && !text.contains("customer-app"),
            "a stored diagnostic carries a tenant value: {row:?}"
        );
        assert!(
            row.iter().any(|cell| cell == SERVER_SERVICE_NAME),
            "every stored diagnostic names wyrd-server: {row:?}"
        );
    }

    // The production search holds only the span table's grant: under an
    // authority without it Oracle refuses, the platform answers its one
    // unavailable error, and one denied decision is retained.
    let owner = DataTenantId::SYSTEM_OWNER;
    let window = TraceSearchRequest::default();
    let platform_state = server.state().platform_state();
    let (ungranted, authority) = server
        .system_read_authority_for_test(
            owner,
            &[TableRef::new(BifrostNamespace::Audit, "audit_log")],
        )
        .await?;
    let refused = trace_search_under(platform_state, authority, &window)
        .await
        .expect_err("an ungranted trace search is refused");
    assert_eq!(
        refused.code(),
        "WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE"
    );
    server.settle_bifrost_outbox().await?;
    let decisions = stored_system_rows(&server, "audit_log")?
        .into_iter()
        .filter(|row| row.contains(&ungranted.to_string()))
        .collect::<Vec<_>>();
    assert_eq!(decisions.len(), 1, "one decision: {decisions:?}");
    for cell in ["vala.query.sync", "bifrost_query:read", "denied"] {
        assert!(
            decisions[0].iter().any(|text| text == cell),
            "the decision records {cell}: {decisions:?}"
        );
    }
    let (_, authority) = server
        .system_read_authority_for_test(owner, &[TableRef::new(BifrostNamespace::Traces, "spans")])
        .await?;
    let found = trace_search_under(platform_state, authority, &window).await?;
    assert!(
        found.iter().any(|batch| batch.num_rows() > 0),
        "a granted trace search finds the stored traces"
    );

    // Reading diagnostics stores nothing of the reads, their HTTP request
    // edges included, while unrelated tenant work is still collected.
    server.settle_bifrost_outbox().await?;
    let before = stored_system_rows(&server, "spans")?.len();
    for _ in 0..3 {
        platform
            .search_traces(&TraceSearchRequest::default())
            .await?;
        platform.server_trace(&caller_trace, None).await?;
    }
    server.settle_bifrost_outbox().await?;
    assert_eq!(
        stored_system_rows(&server, "spans")?.len(),
        before,
        "reading diagnostics projects none of the reads"
    );
    bifrost.list_tables().await?;
    server.settle_bifrost_outbox().await?;
    assert!(
        stored_system_rows(&server, "spans")?.len() > before,
        "tenant work after the reads is still collected"
    );
    // One search is one Bifrost statement whatever it returns. Over a fixed
    // window, slowest first finds the same Http traces as newest first, each
    // once and represented by its first entry, so the distributed trace's
    // two remote entries answer once; a limit keeps the leading five.
    server.settle_bifrost_outbox().await?;
    let http_window = TraceSearchRequest {
        subsystem: Some(Subsystem::Http),
        to: Some(Utc::now()),
        limit: Some(200),
        ..TraceSearchRequest::default()
    };
    let newest = platform.search_traces(&http_window).await?;
    let (_, telemetry) = shared_process_telemetry_for_test()?;
    let mut slowest = Vec::new();
    for limit in [200, 5] {
        let checkpoint = telemetry.checkpoint()?;
        let page = platform
            .search_traces(&TraceSearchRequest {
                order: Some(TraceOrder::Slowest),
                limit: Some(limit),
                ..http_window.clone()
            })
            .await?;
        let (_, trace) = finished_request(&telemetry, &checkpoint, "search_traces").await?;
        assert_eq!(
            trace
                .iter()
                .filter(|span| span.name == "bifrost.oracle.query")
                .count(),
            1,
            "one search of {} traces, one Bifrost statement: {:?}",
            page.traces.len(),
            trace.iter().map(|span| &span.name).collect::<Vec<_>>()
        );
        slowest.push(page.traces);
    }
    let checkpoint = telemetry.checkpoint()?;
    platform.server_trace(&caller_trace, None).await?;
    let (_, trace) = finished_request(&telemetry, &checkpoint, "read_trace").await?;
    assert_eq!(
        trace
            .iter()
            .filter(|span| span.name == "bifrost.oracle.query")
            .count(),
        1,
        "one selected trace, one Bifrost statement"
    );
    let (all, five) = (&slowest[0], &slowest[1]);
    assert_eq!(five[..], all[..5], "a limit keeps the five slowest");
    assert!(
        all.windows(2)
            .all(|pair| pair[0].duration_ns >= pair[1].duration_ns),
        "slowest first is ordered by duration"
    );
    let ids = |traces: &[wyrd_spec::platform_telemetry::ServerTraceSummary]| {
        let mut ids: Vec<_> = traces.iter().map(|trace| trace.trace_id.to_hex()).collect();
        ids.sort_unstable();
        ids
    };
    let mut unique = ids(all);
    unique.dedup();
    assert_eq!(
        (unique.len(), ids(all)),
        (all.len(), ids(&newest.traces)),
        "both orders find the same Http traces, each once"
    );
    for trace in all {
        let listed = newest
            .traces
            .iter()
            .find(|listed| listed.trace_id == trace.trace_id)
            .ok_or("the trace is listed newest first")?;
        assert!(
            trace.start_time <= listed.start_time,
            "a trace is represented by its first entry"
        );
    }
    // Ranked by its longest entry the quick-first trace would lead the steady
    // one; ranked by its first it follows, and a duration filter that only
    // its later entry passes leaves it out.
    let rank = |id: TraceId| all.iter().position(|trace| trace.trace_id == id);
    let (quick_rank, steady_rank) = (
        rank(quick_first).ok_or("the quick-first trace is found")?,
        rank(steady).ok_or("the steady trace is found")?,
    );
    let mut entries: Vec<_> = platform
        .server_trace(&quick_first, None)
        .await?
        .spans
        .into_iter()
        .filter(|span| span.operation == "request")
        .collect();
    entries.sort_unstable_by_key(|span| span.start_time);
    assert_eq!(entries.len(), 2, "both requests are retained: {entries:?}");
    assert!(
        entries[1].duration_ns > all[steady_rank].duration_ns
            && all[steady_rank].duration_ns > entries[0].duration_ns,
        "the two rankings disagree: {entries:?}"
    );
    assert!(
        steady_rank < quick_rank,
        "the first entry ranks a trace, not its longest"
    );
    assert_eq!(all[quick_rank].duration_ns, entries[0].duration_ns);
    let lasting_second = platform
        .search_traces(&TraceSearchRequest {
            order: Some(TraceOrder::Slowest),
            min_duration_ms: Some(1_000),
            ..http_window.clone()
        })
        .await?;
    let found = ids(&lasting_second.traces);
    assert!(
        found.contains(&steady.to_hex()) && !found.contains(&quick_first.to_hex()),
        "a filter tests the first entry: {found:?}"
    );
    assert!(
        all.iter().any(|trace| trace.trace_id == distributed),
        "the distributed trace is an Http trace"
    );
    // The subsystem search Oracle plans reads the span table through one
    // source: one logical scan, planned as the provider's published files and
    // live rows under at most one union.
    let root = platform
        .list_admins()
        .await?
        .principals
        .into_iter()
        .next()
        .ok_or("the deployment has its root administrator")?;
    let plans = wyrd_server_platform::platform::telemetry::explain_trace_search(
        server.state().platform_state(),
        root.principal_id,
        &TraceSearchRequest {
            subsystem: Some(Subsystem::Bifrost),
            order: Some(TraceOrder::Slowest),
            limit: Some(5),
            from: Some(Utc::now() - TimeDelta::days(7) + TimeDelta::minutes(1)),
            ..TraceSearchRequest::default()
        },
    )
    .await?;
    let plan = |kind: &str| {
        plans
            .iter()
            .flat_map(|batch| {
                let column = |name: &str| {
                    batch
                        .column_by_name(name)
                        .and_then(|column| column.as_string_opt::<i32>())
                        .cloned()
                };
                let (Some(kinds), Some(texts)) = (column("plan_type"), column("plan")) else {
                    return Vec::new();
                };
                (0..batch.num_rows())
                    .filter(|&row| kinds.value(row) == kind)
                    .map(|row| texts.value(row).to_owned())
                    .collect::<Vec<_>>()
            })
            .collect::<String>()
    };
    let (logical, physical) = (plan("logical_plan"), plan("physical_plan"));
    assert_eq!(
        logical.matches("TableScan: bifrost.traces.spans").count(),
        1,
        "the subsystem search reads the span table once: {logical}"
    );
    assert_eq!(
        physical.matches("LiveScribeExec: traces.spans").count(),
        1,
        "one live span source: {physical}"
    );
    assert!(
        physical.matches("DataSourceExec").count() <= 1
            && physical.matches("UnionExec").count() <= 1,
        "at most one published span source under one union: {physical}"
    );
    server.await_audit_retained().await?;
    let decisions = stored_system_rows(&server, "audit_log")?
        .into_iter()
        .filter(|row| row.iter().any(|cell| cell.contains("platform_telemetry")))
        .count();
    assert!(
        decisions >= 7,
        "every platform read stages its permission decision, saw {decisions}"
    );
    server.shutdown().await?;
    Ok(())
}

/// A server that does not self-collect stores no diagnostics and says so,
/// and tenant work there is unaffected.
///
/// # Errors
/// Returns the server, SDK or platform failure.
///
/// # Panics
/// Panics when diagnostics are stored or reported available.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn a_server_that_does_not_self_collect_stores_no_diagnostics()
-> Result<(), ServerJourneyError> {
    let server = WyrdTestServer::start_bound().await?;
    let tenant = server.data_tenant_id();
    let key = server
        .bootstrap_service_in_tenant(tenant, "telemetry-off", &["admin"])
        .await?
        .api_key()
        .ok_or("the service has an API key")?
        .clone();
    let bifrost =
        Bifrost::connect_with(&client_for(&server, &key)?, BifrostOptions::default()).await?;
    bifrost.list_tables().await?;
    let platform = platform_admin(&server).await?;
    let status = platform.telemetry_status().await?;
    assert_eq!(status.traces.state, SourceState::Unconfigured);
    assert_eq!((status.traces.staged, status.traces.dropped), (0, 0));
    server.settle_bifrost_outbox().await?;
    assert!(
        stored_system_rows(&server, "spans")?.is_empty(),
        "no diagnostic is stored without self-collection"
    );
    assert!(
        platform
            .search_traces(&TraceSearchRequest::default())
            .await?
            .traces
            .is_empty()
    );
    server.shutdown().await?;
    Ok(())
}

/// Each replica of a cluster delivers its own diagnostics to the Scribe pod
/// over the peer plane, and a platform administrator on either replica reads
/// every replica's trace once, under the replica that served it.
///
/// Two Oracle-only replicas serve one tenant request each under a known trace
/// id; only the third pod runs Scribe, so neither replica can write its
/// diagnostics locally.
///
/// # Errors
/// Returns the cluster, SDK or platform failure.
///
/// # Panics
/// Panics when a trace is missing, repeated or attributed to another replica.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn every_replica_delivers_its_own_diagnostics_through_the_scribe_peer()
-> Result<(), ServerJourneyError> {
    let cluster = wyrd_testing::bifrost::WyrdTestCluster::start_spec(
        wyrd_testing::bifrost::BifrostClusterSpec::role_separated()
            .with_server_trace_self_collection_for_test(),
    )
    .await?;
    let tenant = cluster.data_tenant_id();
    let replicas = cluster.ready_query_nodes();
    let scribe = cluster.ready_ingest_nodes();
    assert_eq!((replicas.len(), scribe.len()), (2, 1));
    let http = reqwest::Client::new();
    let mut served = Vec::new();
    for (index, node) in replicas.iter().enumerate() {
        let server = cluster
            .server_by_node(*node)
            .ok_or("missing an Oracle replica")?;
        let key = server
            .bootstrap_service_in_tenant(tenant, &format!("replica-{index}"), &["admin"])
            .await?
            .api_key()
            .ok_or("the service has an API key")?
            .clone();
        let token = server.exchange_api_key(&key).await?;
        let trace = TraceId::from_hex(&format!("{:032x}", 0x5eed_0000 + index))?;
        http.get(format!(
            "{}/v1/tenants/test-tenant-1/cards",
            server.base_url().ok_or("bound HTTP URL")?
        ))
        .header("x-wyrd-access-token", format!("Bearer {token}"))
        .header(
            "traceparent",
            format!("00-{}-00f067aa0ba902b7-01", trace.to_hex()),
        )
        .send()
        .await?;
        server.settle_bifrost_outbox().await?;
        served.push((trace, node.as_uuid().to_string()));
    }

    let root = cluster
        .server_by_node(replicas[0])
        .ok_or("missing an Oracle replica")?
        .initialize_platform_root()
        .await?;
    for node in &replicas {
        let reader = cluster
            .server_by_node(*node)
            .ok_or("missing an Oracle replica")?;
        let platform = Platform::connect_with(&client_for(reader, &root)?).await?;
        for (trace, replica) in &served {
            let detail = await_trace(reader, &platform, &TraceSearchRequest::default(), |found| {
                found.trace_id == *trace
            })
            .await?;
            assert!(
                detail.spans.iter().all(|span| span.replica == *replica),
                "every span names the replica that served it: {detail:?}"
            );
            let mut span_ids: Vec<_> = detail.spans.iter().map(|span| span.span_id).collect();
            span_ids.sort_unstable_by_key(wyrd_spec::vala::ids::SpanId::to_hex);
            span_ids.dedup();
            assert_eq!(
                span_ids.len(),
                detail.spans.len(),
                "each span is delivered once"
            );
        }
        let listed = platform
            .search_traces(&TraceSearchRequest::default())
            .await?
            .traces;
        for (trace, _) in &served {
            assert_eq!(
                listed
                    .iter()
                    .filter(|summary| summary.trace_id == *trace)
                    .count(),
                1,
                "each replica's trace is listed once"
            );
        }
    }
    cluster.shutdown().await?;
    Ok(())
}

/// The problem code of a refused raw platform request.
///
/// # Errors
/// Returns the transport or decode failure.
async fn refused(
    request: reqwest::RequestBuilder,
) -> Result<(reqwest::StatusCode, String), ServerJourneyError> {
    let response = request.send().await?;
    let status = response.status();
    let body: Value = response.json().await?;
    Ok((status, body["code"].as_str().unwrap_or_default().to_owned()))
}

/// Fleet metric panels come from the configured backend through fixed
/// server queries, and every read is authorized again, cache hits included.
/// One read carries a whole view's panels and stages one permission decision.
///
/// The backend's bearer token and address never leave the server; a series
/// carrying an undeclared label is reduced to its closed dimensions. A tenant
/// token reaches no platform route, a session whose grant lacks the
/// permission is refused, and withdrawing the permission refuses the very
/// query the cache already holds. A slow backend or a full call pool is a
/// retryable unavailable in each affected panel's place.
///
/// # Errors
/// Returns the server, backend or platform failure.
///
/// # Panics
/// Panics when a panel is unsafe or a refusal is missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn fleet_metrics_are_safe_and_reauthorized_on_every_read() -> Result<(), ServerJourneyError> {
    let backend = MockServer::start().await;
    let now = Utc::now().timestamp();
    Mock::given(method("POST"))
        .and(path("/prom/api/v1/query_range"))
        .and(header("authorization", format!("Bearer {BACKEND_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "success",
            "data": { "resultType": "matrix", "result": [
                { "metric": { "replica": "pod-a", "tenant": TENANT_SECRET },
                  "values": [[now - 30, "1"], [now - 15, "1"]] },
                { "metric": { "replica": "pod-b" },
                  "values": [[now - 30, "1"], [now - 15, "NaN"]] }
            ] }
        })))
        .mount(&backend)
        .await;
    let server = WyrdTestServer::builder()
        .with_platform_metrics_for_test(
            &format!("{}/prom", backend.uri()),
            Some(SecretString::from(BACKEND_TOKEN)),
        )
        .start_bound()
        .await?;
    let platform = platform_admin(&server).await?;
    let status = platform.telemetry_status().await?;
    assert_eq!(status.metrics, SourceState::Available);
    assert_eq!(status.scrape_interval_seconds, 15);

    let view = |panels: &[MetricPanel]| MetricsQueryRequest {
        panels: panels
            .iter()
            .map(|&panel| PanelRead {
                panel,
                replica: None,
            })
            .collect(),
        from: None,
        to: None,
        step_seconds: None,
    };
    let decisions = || -> Result<usize, ServerJourneyError> {
        Ok(stored_system_rows(&server, "audit_log")?
            .into_iter()
            .filter(|row| row.iter().any(|cell| cell.contains("platform_telemetry")))
            .count())
    };
    server.await_audit_retained().await?;
    let before = decisions()?;
    let request = view(&[MetricPanel::FleetReplicas, MetricPanel::ManagedMemory]);
    let answer = platform.query_metrics(&request).await?;
    server.await_audit_retained().await?;
    assert_eq!(
        decisions()? - before,
        1,
        "a view's panels stage one permission decision"
    );
    assert_eq!(
        answer
            .panels
            .iter()
            .map(|panel| panel.panel)
            .collect::<Vec<_>>(),
        [MetricPanel::FleetReplicas, MetricPanel::ManagedMemory]
    );
    let PanelOutcome::Series(panel) = &answer.panels[0].outcome else {
        return Err(format!("the fleet panel failed: {answer:?}").into());
    };
    assert_eq!(panel.series.len(), 2, "both replicas are reported");
    for series in &panel.series {
        assert!(
            series.labels.keys().all(|key| key == "replica"),
            "only closed dimensions leave the adapter: {:?}",
            series.labels
        );
    }
    let pod_b = panel
        .series
        .iter()
        .find(|series| series.labels.get("replica").map(String::as_str) == Some("pod-b"))
        .expect("pod-b is reported");
    assert_eq!(
        pod_b.points.iter().map(|point| point.t).collect::<Vec<_>>(),
        [now - 30],
        "the roster answers each replica's newest served sample; a NaN is a gap, not a zero"
    );
    let PanelOutcome::Series(memory) = &answer.panels[1].outcome else {
        return Err(format!("the memory panel failed: {answer:?}").into());
    };
    assert!(
        memory.series.iter().any(|series| series.points.len() == 2),
        "a chart keeps its history"
    );
    let answered = serde_json::to_string(&(&status, &answer))?;
    assert!(
        !answered.contains(TENANT_SECRET)
            && !answered.contains(BACKEND_TOKEN)
            && !answered.contains(&backend.uri()),
        "no backend credential, address or undeclared label value is returned"
    );

    // Each telemetry route checks the live grant the platform session
    // resolved and stages its decision with no SQL of its own: neither a
    // product read nor an authorization transaction runs under any handler,
    // while the session's grant is still read on every request. Status and
    // metrics reach no Bifrost table; a trace read is one statement.
    let (_, telemetry) = shared_process_telemetry_for_test()?;
    for handler in [
        "telemetry_status",
        "query_metrics",
        "search_traces",
        "read_trace",
    ] {
        let checkpoint = telemetry.checkpoint()?;
        match handler {
            "telemetry_status" => drop(platform.telemetry_status().await?),
            "query_metrics" => drop(platform.query_metrics(&request).await?),
            "search_traces" => drop(
                platform
                    .search_traces(&TraceSearchRequest::default())
                    .await?,
            ),
            _ => {
                let missing = platform
                    .server_trace(
                        &TraceId::from_hex("00000000000000000000000000000001")?,
                        None,
                    )
                    .await;
                assert!(
                    matches!(missing, Err(WyrdError::NotFound { .. })),
                    "{missing:?}"
                );
            }
        }
        let (root, trace) = finished_request(&telemetry, &checkpoint, handler).await?;
        let statements = statements_under(&root, &trace, "wyrd.diagnostic");
        assert!(
            statements.is_empty(),
            "{handler} runs no SQL of its own: {statements:?}"
        );
        assert_eq!(
            trace
                .iter()
                .filter(|span| span.name == "bifrost.oracle.query")
                .count(),
            usize::from(matches!(handler, "search_traces" | "read_trace")),
            "only a trace read is a Bifrost statement: {handler}"
        );
        let grant_reads = trace
            .iter()
            .flat_map(|span| &span.events)
            .filter(|event| {
                event
                    .attributes
                    .values()
                    .any(|value| value.contains("principal_grants"))
            })
            .count();
        assert!(
            grant_reads >= 1,
            "{handler} still reads the live grant: {:?}",
            trace
                .iter()
                .map(|span| (&span.name, &span.events))
                .collect::<Vec<_>>()
        );
    }

    let base = server.base_url().ok_or("bound HTTP URL")?;
    let tenant_key = server
        .bootstrap_service_in_tenant(server.data_tenant_id(), "telemetry-tenant", &["admin"])
        .await?
        .api_key()
        .ok_or("the service has an API key")?
        .clone();
    let tenant_token = server.exchange_api_key(&tenant_key).await?;
    let http = reqwest::Client::new();
    let (code, problem) = refused(
        http.get(format!("{base}/platform/telemetry/status"))
            .header("x-wyrd-access-token", format!("Bearer {tenant_token}")),
    )
    .await?;
    assert_eq!(code, 401, "a tenant token reaches no platform route");
    assert_eq!(problem, "WYRD_AUTH_401_UNAUTHENTICATED");

    let operator = server.operator_pool();
    let withdraw = "UPDATE platform.principal_grants SET permissions = \
         (SELECT COALESCE(jsonb_agg(grant_), '[]'::jsonb) FROM jsonb_array_elements(permissions) grant_ \
          WHERE grant_->>'resource' <> 'platform_telemetry')";
    sqlx::query(withdraw).execute(operator.pool()).await?;
    let backend_calls = backend
        .received_requests()
        .await
        .map_or(0, |calls| calls.len());
    server.await_audit_retained().await?;
    let before = decisions()?;
    let cached = platform.query_metrics(&request).await;
    assert!(
        matches!(cached, Err(WyrdError::PermissionDeniedRbac { .. })),
        "a withdrawn grant refuses even the cached answer: {cached:?}"
    );
    server.await_audit_retained().await?;
    assert_eq!(
        decisions()? - before,
        1,
        "a refused read stages one permission decision"
    );
    let uncached = platform
        .query_metrics(&view(&[MetricPanel::ProcessMemory]))
        .await;
    assert!(
        matches!(uncached, Err(WyrdError::PermissionDeniedRbac { .. })),
        "{uncached:?}"
    );
    let checkpoint = telemetry.checkpoint()?;
    let missing = platform.search_traces(&TraceSearchRequest::default()).await;
    assert!(
        matches!(missing, Err(WyrdError::PermissionDeniedRbac { .. })),
        "a grant without the permission reads no diagnostics: {missing:?}"
    );
    let (_, trace) = finished_request(&telemetry, &checkpoint, "search_traces").await?;
    assert_eq!(
        trace
            .iter()
            .filter(|span| span.name == "bifrost.oracle.query")
            .count(),
        0,
        "a refused search starts no Bifrost statement: {:?}",
        trace.iter().map(|span| &span.name).collect::<Vec<_>>()
    );
    assert_eq!(
        backend
            .received_requests()
            .await
            .map_or(0, |calls| calls.len()),
        backend_calls,
        "a refused read calls no backend"
    );
    sqlx::query(
        "UPDATE platform.principal_grants SET permissions = permissions || \
         '[{\"resource\": \"platform_telemetry\", \"action\": \"read\", \"scope\": \"all\"}]'::jsonb",
    )
    .execute(operator.pool())
    .await?;
    platform.query_metrics(&request).await?;

    backend.reset().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(6))
                .set_body_json(json!({ "status": "success",
                    "data": { "resultType": "matrix", "result": [] } })),
        )
        .mount(&backend)
        .await;
    // Four panels none of the earlier reads cached hold every backend call
    // until the query deadline; the fifth waits for a call that never frees
    // and is busy by that deadline.
    let slow = platform
        .query_metrics(&view(&[
            MetricPanel::ProcessMemory,
            MetricPanel::ProcessCpu,
            MetricPanel::MemoryPressure,
            MetricPanel::ManagedMemoryCapacity,
            MetricPanel::MemoryPools,
        ]))
        .await?;
    let mut causes: Vec<_> = slow
        .panels
        .iter()
        .map(|panel| match &panel.outcome {
            PanelOutcome::Problem(problem)
                if problem.code == "WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE" =>
            {
                problem.details["cause"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            }
            other => format!("{other:?}"),
        })
        .collect();
    causes.sort();
    assert_eq!(
        causes,
        ["busy", "deadline", "deadline", "deadline", "deadline"],
        "overload and a slow backend are retryable unavailable"
    );
    server.shutdown().await?;
    Ok(())
}
