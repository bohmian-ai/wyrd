//! Typed Verify search, summary, disjunctive facets, physical plan bounds,
//! pinned `result_id` inspection, progressive execution sub-reads, statement
//! and catalog budgets, cancellation, and retained judgments.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use axum::body::{Body, to_bytes};
use axum::extract::FromRequestParts as _;
use axum::http::{Method, Request, StatusCode, header};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_runtime::Permission;
use wyrd_server_analytics::query::collect::BoundedQuery;
use wyrd_server_auth::Caller;
use wyrd_server_outbox::scribe_outbox::ScribeWrite;
use wyrd_server_verification::control::reviews::{build_members_sql, build_reviews_sql};
use wyrd_server_verification::control::search::{
    VerifyFacetPosition, VerifySql, build_facet_sql, build_summary_timeline_sql,
    build_summary_verifiers_sql, build_verify_page_sql,
};
use wyrd_server_verification::inputs::{GroupSelector, SelectionRange, SlotSelection, SourceRef};
use wyrd_server_verification::results::{InputRecord, ResultPayloadBuilder, ResultRun};
use wyrd_spec::auth::{Attribution, CardPermissionScope};
use wyrd_spec::card::verifier::{Check, SourceText};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::{
    BindingId, CardName, CardUid, ExecutionId, RepositoryId, SlotName, VerificationResultId,
};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::QueryParam;
use wyrd_spec::verification::VerificationVerdict;
use wyrd_spec::verification::execution::{
    ExecutedOutcome, ExecutedRequirement, RequirementOutcome, RequirementResult,
};
use wyrd_spec::verification::ids::TaskId;
use wyrd_spec::verification::review::{
    PullRequestReviewMembersRequest, ReviewScope, ReviewedPullRequest,
    SearchPullRequestReviewsRequest,
};
use wyrd_spec::verification::search::{
    VerifyFacetField, VerifyFilter, VerifyGroupBy, VerifySearchRequest,
};
use wyrd_testing::verification::{Published, VerificationFixture};
use wyrd_testing::{Bootstrap, StatementCapture, WyrdTestServer};

mod published;

/// Bearer of a new user holding `roles`.
///
/// # Panics
/// Panics when the user does not bootstrap.
async fn jwt_for(server: &WyrdTestServer, name: &str, roles: &[&str]) -> String {
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user(name, roles)
        .await
        .expect("bootstrap user")
    else {
        panic!("expected user bootstrap");
    };
    jwt
}

/// Handler spans whose statements and Oracle submissions are measured.
const HANDLERS: &[&str] = &[
    "verify_search",
    "verify_summary",
    "verify_values",
    "get_execution_input_slot",
    "get_execution_group_members",
    "get_execution_drift",
    "get_execution_review",
    "get_publication_text",
];

/// The caller a bearer authenticates as.
///
/// # Panics
/// Panics when the bearer is refused.
async fn resolve_caller_from_jwt(server: &WyrdTestServer, jwt: &str) -> Caller {
    let slug = server.pg_fixture().tenant_slug();
    let request = Request::builder()
        .uri(format!("/v1/tenants/{slug}/cards"))
        .header("x-wyrd-access-token", format!("Bearer {jwt}"))
        .body(())
        .expect("auth request builds");
    let (mut parts, ()) = request.into_parts();
    let wyrd_server_http::HttpPrincipal(principal) =
        wyrd_server_http::HttpPrincipal::from_request_parts(&mut parts, server.state())
            .await
            .expect("bearer JWT authenticates against live Postgres authority");
    Caller::from_authenticated(&principal, RequestId::now_v7())
}

/// Send one tenant-scoped request and decode its JSON answer.
///
/// # Panics
/// Panics when the request does not build or the answer is not JSON.
async fn send(
    server: &WyrdTestServer,
    jwt: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let slug = server.pg_fixture().tenant_slug();
    let uri = format!("/v1/tenants/{slug}{path}");
    let mut req = Request::builder()
        .method(method.clone())
        .uri(uri)
        .header("x-wyrd-access-token", format!("Bearer {jwt}"));
    if method == Method::POST && path == "/cards" {
        req = req.header("idempotency-key", format!("pg-vs-{}", Uuid::new_v4()));
    }
    let body = match body {
        Some(v) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp = server
        .oneshot(req.body(body).expect("valid request"))
        .await
        .expect("router answers");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .expect("read body");
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            panic!(
                "non-json ({status}): {e}: {}",
                String::from_utf8_lossy(&bytes)
            )
        })
    };
    (status, json)
}

/// PostgreSQL statements one request issued, by purpose. Every captured
/// statement lands in exactly one class, so none can be silently discarded.
#[derive(Debug, Default, PartialEq, Eq)]
struct Spend {
    /// Transaction framing: tenant binding, begin, commit, rollback.
    framing: usize,
    /// Principal, role and credential reads.
    authorization: usize,
    /// Oracle catalog cut lookups.
    catalog: usize,
    /// Everything else, which for these reads is Card metadata.
    metadata: usize,
}

impl Spend {
    /// Classify a complete capture.
    fn of(statements: &[(String, String)]) -> Self {
        let mut spend = Self::default();
        for (_, sql) in statements {
            let sql = sql.trim();
            let class = if sql.contains("oracle_read_table_cut") {
                &mut spend.catalog
            } else if ["BEGIN", "COMMIT", "ROLLBACK"].contains(&sql)
                || sql.starts_with("SELECT set_config('app.current_tenant'")
            {
                &mut spend.framing
            } else if sql.contains("wyrd.auth_") || sql.contains("platform.") {
                &mut spend.authorization
            } else {
                &mut spend.metadata
            };
            *class += 1;
        }
        spend
    }
}

/// One measured search page.
struct Measured {
    /// The decoded page.
    page: Value,
    /// Rows it returned.
    items: usize,
    /// PostgreSQL statements it issued.
    spend: Spend,
    /// Oracle submissions it made.
    submissions: usize,
}

/// Send one request, returning its answer and exact Oracle submissions.
///
/// # Panics
/// Panics when the request does not complete.
async fn counted(
    capture: &StatementCapture,
    server: &WyrdTestServer,
    jwt: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value, usize) {
    let _ = capture.take_submissions();
    let (status, answer) = send(server, jwt, method, path, body).await;
    (status, answer, capture.take_submissions())
}

/// Repeat a search until Oracle serves its tables from memory, then measure
/// one more. The catalog listeners connect after the server binds and every
/// publication invalidates a cut, so the first reads may look one up.
///
/// # Panics
/// Panics when a search fails or the catalog never warms.
async fn measured_search(
    capture: &StatementCapture,
    server: &WyrdTestServer,
    jwt: &str,
    body: Value,
) -> Measured {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let _ = capture.take();
        let (status, page) = send(
            server,
            jwt,
            Method::POST,
            "/verification/search",
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let spend = Spend::of(&capture.take());
        if spend.catalog == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the catalog cuts never warmed: {spend:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let (status, page, submissions) = counted(
        capture,
        server,
        jwt,
        Method::POST,
        "/verification/search",
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    Measured {
        items: page["items"].as_array().expect("page items").len(),
        spend: Spend::of(&capture.take()),
        page,
        submissions,
    }
}

/// Stages recorded inputs and results of one Verifier about one Card, so a
/// journey controls completion times and selected results without a worker.
#[derive(Clone, Copy)]
struct Recorded<'a> {
    /// Server whose Scribe outbox receives the rows.
    server: &'a WyrdTestServer,
    /// The Card verified.
    card: &'a CardUid,
    /// That Card's recorded scope.
    subject: &'a CardPermissionScope,
    /// The Verifier judging it.
    verifier: &'a CardUid,
    /// The binding every row records, if any.
    binding: Option<BindingId>,
}

impl Recorded<'_> {
    /// The row builder of `execution_id`, whose rows start and end at `at`.
    fn builder(&self, execution_id: ExecutionId, at: DateTime<Utc>) -> ResultPayloadBuilder<'_> {
        ResultPayloadBuilder::new(
            ResultRun {
                execution_id,
                run_id: None,
                verifier_version: "1.0.0",
                card_uid: self.card,
                subject: Some(self.subject),
                owner_card_uid: Some(self.card),
                group_id: None,
                deployment_environment: Some("prod"),
                binding_id: self.binding,
                trigger: None,
                window: None,
            },
            self.verifier,
            at,
            at,
        )
    }

    /// Stage one input record accepted at `at`.
    ///
    /// # Panics
    /// Panics when the row does not build or the outbox refuses it.
    fn input(&self, execution_id: ExecutionId, at: DateTime<Utc>, record: InputRecord<'_>) {
        let row = self
            .builder(execution_id, at)
            .inputs(record)
            .expect("input row builds");
        assert!(self.server.state().bifrost.scribe_outbox().stage(
            self.server.data_tenant_id(),
            ScribeWrite::ExecutionInputs {
                row,
                attribution: Attribution::unresolved(),
                queued: None,
            },
        ));
    }

    /// Stage one judgment of the `score-ok` requirement completed at `at`.
    ///
    /// # Panics
    /// Panics when the payload does not build or the outbox refuses it.
    fn result(
        &self,
        execution_id: ExecutionId,
        result_id: VerificationResultId,
        at: DateTime<Utc>,
        verdict: VerificationVerdict,
    ) {
        let passed = verdict == VerificationVerdict::Passed;
        let check: Check = serde_json::from_value(json!({
            "kind": "assert",
            "path": "inputs.score",
            "operator": "equals",
            "expected": 1
        }))
        .expect("assert check");
        let outcome = ExecutedOutcome {
            verdict,
            requirements: vec![ExecutedRequirement {
                result: RequirementResult {
                    id: TaskId::new("score-ok").expect("requirement id"),
                    step: None,
                    item_index: None,
                    iteration_index: None,
                    statement: "Score equals 1".to_owned(),
                    outcome: if passed {
                        RequirementOutcome::Passed
                    } else {
                        RequirementOutcome::Failed
                    },
                    reason: "recorded".to_owned(),
                    actual: Some(json!(u8::from(passed))),
                    citations: Vec::new(),
                    rejected_citations: Vec::new(),
                    data: None,
                    detail: None,
                },
                check,
                provenance: None,
                tool_calls: Vec::new(),
            }],
            steps: Vec::new(),
            evidence: BTreeMap::new(),
        };
        let payload = self
            .builder(execution_id, at)
            .build_as(result_id, &outcome)
            .expect("result payload builds");
        assert!(self.server.state().bifrost.scribe_outbox().stage(
            self.server.data_tenant_id(),
            ScribeWrite::Result {
                payload,
                attribution: Attribution::unresolved(),
                acked: Mutex::new(None),
            },
        ));
    }
}

/// One operator of an explained plan and the operators feeding it.
#[derive(Debug)]
struct PlanNode {
    /// Operator name, such as `HashJoinExec`.
    operator: String,
    /// Everything the operator printed after its name.
    attrs: String,
    /// Input operators, in plan order.
    children: Vec<PlanNode>,
}

impl PlanNode {
    /// Rebuild the operator tree from the plan text's indentation.
    ///
    /// # Panics
    /// Panics when the text holds no operator.
    fn parse(plan: &str) -> Self {
        /// Attach every open node at least as deep as `depth` to its parent.
        fn close(open: &mut Vec<(usize, PlanNode)>, depth: usize) {
            while open.len() > 1 && open.last().is_some_and(|(at, _)| *at >= depth) {
                let (_, node) = open.pop().expect("an open node");
                open.last_mut().expect("its parent").1.children.push(node);
            }
        }
        let mut open: Vec<(usize, Self)> = Vec::new();
        for line in plan.lines().filter(|line| !line.trim().is_empty()) {
            let text = line.trim_start();
            let depth = line.len() - text.len();
            let (operator, attrs) = text.split_once(':').unwrap_or((text, ""));
            close(&mut open, depth);
            open.push((
                depth,
                Self {
                    operator: operator.trim().to_owned(),
                    attrs: attrs.trim().to_owned(),
                    children: Vec::new(),
                },
            ));
        }
        close(&mut open, 0);
        open.pop().expect("a plan has a root").1
    }

    /// Every node's path, from this root down to and including the node.
    fn paths(&self) -> Vec<Vec<&Self>> {
        let mut paths = vec![vec![self]];
        for child in &self.children {
            for tail in child.paths() {
                paths.push(std::iter::once(self).chain(tail).collect());
            }
        }
        paths
    }

    /// Whether this node reads stored rows of a table. A live Scribe leaf is
    /// not one: it prints no predicate, and shares the filter of the published
    /// scan it is unioned with.
    fn is_scan(&self) -> bool {
        ["TableScan", "DataSourceExec", "VortexTopKScanExec"].contains(&self.operator.as_str())
    }

    /// The restriction this node itself applies; empty when it applies none.
    fn restriction(&self) -> &str {
        let attrs = self.attrs.split(", projection=").next().unwrap_or_default();
        if self.operator.starts_with("Filter") {
            return attrs;
        }
        ["_filters=[", "predicate"]
            .iter()
            .find_map(|marker| self.attrs.split_once(marker))
            .map_or("", |(_, restriction)| restriction)
    }
}

/// The restrictions on the scan ending `path`: its own, and those of filters
/// on its direct input branch. The walk stops at the first operator that joins,
/// aggregates or orders, so a filter elsewhere in the plan never counts.
fn scan_restrictions(path: &[&PlanNode]) -> String {
    path.iter()
        .rev()
        .enumerate()
        .take_while(|(above, node)| {
            *above == 0
                || node.operator.starts_with("Union")
                || (node.children.len() == 1
                    && !["Aggregate", "Sort", "Limit", "Join", "Window"]
                        .iter()
                        .any(|stop| node.operator.contains(stop)))
        })
        .map(|(_, node)| node.restriction())
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// The unqualified column a plan token names, such as `ended_at` for both
/// `(r.ended_at` and `ended_at@4,`.
fn plan_column(token: &str) -> &str {
    token
        .split('@')
        .next()
        .unwrap_or_default()
        .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
        .find(|part| !part.is_empty())
        .unwrap_or_default()
}

/// Whether `text` compares `column` to a value with one of `operators`.
fn compares(text: &str, column: &str, operators: &[&str]) -> bool {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    tokens
        .windows(3)
        .any(|w| plan_column(w[0]) == column && operators.contains(&w[1]))
}

/// Whether a join operator equates `column` on both of its sides.
fn joins_on(node: &PlanNode, column: &str) -> bool {
    let condition = node.attrs.split(", projection=").next().unwrap_or_default();
    let tokens: Vec<&str> = condition.split_whitespace().collect();
    node.operator.contains("Join")
        && tokens
            .windows(3)
            .any(|w| w[1] == "=" && plan_column(w[0]) == column && plan_column(w[2]) == column)
}

/// The optimized logical and physical plans of one statement.
struct Explained {
    /// Optimized logical plan.
    logical: PlanNode,
    /// Physical plan the statement would run.
    physical: PlanNode,
}

/// Explain `sql` through the same bounded query boundary production uses.
///
/// # Panics
/// Panics when the statement does not plan or a plan layer is missing.
async fn explain(
    server: &WyrdTestServer,
    caller: &Caller,
    sql: &str,
    params: &[QueryParam],
) -> Explained {
    let mut caller = caller.clone();
    caller.request_id = RequestId::now_v7();
    let rows = BoundedQuery::new(server.state().analytics().clone())
        .run_keyed(
            caller,
            format!("EXPLAIN {sql}"),
            params.to_vec(),
            16,
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap_or_else(|error| panic!("EXPLAIN plans: {error:?}\n{sql}"));
    let layer = |kind: &str| {
        let text = rows
            .iter()
            .find(|row| row.get("plan_type").and_then(Value::as_str) == Some(kind))
            .and_then(|row| row.get("plan").and_then(Value::as_str))
            .unwrap_or_else(|| panic!("EXPLAIN returns a {kind}"));
        PlanNode::parse(text)
    };
    Explained {
        logical: layer("logical_plan"),
        physical: layer("physical_plan"),
    }
}

/// What one Verify population statement's plan must show beyond its bounds.
#[derive(Clone, Copy)]
struct Expected<'a> {
    /// Ordering keys, in order, and the row count that must bound them.
    order: Option<(&'a [&'a str], u32)>,
    /// A literal of the caller's predicate that must restrict the input scan.
    identity: Option<&'a str>,
}

/// Keys of a page in its default order, newest first.
const NEWEST_FIRST: &[&str] = &["recorded_at DESC NULLS LAST", "execution_id DESC"];

/// Keys of the same page arranged by subject.
const SUBJECT_THEN_NEWEST: &[&str] = &[
    "subject_name",
    "recorded_at DESC NULLS LAST",
    "execution_id DESC",
];

/// Keys of a facet page, most executions first, in the logical plan.
const MOST_FREQUENT: &[&str] = &["frequency DESC", "value ASC NULLS LAST"];

/// Keys of a verdict facet page in the physical plan, where `SortExec` sits
/// directly above `AggregateExec` before the projection renames its columns.
const MOST_FREQUENT_PHYSICAL: &[&str] = &["count(Int64(1)) DESC", "verdict ASC NULLS LAST"];

/// Keys of the ranked Verifiers, most failures first, in the logical plan.
const MOST_FAILED: &[&str] = &["failed DESC", "total DESC", "verifier_card_uid ASC"];

/// Keys of the ranked Verifiers in the physical plan, where `SortExec` sits
/// directly above `AggregateExec` before the projection renames its columns.
const MOST_FAILED_PHYSICAL: &[&str] = &[
    "count(Int64(1)) FILTER (WHERE executions.verdict = Utf8(\"failed\")) DESC",
    "count(Int64(1)) DESC",
    "verifier_card_uid ASC",
];

/// Every way `plan` breaks the pruning, selection and ordering contract of a
/// recorded-range Verify statement. Logical and physical layers are judged
/// apart, so one cannot vouch for the other.
fn violations(plan: &Explained, expected: Expected<'_>) -> Vec<String> {
    let mut found = Vec::new();
    for (layer, root) in [("logical", &plan.logical), ("physical", &plan.physical)] {
        let paths = root.paths();
        for (table, column, bounded_above) in [
            ("execution_inputs", "recorded_at", true),
            ("execution_events", "occurred_at", false),
            ("results", "ended_at", false),
        ] {
            // A physical scan prints no table name; each table's time column
            // is always in its scan and in no other scan of these statements.
            let scans: Vec<_> = paths
                .iter()
                .filter(|path| {
                    path.last().is_some_and(|node| {
                        let name = if layer == "logical" {
                            format!("verification.{table}")
                        } else {
                            column.to_owned()
                        };
                        node.is_scan() && node.attrs.contains(&name)
                    })
                })
                .collect();
            if scans.is_empty() {
                found.push(format!("{layer}: no {table} scan"));
            }
            for path in scans {
                let restrictions = scan_restrictions(path);
                if !compares(&restrictions, column, &[">=", ">"]) {
                    found.push(format!("{layer}: {table} scan has no lower {column} bound"));
                }
                if bounded_above && !compares(&restrictions, column, &["<", "<="]) {
                    found.push(format!("{layer}: {table} scan has no upper {column} bound"));
                }
                if table == "execution_inputs"
                    && expected
                        .identity
                        .is_some_and(|identity| !restrictions.contains(identity))
                {
                    found.push(format!("{layer}: {table} scan has no identity predicate"));
                }
            }
        }
        let nodes = || paths.iter().filter_map(|path| path.last());
        if !nodes().any(|node| joins_on(node, "result_id")) {
            found.push(format!("{layer}: checkpoint result_id is not joined"));
        }
        for sort in nodes().filter(|node| node.operator == "SortExec") {
            if !sort.attrs.contains("fetch=") {
                found.push(format!("{layer}: unbounded SortExec {}", sort.attrs));
            }
        }
        if let Some((keys, limit)) = expected.order {
            let layer_keys = if layer == "physical" && keys == MOST_FAILED {
                MOST_FAILED_PHYSICAL
            } else if layer == "physical" && keys == MOST_FREQUENT {
                MOST_FREQUENT_PHYSICAL
            } else {
                keys
            };
            let bounded = nodes().any(|node| {
                let ordered = ["Sort", "TopK"]
                    .iter()
                    .any(|name| node.operator.contains(name));
                ordered && orders_by(&node.attrs, layer_keys) && fetches(&node.attrs, limit)
            });
            if !bounded {
                found.push(format!(
                    "{layer}: no ordering by {layer_keys:?} bounded to {limit}"
                ));
            }
        }
    }
    found
}

/// Whether `attrs` prints every ordering key in `keys`, in that order.
fn orders_by(attrs: &str, keys: &[&str]) -> bool {
    let plain = regex::Regex::new(r"@\d+")
        .expect("column index pattern")
        .replace_all(attrs, "");
    let mut rest = plain.as_ref();
    keys.iter().all(|key| match rest.split_once(key) {
        Some((_, after)) => {
            rest = after;
            true
        }
        None => false,
    })
}

/// Whether `attrs` prints a fetch of exactly `limit` rows.
fn fetches(attrs: &str, limit: u32) -> bool {
    attrs.split("fetch=").skip(1).any(|after| {
        after
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .is_some_and(|count| count == limit.to_string())
    })
}

/// A caller searches, summarizes, facets and opens recorded executions within
/// fixed budgets: grouped pages visit every execution once, statement and
/// catalog cost stay constant from 1 to 50 rows, refused requests reach no
/// Oracle, group and drift reads keep recorded identities, cancellation leaves
/// nothing running, and a judgment outlives its Verifier.
///
/// # Panics
/// Panics if any search, summary, facet, budget, cancellation, or
/// retained-judgment invariant fails.
#[tokio::test(flavor = "multi_thread")]
async fn verify_search_summary_values_and_progressive_reads() {
    let capture = StatementCapture::installed(HANDLERS);
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    let admin = jwt_for(&server, "vs-admin", &["admin"]).await;
    let fixture = VerificationFixture::provision(server.state(), server.data_tenant_id())
        .await
        .expect("fixture provisions");

    let (svc_a, _) = fixture.service("verify-svc-a").await.expect("service a");
    let (svc_b, _) = fixture.service("verify-svc-b").await.expect("service b");
    let verifier = fixture.drift_verifier("verify-v1").await.expect("verifier");

    // Seed 1 initial queued execution to measure baseline budget at 1 populated row.
    let first_queued = fixture
        .submit(&verifier, &svc_a, BTreeMap::new())
        .await
        .expect("submit first queued");
    server.flush_bifrost().await.expect("flush 1 row");

    let now = Utc::now();
    let from = (now - Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let to_1 = (now + Duration::minutes(5)).to_rfc3339_opts(SecondsFormat::Secs, true);

    // One populated row, with every catalog cut in memory. A labelled page
    // costs exactly one Card lookup; an unlabelled page costs no PostgreSQL.
    let page = |to: &str, labels: bool| json!({ "from": from, "to": to, "limit": 50, "include_labels": labels });
    let one_labelled = measured_search(capture, &server, &admin, page(&to_1, true)).await;
    assert_eq!(one_labelled.items, 1);
    assert_eq!(one_labelled.submissions, 1);
    assert_eq!(
        (
            one_labelled.spend.metadata,
            one_labelled.spend.authorization,
            one_labelled.spend.catalog
        ),
        (1, 0, 0),
        "one row's labels cost one batched Card lookup: {:?}",
        one_labelled.spend
    );
    let one_plain = measured_search(capture, &server, &admin, page(&to_1, false)).await;
    assert_eq!(
        (one_plain.items, one_plain.submissions, &one_plain.spend),
        (1, 1, &Spend::default()),
        "a warm unlabelled page issues no PostgreSQL statement"
    );

    // Sensitivity: grouping by pull request reads a table no request has
    // touched yet, so its one deliberate catalog lookup must trip the probe
    // that the warm assertions above and below rely on.
    let _ = capture.take();
    let (st_cold, cold) = send(
        &server,
        &admin,
        Method::POST,
        "/verification/search",
        Some(json!({ "from": from, "to": to_1, "group_by": "pull_request" })),
    )
    .await;
    assert_eq!(st_cold, StatusCode::OK, "{cold}");
    let cold_spend = Spend::of(&capture.take());
    assert!(
        cold_spend.catalog > 0,
        "an extra catalog lookup is observed by the probe: {cold_spend:?}"
    );

    // Now scale to 50+ populated rows across two subjects/services + completed direct
    // executions (for drift history and fractional durations) + published files.
    let mut expected_ids = BTreeSet::new();
    expected_ids.insert(first_queued.to_string());

    for i in 0..24 {
        let target_svc = if i % 2 == 0 { &svc_a } else { &svc_b };
        let id = fixture
            .submit(&verifier, target_svc, BTreeMap::new())
            .await
            .expect("submit queued scale");
        expected_ids.insert(id.to_string());
    }

    // Create 25 direct completed executions via HTTP `/verification/execute` so we have
    // completed verdicts and real fractional durations.
    let (st_reg_v, reg_v) = send(
        &server,
        &admin,
        Method::POST,
        "/cards",
        Some(json!({
            "submissions": [{
                "apiVersion": "wyrd/v1",
                "kind": "Verifier",
                "metadata": { "name": "direct-check", "version": "1.0.0" },
                "spec": {
                    "inputs": { "score": { "type": "json" } },
                    "requirements": [{
                        "id": "score-ok",
                        "statement": "Score equals 1",
                        "check": { "kind": "assert", "path": "inputs.score", "operator": "equals", "expected": 1 }
                    }]
                },
                "artifacts": []
            }]
        })),
    )
    .await;
    assert!(
        st_reg_v == StatusCode::OK || st_reg_v == StatusCode::CREATED,
        "register direct verifier: {st_reg_v} {reg_v}"
    );
    let direct_verifier_uid = reg_v["root"]["uid"]
        .as_str()
        .expect("direct verifier uid")
        .to_owned();

    let mut direct_exec_ids = Vec::new();
    for i in 0..25 {
        let (st_ex, ex) = send(
            &server,
            &admin,
            Method::POST,
            "/verification/execute",
            Some(json!({
                "verifier_card_uid": direct_verifier_uid,
                "card_uid": svc_a.as_str(),
                "inputs": { "score": { "kind": "json", "value": i32::from(i % 4 != 0) } }
            })),
        )
        .await;
        assert_eq!(st_ex, StatusCode::OK, "direct execute {i}: {ex}");
        let eid = ex["execution_id"].as_str().expect("exec_id").to_owned();
        expected_ids.insert(eid.clone());
        direct_exec_ids.push(eid);
    }

    let pub_exec_id = fixture
        .publish(
            server.state(),
            &[
                (
                    "draft",
                    "report",
                    Published::File(b"hello utf8 preview".to_vec()),
                ),
                (
                    "draft",
                    "bin",
                    Published::File(vec![0xff, 0xfe, 0x00, 0x01]),
                ),
            ],
        )
        .await
        .expect("publish files");
    expected_ids.insert(pub_exec_id.to_string());
    server.flush_bifrost().await.expect("flush 50+ rows");

    let to = (Utc::now() + Duration::minutes(5)).to_rfc3339_opts(SecondsFormat::Secs, true);

    // 1. The same pages over 50 rows cost exactly what one row cost.
    let fifty_labelled = measured_search(capture, &server, &admin, page(&to, true)).await;
    assert_eq!(fifty_labelled.items, 50);
    assert_eq!(
        (&fifty_labelled.spend, fifty_labelled.submissions),
        (&one_labelled.spend, one_labelled.submissions),
        "a labelled page costs the same at 1 and 50 rows"
    );
    let fifty_plain = measured_search(capture, &server, &admin, page(&to, false)).await;
    assert_eq!(
        (
            fifty_plain.items,
            fifty_plain.submissions,
            &fifty_plain.spend
        ),
        (50, 1, &Spend::default()),
        "a warm unlabelled page of 50 issues no PostgreSQL statement"
    );
    let executed_sql = fifty_plain.page["executed_sql"]
        .as_str()
        .expect("executed_sql");
    let executed_params = fifty_plain.page["executed_params"].clone();

    // 2. Complete tuple pagination across groups, fractional durations, and
    // unfinished null rows: exact set equality, no omissions or duplicates.
    let mut traversed = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..20 {
        let mut body = json!({
            "from": from,
            "to": to,
            "group_by": "subject_name",
            "sort": "duration_ms",
            "direction": "desc",
            "limit": 9,
            "include_labels": false
        });
        if let Some(c) = &cursor {
            body["cursor"] = json!(c);
        }
        let (st, page) = send(
            &server,
            &admin,
            Method::POST,
            "/verification/search",
            Some(body),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{page}");
        let items = page["items"].as_array().expect("grouped page items");
        for item in items {
            traversed.push(item["execution_id"].as_str().expect("id").to_owned());
        }
        cursor = page["next_cursor"].as_str().map(ToOwned::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    let unique_traversed: BTreeSet<String> = traversed.iter().cloned().collect();
    assert_eq!(
        traversed.len(),
        unique_traversed.len(),
        "grouped duration_ms pagination must never duplicate rows"
    );
    assert_eq!(
        unique_traversed, expected_ids,
        "grouped duration_ms pagination must visit EVERY seeded row (including unfinished null durations) without skips"
    );

    // 2b. A malformed facet cursor is refused.
    let (st_bad_fc, bad_fc) = send(
        &server,
        &admin,
        Method::POST,
        "/verification/values",
        Some(json!({
            "from": from,
            "to": to,
            "fields": ["verdict"],
            "cursors": { "verdict": "not-a-valid-cursor-at-all" }
        })),
    )
    .await;
    assert_eq!(st_bad_fc, StatusCode::BAD_REQUEST, "{bad_fc}");
    assert_eq!(bad_fc["code"], json!("WYRD_SPEC_400_VALIDATION"));

    // 3. Predicates with invalid signatures are refused before any submission.
    let oracle_before_bad_sql = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle before bad sql");
    for bad_pred in [
        "lower(status, status) = 'x'",
        "sqrt(status) > 0",
        "sqrt(coalesce(status, 'bad')) > 0",
        "sqrt(nullif(status, 'ok')) > 0",
        "sqrt(nvl2(status, 'a', 'b')) > 0",
        "coalesce(status, 123) = 'x'",
        "left(status, 'bad') = 'ok'",
        "lower(status)",
        "nonexistent_col = 'x'",
        "abs('x') = 1",
    ] {
        let (st_bad, bad) = send(
            &server,
            &admin,
            Method::POST,
            "/verification/search",
            Some(json!({
                "from": from,
                "to": to,
                "filters": { "where_sql": bad_pred }
            })),
        )
        .await;
        assert_eq!(st_bad, StatusCode::BAD_REQUEST, "{bad_pred}: {bad}");
        assert_eq!(bad["code"], json!("WYRD_VALA_400_QUERY_INVALID_SQL"));
    }
    let oracle_after_bad_sql = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle after bad sql");
    assert_eq!(
        oracle_before_bad_sql, oracle_after_bad_sql,
        "invalid WHERE predicates must submit 0 queries to Bifrost Oracle"
    );

    // Invalid Verify page limits (0 and >200) must refuse with 400 and 0 Oracle submissions,
    // while exact boundary limits (1 and 200) succeed.
    let oracle_before_bad_limit = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle before bad limit");
    for bad_limit in [0u32, 201u32] {
        let (st_lim, lim_err) = send(
            &server,
            &admin,
            Method::POST,
            "/verification/search",
            Some(json!({ "from": from, "to": to, "limit": bad_limit })),
        )
        .await;
        assert_eq!(
            st_lim,
            StatusCode::BAD_REQUEST,
            "limit {bad_limit}: {lim_err}"
        );
    }
    let oracle_after_bad_limit = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle after bad limit");
    assert_eq!(
        oracle_before_bad_limit, oracle_after_bad_limit,
        "invalid page limits must submit 0 queries to Bifrost Oracle"
    );
    for ok_limit in [1u32, 200u32] {
        let (st_lim, lim_ok) = send(
            &server,
            &admin,
            Method::POST,
            "/verification/search",
            Some(json!({ "from": from, "to": to, "limit": ok_limit })),
        )
        .await;
        assert_eq!(st_lim, StatusCode::OK, "limit {ok_limit}: {lim_ok}");
    }

    // 4. Seed 33 executions of one binding over 11 tied `ended_at` instants,
    // so drift history has more than its 30 predecessors and must order ties
    // by execution ID.
    let binding_subject = CardPermissionScope::family(
        CardKind::Service,
        CardName::new("verify-svc-a").expect("svc name"),
    );
    let verifier_uid_typed = CardUid::new(&direct_verifier_uid).expect("verifier uid");
    let recorded = Recorded {
        server: &server,
        card: &svc_a,
        subject: &binding_subject,
        verifier: &verifier_uid_typed,
        binding: Some(BindingId::new_v7()),
    };
    let base_drift_ts = now - Duration::minutes(40);
    let mut drift_seeded: Vec<(DateTime<Utc>, ExecutionId, VerificationResultId)> =
        Vec::with_capacity(33);
    for idx in 0..33_i64 {
        let ended_at = base_drift_ts + Duration::seconds((idx / 3) * 10);
        let (eid, rid) = (ExecutionId::new_v7(), VerificationResultId::new_v7());
        recorded.input(
            eid,
            ended_at - Duration::milliseconds(50),
            InputRecord::Direct(&BTreeMap::new()),
        );
        recorded.result(eid, rid, ended_at, VerificationVerdict::Passed);
        drift_seeded.push((ended_at, eid, rid));
    }

    // 4b. Group pages over the seeded executions, with no queue row behind them.
    Box::pin(verify_group_snapshot_members(
        capture,
        Recorded {
            binding: None,
            ..recorded
        },
        &admin,
        now,
        &drift_seeded,
    ))
    .await;

    let first_direct_id = &direct_exec_ids[0];
    let last_direct_id = direct_exec_ids.last().expect("last direct");
    let (st_last_state, last_state) = send(
        &server,
        &admin,
        Method::GET,
        &format!("/verification/executions/{last_direct_id}"),
        None,
    )
    .await;
    assert_eq!(st_last_state, StatusCode::OK, "{last_state}");
    let last_result_id = last_state["result_id"]
        .as_str()
        .expect("last result_id")
        .to_owned();

    let oracle_before_input = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle before input");
    let (st_inp, inp) = send(
        &server,
        &admin,
        Method::GET,
        &format!("/verification/executions/{first_direct_id}/inputs/score"),
        None,
    )
    .await;
    assert_eq!(st_inp, StatusCode::OK, "{inp}");
    let oracle_after_input = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle after input");
    assert_eq!(
        oracle_after_input - oracle_before_input,
        1,
        "execution_input_slot must submit exactly 1 Bifrost statement"
    );

    // 5. Strict 30-predecessor drift ordering across timestamp ties, never self.
    let mut expected_sorted = drift_seeded.clone();
    expected_sorted.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.to_string().cmp(&b.1.to_string()))
    });
    let earliest_binding = &expected_sorted[0];
    let latest_binding = expected_sorted.last().expect("latest binding");
    let mut expected_30_ids: Vec<String> = expected_sorted[..expected_sorted.len() - 1]
        .iter()
        .rev()
        .take(30)
        .map(|(_, eid, _)| eid.to_string())
        .collect();
    // `execution_drift` selects the 30 latest predecessors descending across
    // `(ended_at, execution_id)` ties and returns them chronologically ascending.
    expected_30_ids.reverse();
    assert_eq!(expected_30_ids.len(), 30);

    let oracle_before_drift = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle before drift");
    let (st_d1, d1) = send(
        &server,
        &admin,
        Method::GET,
        &format!(
            "/verification/executions/{}/drift?requirement=score-ok",
            earliest_binding.1
        ),
        None,
    )
    .await;
    assert_eq!(st_d1, StatusCode::OK, "{d1}");
    let oracle_after_drift = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle after drift");
    assert!(
        oracle_after_drift - oracle_before_drift <= 2,
        "execution_drift must submit <= 2 Bifrost statements, got {}",
        oracle_after_drift - oracle_before_drift
    );
    assert_eq!(
        d1["history"].as_array().expect("d1 history").len(),
        0,
        "earliest binding execution must have 0 drift predecessors: {d1}"
    );

    // Measure Oracle read budget around the POPULATED 30-predecessor call too!
    let oracle_before_drift_pop = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle before populated drift");
    let (st_dn, dn) = send(
        &server,
        &admin,
        Method::GET,
        &format!(
            "/verification/executions/{}/drift?requirement=score-ok&result_id={}",
            latest_binding.1, latest_binding.2
        ),
        None,
    )
    .await;
    assert_eq!(st_dn, StatusCode::OK, "{dn}");
    let oracle_after_drift_pop = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle after populated drift");
    assert!(
        oracle_after_drift_pop - oracle_before_drift_pop <= 2,
        "populated 30-predecessor execution_drift must submit <= 2 Bifrost statements, got {}",
        oracle_after_drift_pop - oracle_before_drift_pop
    );
    let actual_30_ids: Vec<String> = dn["history"]
        .as_array()
        .expect("dn history")
        .iter()
        .map(|pt| pt["execution_id"].as_str().expect("pt exec id").to_owned())
        .collect();
    assert_eq!(
        actual_30_ids, expected_30_ids,
        "drift history must return 30 exact strictly-preceding execution IDs across timestamp ties (excluding self): {dn}"
    );

    // 6. Summary (two reads) and disjunctive facets (one read per field).
    let oracle_before_sum = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle before summary");
    let (st_sum, sum) = send(
        &server,
        &admin,
        Method::POST,
        "/verification/summary",
        Some(json!({ "from": from, "to": to })),
    )
    .await;
    assert_eq!(st_sum, StatusCode::OK, "{sum}");
    let oracle_after_sum = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle after summary");
    assert_eq!(
        oracle_after_sum - oracle_before_sum,
        2,
        "verify_summary must submit exactly 2 Bifrost statements (timeline and ranked verifiers)"
    );
    assert!(sum["total_executions"].as_u64().unwrap_or(0) >= 50, "{sum}");
    assert!(!sum["buckets"].as_array().expect("buckets").is_empty());

    let oracle_before_val = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle before values");
    let (st_val, val) = send(
        &server,
        &admin,
        Method::POST,
        "/verification/values",
        Some(json!({
            "from": from,
            "to": to,
            "fields": ["verdict", "service_name", "verifier_card_uid"],
            "filters": { "verdicts": ["__null__"] }
        })),
    )
    .await;
    assert_eq!(st_val, StatusCode::OK, "{val}");
    let oracle_after_val = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle after values");
    assert_eq!(
        oracle_after_val - oracle_before_val,
        3,
        "verify_values for 3 fields must submit exactly 3 Bifrost statements (1 per facet)"
    );
    let facets = val["facets"].as_array().expect("facets");
    assert_eq!(facets.len(), 3);
    assert!(
        facets[0]["values"]
            .as_array()
            .expect("verdict vals")
            .iter()
            .any(|b| b["value"] == "__null__"),
        "expected __null__ bucket in {val}"
    );
    Box::pin(verify_facet_requests(capture, &server, &admin, &from, &to)).await;

    // 7. A pre-cancelled read submits nothing.
    let caller = resolve_caller_from_jwt(&server, &admin).await;
    let cancelled_token = CancellationToken::new();
    cancelled_token.cancel();
    let oracle_before_cancel = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle before cancel");
    let cancel_params: Vec<QueryParam> =
        serde_json::from_value(executed_params.clone()).expect("valid executed_params");
    let cancel_res = BoundedQuery::new(server.state().analytics().clone())
        .run_keyed(
            caller.clone(),
            executed_sql.to_owned(),
            cancel_params.clone(),
            10,
            Some(10),
            &cancelled_token,
        )
        .await;
    assert!(
        cancel_res.is_err(),
        "pre-cancelled token must abort before submission"
    );
    let oracle_after_cancel = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle after cancel");
    assert_eq!(
        oracle_before_cancel, oracle_after_cancel,
        "pre-cancelled BoundedQuery must submit 0 Oracle reads"
    );

    // 7b. Cancelling mid-stream settles with nothing left running.
    let inflight_token = CancellationToken::new();
    let stall = server
        .state()
        .bifrost
        .query_stream_fault()
        .stall_next_after_schema();
    let mut inflight_caller = caller;
    inflight_caller.request_id = RequestId::now_v7();
    let bq = BoundedQuery::new(server.state().analytics().clone());
    let sql_inflight = executed_sql.to_owned();
    let tok_clone = inflight_token.clone();
    let inflight_task = tokio::spawn(async move {
        bq.run_keyed(
            inflight_caller,
            sql_inflight,
            cancel_params,
            50,
            Some(50),
            &tok_clone,
        )
        .await
    });
    stall.wait_entered().await;
    inflight_token.cancel();
    let inflight_outcome = inflight_task.await.expect("inflight task join");
    assert!(
        inflight_outcome.is_err(),
        "in-flight cancelled BoundedQuery must return Err without partial rows"
    );

    let (st_run, running) = send(&server, &admin, Method::GET, "/query/running", None).await;
    assert_eq!(st_run, StatusCode::OK, "{running}");
    assert_eq!(
        running["queries"].as_array().expect("queries").len(),
        0,
        "no leaked running queries in Oracle after pre-submission + in-flight cancellation: {running}"
    );

    // 8. Pinned `result_id` mismatch refuses with 404, while retained judgment survives
    // Verifier Card deletion.
    let (st_pin, pin_err) = send(
        &server,
        &admin,
        Method::GET,
        &format!(
            "/verification/executions/{pub_exec_id}?result_id=00000000-0000-0000-0000-000000000000"
        ),
        None,
    )
    .await;
    assert_eq!(st_pin, StatusCode::NOT_FOUND, "{pin_err}");

    let (st_del, _) = send(
        &server,
        &admin,
        Method::DELETE,
        &format!("/cards/by-uid/Verifier/{direct_verifier_uid}"),
        None,
    )
    .await;
    assert!(
        st_del == StatusCode::OK || st_del == StatusCode::NO_CONTENT,
        "delete direct verifier card: {st_del}"
    );
    let (st_ret, ret) = send(
        &server,
        &admin,
        Method::GET,
        &format!("/verification/executions/{last_direct_id}?result_id={last_result_id}"),
        None,
    )
    .await;
    assert_eq!(
        st_ret,
        StatusCode::OK,
        "retained judgment must survive verifier deletion: {ret}"
    );
    assert_eq!(ret["result_id"], json!(last_result_id));
    assert!(ret["result"]["outcome"]["verdict"].is_string());

    // 9. Publication UTF-8 text preview succeeds for UTF-8 (one metadata read),
    // rejects binary with 400, and rejects a `cards:read`-only caller with 403.
    let oracle_before_pub = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle before pub text");
    let (st_txt, txt) = send(
        &server,
        &admin,
        Method::GET,
        &format!("/verification/executions/{pub_exec_id}/publications/draft/report/text?attempt=1"),
        None,
    )
    .await;
    assert_eq!(st_txt, StatusCode::OK, "{txt}");
    assert_eq!(txt["text"], json!("hello utf8 preview"));
    let oracle_after_pub = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle after pub text");
    assert_eq!(
        oracle_after_pub - oracle_before_pub,
        1,
        "publication_text must perform at most 1 Bifrost metadata lookup before reading storage bytes"
    );

    let (st_bin, _) = send(
        &server,
        &admin,
        Method::GET,
        &format!("/verification/executions/{pub_exec_id}/publications/draft/bin/text?attempt=1"),
        None,
    )
    .await;
    assert_eq!(st_bin, StatusCode::BAD_REQUEST);

    server
        .seed_role("cards_only_vs", &[Permission::card_read()])
        .await
        .expect("seed role");
    let cards_only = jwt_for(&server, "vs-cards-only", &["cards_only_vs"]).await;
    let (st_forb, _) = send(
        &server,
        &cards_only,
        Method::GET,
        &format!("/verification/executions/{pub_exec_id}/publications/draft/report/text?attempt=1"),
        None,
    )
    .await;
    assert_eq!(st_forb, StatusCode::FORBIDDEN);
}

/// Facet requests deduplicate fields, page by exact keyset, and refuse an
/// unusable limit or cursor before any Oracle submission.
///
/// # Panics
/// Panics when a facet page, its continuation, or a refusal diverges.
async fn verify_facet_requests(
    capture: &StatementCapture,
    server: &WyrdTestServer,
    jwt: &str,
    from: &str,
    to: &str,
) {
    let values = async |extra: Value| {
        let mut body = json!({ "from": from, "to": to });
        body.as_object_mut()
            .expect("request object")
            .extend(extra.as_object().expect("extra fields").clone());
        counted(
            capture,
            server,
            jwt,
            Method::POST,
            "/verification/values",
            Some(body),
        )
        .await
    };

    let (status, repeated, submissions) =
        values(json!({ "fields": ["verdict", "service_name", "verdict", "service_name"] })).await;
    assert_eq!(status, StatusCode::OK, "{repeated}");
    let fields: Vec<&str> = repeated["facets"]
        .as_array()
        .expect("facets")
        .iter()
        .map(|facet| facet["field"].as_str().expect("facet field"))
        .collect();
    assert_eq!(fields, ["verdict", "service_name"]);
    assert_eq!(submissions, 2, "one statement per distinct field");

    // The verdict's three values, null included, paged one at a time.
    let (status, whole, _) = values(json!({ "fields": ["verdict"], "limit": 100 })).await;
    assert_eq!(status, StatusCode::OK, "{whole}");
    let whole = whole["facets"][0]["values"]
        .as_array()
        .expect("verdict values")
        .clone();
    assert_eq!(whole.len(), 3, "passed, failed and unfinished: {whole:?}");
    let mut paged = Vec::new();
    let mut cursors = json!({});
    let mut first_cursor = Value::Null;
    for _ in 0..whole.len() {
        let (status, page, submissions) =
            values(json!({ "fields": ["verdict"], "limit": 1, "cursors": cursors })).await;
        assert_eq!((status, submissions), (StatusCode::OK, 1), "{page}");
        let facet = &page["facets"][0];
        paged.extend(facet["values"].as_array().expect("one value").clone());
        cursors = json!({ "verdict": facet["next_cursor"] });
        if first_cursor.is_null() {
            first_cursor = facet["next_cursor"].clone();
        }
        if facet["next_cursor"].is_null() {
            break;
        }
    }
    assert!(first_cursor.is_string(), "the first page continues");
    assert!(cursors["verdict"].is_null(), "the last page ends");
    assert_eq!(paged, whole, "one-value pages rebuild the whole facet");

    for (case, request) in [
        (
            "a cursor for a field not requested",
            json!({ "fields": ["service_name"], "limit": 1, "cursors": { "verdict": first_cursor } }),
        ),
        (
            "a cursor issued for another page size",
            json!({ "fields": ["verdict"], "limit": 2, "cursors": { "verdict": first_cursor } }),
        ),
        (
            "a limit of zero",
            json!({ "fields": ["verdict"], "limit": 0 }),
        ),
        (
            "a limit past the maximum",
            json!({ "fields": ["verdict"], "limit": 101 }),
        ),
    ] {
        let (status, refused, submissions) = values(request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: {refused}");
        assert_eq!(
            refused["code"],
            json!("WYRD_SPEC_400_VALIDATION"),
            "{case}: {refused}"
        );
        assert_eq!(submissions, 0, "{case} reaches no Oracle");
    }
}

/// Group pages return exactly the members a group recorded, in ordinal order,
/// each for one submission: a pinned result ignores a newer one, a recorded
/// absence survives a later completion, an unavailable result keeps its
/// identity, repeated members keep both ordinals, and pages at or past the end
/// are empty but still report the total.
///
/// # Panics
/// Panics when a page, a total, a refusal, or a submission count diverges.
async fn verify_group_snapshot_members(
    capture: &StatementCapture,
    recorded: Recorded<'_>,
    admin: &str,
    now: DateTime<Utc>,
    seeded: &[(DateTime<Utc>, ExecutionId, VerificationResultId)],
) {
    let server = recorded.server;
    let direct = BTreeMap::new();
    let pinned = SourceRef {
        execution_id: ExecutionId::new_v7(),
        result_id: Some(VerificationResultId::new_v7()),
    };
    let unfinished = SourceRef {
        execution_id: ExecutionId::new_v7(),
        result_id: None,
    };
    let unavailable = SourceRef {
        execution_id: ExecutionId::new_v7(),
        result_id: Some(VerificationResultId::new_v7()),
    };
    let before_cutoff = now - Duration::seconds(20);
    recorded.input(
        pinned.execution_id,
        before_cutoff,
        InputRecord::Direct(&direct),
    );
    recorded.result(
        pinned.execution_id,
        pinned.result_id.expect("pinned result"),
        before_cutoff,
        VerificationVerdict::Passed,
    );

    // 51 members. The 33 seeded executions repeat from ordinal 36 on, so one
    // page holds the same execution and result twice.
    let mut members = vec![pinned, unfinished, unavailable];
    members.extend(
        seeded
            .iter()
            .cycle()
            .take(48)
            .map(|&(_, execution_id, result_id)| SourceRef {
                execution_id,
                result_id: Some(result_id),
            }),
    );
    assert_eq!(members[3], members[36], "the fixture repeats a member");
    let slot = |executions: Vec<SourceRef>| SlotSelection {
        reference: serde_json::from_value::<SourceText>(json!("inputs.turns"))
            .expect("source text"),
        executions,
    };
    let group = ExecutionId::new_v7();
    recorded.input(
        group,
        now,
        InputRecord::Group(&GroupSelector {
            range: SelectionRange {
                start: now - Duration::hours(1),
                end: now,
            },
            slots: BTreeMap::from([
                (
                    SlotName::new("turns").expect("slot name"),
                    slot(members.clone()),
                ),
                (SlotName::new("empty").expect("slot name"), slot(Vec::new())),
            ]),
        }),
    );

    // After the cutoff the unfinished member completes, and the pinned member
    // is judged again with the opposite verdict. Neither may change the page.
    let after_cutoff = now + Duration::seconds(5);
    recorded.input(
        unfinished.execution_id,
        after_cutoff,
        InputRecord::Direct(&direct),
    );
    recorded.result(
        unfinished.execution_id,
        VerificationResultId::new_v7(),
        after_cutoff,
        VerificationVerdict::Passed,
    );
    recorded.result(
        pinned.execution_id,
        VerificationResultId::new_v7(),
        after_cutoff,
        VerificationVerdict::Failed,
    );
    server.flush_bifrost().await.expect("flush drift and group");

    let read = async |execution_id: ExecutionId, query: &str| {
        counted(
            capture,
            server,
            admin,
            Method::GET,
            &format!("/verification/executions/{execution_id}/group-members?{query}"),
            None,
        )
        .await
    };

    let mut returned = Vec::new();
    for (offset, count) in [(0, 50), (50, 1), (51, 0), (500, 0)] {
        let (status, page, submissions) =
            read(group, &format!("slot=turns&offset={offset}&limit=50")).await;
        assert_eq!(status, StatusCode::OK, "offset {offset}: {page}");
        assert_eq!(submissions, 1, "offset {offset} submits one statement");
        assert_eq!(page["total"], json!(51), "offset {offset}: {page}");
        assert_eq!(page["offset"], json!(offset), "{page}");
        let items = page["items"].as_array().expect("member items");
        assert_eq!(items.len(), count, "offset {offset}: {page}");
        returned.extend(items.clone());
    }
    for (ordinal, (item, member)) in returned.iter().zip(&members).enumerate() {
        // An absent key and a recorded null are different answers.
        for field in ["result_id", "status", "verdict"] {
            assert!(
                item.as_object().expect("member").contains_key(field),
                "{field} is always present: {item}"
            );
        }
        let judged = ordinal != 1 && ordinal != 2;
        assert_eq!(
            (
                &item["ordinal"],
                &item["execution_id"],
                &item["result_id"],
                &item["status"],
                &item["verdict"]
            ),
            (
                &json!(ordinal),
                &json!(member.execution_id.to_string()),
                &json!(member.result_id.map(|id| id.to_string())),
                &json!(judged.then_some("completed")),
                &json!(judged.then_some("passed")),
            ),
            "member {ordinal}"
        );
    }

    let (status, empty, submissions) = read(group, "slot=empty&offset=0&limit=50").await;
    assert_eq!((status, submissions), (StatusCode::OK, 1), "{empty}");
    assert_eq!((&empty["total"], &empty["items"]), (&json!(0), &json!([])));

    let direct_execution = seeded[0].1;
    for (case, execution_id, query) in [
        ("a slot the group never recorded", group, "slot=missing"),
        (
            "an execution of another origin",
            direct_execution,
            "slot=turns",
        ),
    ] {
        let (status, refused, submissions) = read(execution_id, query).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{case}: {refused}");
        assert_eq!(submissions, 1, "{case} submits one statement");
    }
    let (status, refused, submissions) = read(group, "slot=turns&limit=51").await;
    assert_eq!(
        (status, submissions),
        (StatusCode::BAD_REQUEST, 0),
        "a limit past 50 is refused before Oracle: {refused}"
    );
}

/// One statement whose plan is judged.
struct PlanCase<'a> {
    /// Names the statement in a failure.
    label: &'static str,
    /// The exact SQL production submits.
    sql: String,
    /// Its positional binds.
    params: Vec<QueryParam>,
    /// What its plan must show.
    expected: Expected<'a>,
}

/// Every recorded-range Verify statement, exactly as production submits it,
/// bounds each table scan on its own input branch, joins results on the
/// checkpoint's selected `result_id`, and sorts only within its row limit; a
/// continuation and a filter keep all three. Reviews are joined only for a
/// predicate that names a review column, and a group page expands only its
/// requested ordinals.
///
/// Six live mutations of those statements prove the checks: each clean
/// statement passes, then its mutation fails for that one reason.
///
/// # Panics
/// Panics when a production plan breaks the contract, or a mutation passes or
/// fails for another reason.
#[tokio::test(flavor = "multi_thread")]
async fn verify_statements_bound_every_scan_and_sort() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let admin = jwt_for(&server, "vs-plans", &["admin"]).await;
    let fixture = VerificationFixture::provision(server.state(), server.data_tenant_id())
        .await
        .expect("fixture provisions");
    let (card, _) = fixture.service("verify-plan-svc").await.expect("service");
    let verifier = fixture
        .drift_verifier("verify-plan")
        .await
        .expect("verifier");
    let subject = CardPermissionScope::family(
        CardKind::Service,
        CardName::new("verify-plan-svc").expect("service name"),
    );
    let recorded = Recorded {
        server: &server,
        card: &card,
        subject: &subject,
        verifier: &verifier,
        binding: None,
    };

    // A queued execution with checkpoint events, then 60 judged ones, so the
    // plain and the filtered population both continue past 50 rows.
    fixture
        .submit(&verifier, &card, BTreeMap::new())
        .await
        .expect("queued execution");
    fixture
        .publish(
            server.state(),
            &[("draft", "report", Published::File(b"report".to_vec()))],
        )
        .await
        .expect("checkpointed execution");
    let now = Utc::now();
    let mut judged = Vec::new();
    for index in 0..60_i64 {
        let execution_id = ExecutionId::new_v7();
        let at = now - Duration::minutes(10) + Duration::seconds(index);
        recorded.input(execution_id, at, InputRecord::Direct(&BTreeMap::new()));
        recorded.result(
            execution_id,
            VerificationResultId::new_v7(),
            at,
            if index % 4 == 0 {
                VerificationVerdict::Failed
            } else {
                VerificationVerdict::Passed
            },
        );
        judged.push(execution_id);
    }
    server.flush_bifrost().await.expect("flush judgments");

    let caller = resolve_caller_from_jwt(&server, &admin).await;
    let tenant = caller.data_tenant_id.to_string();
    let (from, to) = (now - Duration::hours(1), now + Duration::minutes(5));
    let excluded = judged[0].to_string();
    let plain = VerifyFilter::default();
    let filtered = VerifyFilter {
        where_sql: Some(format!("execution_id <> '{excluded}'")),
        ..VerifyFilter::default()
    };

    let mut cases = Vec::new();
    for (grouped, labels, keys) in [
        (
            None,
            [
                ["list", "list continuation"],
                ["filtered list", "filtered list continuation"],
            ],
            NEWEST_FIRST,
        ),
        (
            Some(VerifyGroupBy::SubjectName),
            [
                ["grouped list", "grouped list continuation"],
                [
                    "filtered grouped list",
                    "filtered grouped list continuation",
                ],
            ],
            SUBJECT_THEN_NEWEST,
        ),
    ] {
        for (labels, filters, identity) in [
            (labels[0], &plain, None),
            (labels[1], &filtered, Some(excluded.as_str())),
        ] {
            let mut request = VerifySearchRequest {
                from,
                to,
                filters: filters.clone(),
                sort: None,
                direction: None,
                group_by: grouped,
                limit: Some(50),
                cursor: None,
                include_labels: false,
            };
            for (label, continued) in labels.into_iter().zip([false, true]) {
                if continued {
                    // The server's own cursor, never one built by the test.
                    let (status, page) = send(
                        &server,
                        &admin,
                        Method::POST,
                        "/verification/search",
                        Some(serde_json::to_value(&request).expect("request encodes")),
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{label}: {page}");
                    request.cursor = Some(
                        page["next_cursor"]
                            .as_str()
                            .unwrap_or_else(|| panic!("{label} needs a second page: {page}"))
                            .to_owned(),
                    );
                }
                let statement = build_verify_page_sql(&tenant, &request).expect("page statement");
                assert_eq!(statement.row_limit, 51, "{label} reads one lookahead row");
                assert_eq!(
                    continued,
                    statement.sql.len() > statement.executed_sql.len(),
                    "{label}: only a continuation adds a predicate"
                );
                cases.push(PlanCase {
                    label,
                    sql: statement.sql,
                    params: statement.params,
                    expected: Expected {
                        order: Some((keys, statement.row_limit)),
                        identity,
                    },
                });
            }
        }
    }

    // The facet position the server showed last on its first one-value page.
    let (status, facet) = send(
        &server,
        &admin,
        Method::POST,
        "/verification/values",
        Some(json!({ "from": from, "to": to, "fields": ["verdict"], "limit": 1 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{facet}");
    assert!(facet["facets"][0]["next_cursor"].is_string(), "{facet}");
    let shown = &facet["facets"][0]["values"][0];
    let position = VerifyFacetPosition {
        count: shown["count"].as_u64().expect("facet count"),
        value: shown["value"].as_str().map(ToOwned::to_owned),
    };
    for (labels, filters, identity) in [
        (
            [
                "summary timeline",
                "summary verifiers",
                "verdict facet",
                "verdict facet continuation",
            ],
            &plain,
            None,
        ),
        (
            [
                "filtered summary timeline",
                "filtered summary verifiers",
                "filtered verdict facet",
                "filtered verdict facet continuation",
            ],
            &filtered,
            Some(excluded.as_str()),
        ),
    ] {
        let facet =
            |after| build_facet_sql(from, to, filters, VerifyFacetField::Verdict, None, 1, after);
        let by_frequency = Some((MOST_FREQUENT, 2));
        for (label, statement, order) in [
            (
                labels[0],
                build_summary_timeline_sql(from, to, filters),
                None,
            ),
            (
                labels[1],
                build_summary_verifiers_sql(from, to, filters),
                Some((MOST_FAILED, 20)),
            ),
            (labels[2], facet(None), by_frequency),
            (labels[3], facet(Some(&position)), by_frequency),
        ] {
            let (sql, params) = statement.unwrap_or_else(|error| panic!("{label}: {error:?}"));
            cases.push(PlanCase {
                label,
                sql,
                params,
                expected: Expected { order, identity },
            });
        }
    }

    for case in &cases {
        let plan = explain(&server, &caller, &case.sql, &case.params).await;
        assert_eq!(
            violations(&plan, case.expected),
            Vec::<String>::new(),
            "{}\n{:#?}\n{:#?}",
            case.label,
            plan.logical,
            plan.physical
        );
    }
    Box::pin(verify_plan_mutations(&server, &caller, &cases)).await;
    Box::pin(verify_optional_plan_branches(
        &server, &caller, from, to, judged[0],
    ))
    .await;
    Box::pin(verify_review_plans(&server, &caller, from, to)).await;
}

/// Every pull request review statement restricts its one review scan to the
/// caller's selection, in both plan layers, and sorts only within its page.
///
/// # Panics
/// Panics when a scan loses a selected column or a sort is unbounded.
async fn verify_review_plans(
    server: &WyrdTestServer,
    caller: &Caller,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) {
    const MEMBER_ORDER: [&str; 4] = [
        "verifier_name ASC",
        "verifier_version ASC",
        "verifier_card_uid ASC",
        "execution_id ASC",
    ];
    let tenant = caller.data_tenant_id.to_string();
    let pull_request = ReviewedPullRequest {
        host: "github.com".to_owned(),
        repository_id: RepositoryId::new("4242").expect("repository ID"),
        number: 7,
    };
    let list = |scope| {
        build_reviews_sql(
            &tenant,
            &SearchPullRequestReviewsRequest {
                scope,
                limit: Some(50),
                cursor: None,
            },
        )
        .expect("review statement")
    };
    let members = |execution_id| {
        build_members_sql(
            &tenant,
            &PullRequestReviewMembersRequest {
                pull_request: pull_request.clone(),
                generation: "generation-1".to_owned(),
                limit: Some(50),
                cursor: None,
                execution_id,
            },
        )
        .expect("member statement")
    };
    let (first_page, located_page) = (members(None), members(Some(ExecutionId::new_v7())));
    let selected: &[&str] = &["repository_id", "pr_number"];
    for (label, statement, equals, ranged) in [
        (
            "list",
            list(ReviewScope::Window { from, to }),
            &[][..],
            true,
        ),
        (
            "history",
            list(ReviewScope::PullRequest {
                pull_request: pull_request.clone(),
            }),
            selected,
            false,
        ),
        (
            "members",
            first_page,
            &["repository_id", "pr_number", "generation"][..],
            false,
        ),
        (
            "located members",
            located_page,
            &["repository_id", "pr_number", "generation"][..],
            false,
        ),
    ] {
        let plan = explain(server, caller, &statement.sql, &statement.params).await;
        for (layer, root) in [("logical", &plan.logical), ("physical", &plan.physical)] {
            let paths = root.paths();
            let scans: Vec<_> = paths
                .iter()
                .filter(|path| path.last().is_some_and(|node| node.is_scan()))
                .collect();
            assert_eq!(scans.len(), 1, "{layer} {label}: {root:#?}");
            let restrictions = scan_restrictions(scans[0]);
            for column in equals {
                assert!(
                    compares(&restrictions, column, &["="]),
                    "{layer} {label} scans every {column}: {root:#?}"
                );
            }
            if ranged {
                for bound in [&[">=", ">"][..], &["<", "<="][..]] {
                    assert!(
                        compares(&restrictions, "observed_at", bound),
                        "{layer} {label} has no {bound:?} time bound: {root:#?}"
                    );
                }
            }
            let nodes = || paths.iter().filter_map(|path| path.last());
            // Numbering one review's members already orders them, so that page
            // only stops at its limit.
            let numbered = label == "located members";
            assert!(
                nodes().any(|node| {
                    ["Sort", "TopK"]
                        .iter()
                        .any(|name| node.operator.contains(name))
                        && if numbered {
                            orders_by(&node.attrs, &MEMBER_ORDER)
                        } else {
                            fetches(&node.attrs, 51)
                        }
                }) && nodes().any(|node| fetches(&node.attrs, 51)),
                "{layer} {label} is not ordered within its page: {root:#?}"
            );
        }
    }
}

/// One broken statement: the [`PlanCase`] label it starts from, the SQL edit,
/// and the only violation that edit may cause.
type PlanMutation = (&'static str, fn(&str) -> String, &'static str);

/// Break one production statement at a time and prove [`violations`] reports
/// that break, and only that break.
///
/// # Panics
/// Panics when a clean statement fails, a mutation leaves the SQL unchanged,
/// or a mutation passes or fails for another reason.
async fn verify_plan_mutations(server: &WyrdTestServer, caller: &Caller, cases: &[PlanCase<'_>]) {
    /// Replace the one occurrence of `from`.
    fn replaced(sql: &str, from: &str, to: &str) -> String {
        assert_eq!(sql.matches(from).count(), 1, "`{from}` in {sql}");
        sql.replace(from, to)
    }
    let mutations: [PlanMutation; 6] = [
        (
            "list",
            |sql| replaced(sql, "i.recorded_at >= $1::timestamptz AND ", ""),
            "execution_inputs scan has no lower recorded_at bound",
        ),
        (
            // The bind stays referenced so only the bound is lost.
            "list",
            |sql| {
                replaced(
                    sql,
                    "i.recorded_at < $2::timestamptz",
                    "$2::timestamptz IS NOT NULL",
                )
            },
            "execution_inputs scan has no upper recorded_at bound",
        ),
        (
            "list",
            |sql| {
                replaced(
                    sql,
                    "r.result_id = c.result_id",
                    "r.execution_id = c.execution_id",
                )
            },
            "checkpoint result_id is not joined",
        ),
        (
            // The fetch survives: a row limit without its order is no page.
            "list",
            |sql| {
                replaced(
                    sql,
                    " ORDER BY recorded_at DESC NULLS LAST, execution_id DESC",
                    "",
                )
            },
            "no ordering by",
        ),
        (
            "summary timeline",
            |sql| format!("{sql} ORDER BY at"),
            "unbounded SortExec",
        ),
        (
            // A bounded sibling scan of the same table carries the predicate,
            // and the driving scan no longer does.
            "filtered list",
            |sql| {
                let (head, rest) = sql
                    .split_once(" FROM executions WHERE ")
                    .expect("filtered selection");
                let (predicate, order) = rest.split_once(" ORDER BY ").expect("ordered page");
                format!(
                    "{head} FROM executions CROSS JOIN (\
                       SELECT count(*) AS others FROM bifrost.verification.execution_inputs \
                       WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz \
                         AND {predicate}\
                     ) sibling ORDER BY {order}"
                )
            },
            "execution_inputs scan has no identity predicate",
        ),
    ];
    for (label, mutate, reason) in mutations {
        let case = cases
            .iter()
            .find(|case| case.label == label)
            .expect("mutated case exists");
        let clean = explain(server, caller, &case.sql, &case.params).await;
        assert_eq!(violations(&clean, case.expected), Vec::<String>::new());
        let mutated = mutate(&case.sql);
        assert_ne!(mutated, case.sql, "{reason}: the mutation changes the SQL");
        let plan = explain(server, caller, &mutated, &case.params).await;
        let found = violations(&plan, case.expected);
        assert!(
            found
                .iter()
                .any(|v| v.starts_with("physical: ") && v.contains(reason))
                && found.iter().all(|v| v.contains(reason)),
            "the mutation must fail only with `{reason}`, got {found:?}\n{:#?}",
            plan.physical
        );
    }
}

/// Plans outside the shared population contract: reviews join only for a
/// repository selection or a predicate naming a review column, and a group page expands a constant range
/// of ordinals from one exact parent, first, final or past the end.
///
/// # Panics
/// Panics when a review join appears without need or is missing, or a group
/// page expands ordinals from a scan, recurses, or searches text.
async fn verify_optional_plan_branches(
    server: &WyrdTestServer,
    caller: &Caller,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    execution_id: ExecutionId,
) {
    const REVIEWS: &str = "github.pull_request_reviews";
    let tenant = caller.data_tenant_id.to_string();
    let predicate = |sql: &str| VerifyFilter {
        where_sql: Some(sql.to_owned()),
        ..VerifyFilter::default()
    };
    let repository = VerifyFilter {
        repositories: vec!["checkout".to_owned()],
        ..VerifyFilter::default()
    };
    for (label, filters, joined) in [
        ("review column", predicate("head = 'abc123'"), true),
        ("review word", predicate("status = 'head'"), false),
        ("repository", repository, true),
    ] {
        let request = VerifySearchRequest {
            from,
            to,
            filters,
            sort: None,
            direction: None,
            group_by: None,
            limit: Some(50),
            cursor: None,
            include_labels: false,
        };
        let statement = build_verify_page_sql(&tenant, &request).expect("page statement");
        let plan = explain(server, caller, &statement.sql, &statement.params).await;
        let scanned = plan.logical.paths().iter().any(|path| {
            path.last()
                .is_some_and(|node| node.is_scan() && node.attrs.contains(REVIEWS))
        });
        assert_eq!(
            (statement.sql.contains(REVIEWS), scanned),
            (joined, joined),
            "{label}: the page joins reviews only when it needs them"
        );
    }

    let slot = SlotName::new("turns").expect("slot name");
    for offset in [0, 50, 500] {
        let statement = VerifySql::group_members(execution_id, &slot, offset, 50, false)
            .expect("group statement");
        assert_eq!(
            statement.params[2..],
            [
                QueryParam::Int(i64::from(offset)),
                QueryParam::Int(i64::from(offset + 50))
            ],
            "only the requested ordinals are expanded"
        );
        for refused in ["WITH RECURSIVE", "strpos"] {
            assert!(!statement.sql.contains(refused), "{refused}");
        }
        let plan = explain(server, caller, &statement.sql, &statement.params).await;
        for (layer, root, unnest) in [
            ("logical", &plan.logical, "Unnest"),
            ("physical", &plan.physical, "UnnestExec"),
        ] {
            let paths = root.paths();
            let nodes = || paths.iter().filter_map(|path| path.last());
            assert!(
                !nodes().any(|node| node.operator.contains("Recursive")),
                "{layer} offset {offset}: {root:#?}"
            );
            let expansions: Vec<_> = nodes().filter(|node| node.operator == unnest).collect();
            assert_eq!(expansions.len(), 1, "{layer} offset {offset}: {root:#?}");
            assert!(
                expansions[0]
                    .paths()
                    .iter()
                    .all(|path| path.last().is_some_and(|node| !node.is_scan())),
                "{layer} offset {offset}: ordinals come from a constant range: {root:#?}"
            );
            assert!(
                nodes().any(|node| node.operator.contains("Sort")
                    && orders_by(&node.attrs, &["ordinal ASC"])),
                "{layer} offset {offset}: members are ordered by ordinal: {root:#?}"
            );
            let parent = paths.iter().any(|path| {
                path.last().is_some_and(|node| node.is_scan())
                    && scan_restrictions(path).contains(&execution_id.to_string())
            });
            assert!(
                parent,
                "{layer} offset {offset}: the parent is read by identity: {root:#?}"
            );
        }
    }
}
