//! What inspection and SQL each show of an execution, to whom, and when.

use arrow::array::RecordBatch;
use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use vala_sql::queries::olap_catalog::ExecutionGrant;
use wiremock::{Request as ModelRequest, ResponseTemplate};
use wyrd_client::bifrost::rows::{attribute_column, text};
use wyrd_client::environment::Environment;
use wyrd_client::{Bifrost, WyrdClient};
use wyrd_runtime::Permission;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_testing::principal::within_propagation;

use super::publication::EXECUTIONS;
use super::{HISTORY, Site, agent_turn, reviewed_release, successor};
use crate::pg_citation_index::{completion, tool_call, tool_results};
use crate::pg_verification_routes::{
    as_user, bind_at, bind_records, decisions, read_response, user,
};

/// Its row of `executions` and the kinds of `execution_history`: the summary,
/// input, progress and output, each a grant of its own.
const RECORDS: [&str; 4] = [
    "executions WHERE TRUE",
    "execution_history WHERE kind = 'input'",
    "execution_history WHERE kind = 'progress'",
    "execution_history WHERE kind = 'output'",
];
/// The names executions are not published under.
const RETIRED: [&str; 4] = [
    "execution_inputs",
    "execution_events",
    "execution_outputs",
    "results",
];
/// What every report says.
const REPORT: &str = "Looks good.";
/// The refusal of an execution that is unknown or hidden.
pub(super) const NOT_FOUND: &str = "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND";
/// The refusal of records that cannot be read as one history.
pub(super) const UNAVAILABLE: &str = "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE";
/// The refusal of a caller without a grant.
const DENIED: &str = "WYRD_PERMISSION_403_DENIED_RBAC";
/// The refusal of a source the reader holds no grant for.
const UNGRANTED: &str = "WYRD_VALA_403_QUERY_FORBIDDEN";
/// The refusal of a name no table has.
const NO_TABLE: &str = "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND";

/// The Agent writes its report, publishes the file, and reports.
fn publishing_turn(request: &ModelRequest) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    match tool_results(&body).len() {
        0 => tool_call(
            "fs.write",
            &json!({"path": "/work/report.md", "content": REPORT}),
        ),
        1 => tool_call(
            "publish",
            &json!({"name": "report", "path": "/work/report.md"}),
        ),
        _ => completion(json!({"role": "assistant", "content": "done"})),
    }
}

/// The path inspection serves `execution` at.
fn uri(execution: ExecutionId) -> String {
    format!("/v1/tenants/test-tenant-1/verification/executions/{execution}")
}

impl Site {
    /// Remove the settled queue row of `execution`, as retirement does.
    ///
    /// # Panics
    /// Panics when there is no such row.
    pub(super) async fn retire(&self, execution: ExecutionId) {
        let removed = sqlx::query("DELETE FROM wyrd.verification_queue WHERE execution_id = $1")
            .bind(execution.as_uuid())
            .execute(&self.pool)
            .await
            .expect("the queue row is removed");
        assert_eq!(removed.rows_affected(), 1);
    }

    /// The details of `execution` as `jwt` reads them.
    ///
    /// # Panics
    /// Panics when they are refused.
    pub(super) async fn detail(&self, jwt: &str, execution: ExecutionId) -> Value {
        let (status, details) = self.answer(jwt, execution).await;
        assert_eq!(status, StatusCode::OK, "{details}");
        details
    }

    /// What `jwt` is answered when it asks for the details of `execution`.
    pub(super) async fn answer(&self, jwt: &str, execution: ExecutionId) -> (StatusCode, Value) {
        let uri = format!("{}/details", uri(execution));
        self.send(jwt, (Method::GET, uri), &Value::Null).await
    }

    /// Check that status and details of `execution` both refuse `jwt` with
    /// `status` and `code`.
    ///
    /// # Panics
    /// Panics when either answers anything else.
    async fn hides(&self, jwt: &str, execution: ExecutionId, status: StatusCode, code: &str) {
        for path in [uri(execution), format!("{}/details", uri(execution))] {
            let (got, body) = self
                .send(jwt, (Method::GET, path.clone()), &Value::Null)
                .await;
            assert_eq!(
                (got, body["code"].as_str()),
                (status, Some(code)),
                "{path}: {body}"
            );
        }
    }

    /// The answer to `sql` as `jwt` reads it.
    ///
    /// # Errors
    /// Returns the code the statement is refused or fails with.
    ///
    /// # Panics
    /// Panics when the client cannot be built.
    pub(super) async fn sql(
        &self,
        jwt: &str,
        sql: String,
    ) -> Result<Vec<RecordBatch>, &'static str> {
        let client = WyrdClient::from_environment(Environment::from([
            ("WYRD_SERVER_URL", self.server.base_url().expect("a URL")),
            ("WYRD_ACCESS_TOKEN", jwt),
        ]))
        .expect("a client");
        let request = BifrostQueryRequest {
            sql,
            params: Vec::new(),
            deadline_ms: Some(30_000),
            profile: false,
            row_limit: None,
        };
        let mut stream = Bifrost::query_only(&client)
            .query(&request)
            .await
            .map_err(|error| WyrdError::from(error).code())?;
        let mut batches = Vec::new();
        while let Some(batch) = stream
            .next_batch()
            .await
            .map_err(|error| WyrdError::from(error).code())?
        {
            batches.push(batch);
        }
        Ok(batches)
    }

    /// Check that `reader`'s own SQL names the one result `served` reports for
    /// `execution`, with one input, one progress and one output, and that the
    /// progress ended in that result with no input left to wait for, so no
    /// other revision stored under it is shown in its place. `denied`, who may
    /// query but not read executions, is shown no row and refused its status
    /// and details.
    ///
    /// # Panics
    /// Panics when SQL and status disagree, another revision is shown, or
    /// `denied` learns anything of the execution.
    pub(super) async fn read_alike(
        &self,
        [reader, denied]: [&str; 2],
        execution: ExecutionId,
        served: &Value,
    ) {
        let sql = format!(
            "SELECT CAST(e.execution_id AS VARCHAR) AS execution, \
             CAST(e.result_id AS VARCHAR) AS result, CAST(h.result_id AS VARCHAR) AS output, \
             CAST(e.verdict AS VARCHAR) AS verdict \
             FROM {EXECUTIONS} e JOIN {HISTORY} h ON h.execution_id = e.execution_id \
             WHERE e.execution_id = '{execution}' AND h.kind = 'output'"
        );
        let batches = self.sql(reader, sql).await;
        let batches = batches.unwrap_or_else(|code| panic!("{execution}: {code}"));
        let rows: Vec<_> = batches
            .iter()
            .flat_map(|batch| {
                (0..batch.num_rows()).map(|row| {
                    ["execution", "result", "output", "verdict"]
                        .map(|column| text(batch, column, row).expect("a text column"))
                })
            })
            .collect();
        let result = &served["result_id"];
        let told = [
            &served["execution_id"],
            result,
            result,
            &served["result"]["outcome"]["verdict"],
        ]
        .map(|told| Some(told.as_str().expect("a decided execution").to_owned()));
        assert_eq!(rows, [told], "{execution}");
        let sql = format!(
            "SELECT progress FROM {HISTORY} \
             WHERE execution_id = '{execution}' AND kind = 'progress'"
        );
        let batches = self.sql(reader, sql).await;
        let batches = batches.unwrap_or_else(|code| panic!("{execution}: {code}"));
        let progress: Vec<_> = batches
            .iter()
            .flat_map(|batch| {
                (0..batch.num_rows()).map(|row| {
                    let shown = attribute_column(batch, "progress", row).expect("its progress");
                    [&shown["terminal"]["result_id"], &shown["waiting"]].map(Value::clone)
                })
            })
            .collect();
        assert_eq!(progress, [[result.clone(), json!([])]], "{execution}");
        assert_eq!(self.shown(reader, execution).await, [1; 4], "{execution}");
        assert_eq!(self.shown(denied, execution).await, [0; 4], "{execution}");
        self.hides(denied, execution, StatusCode::FORBIDDEN, DENIED)
            .await;
    }

    /// How many rows of `execution` `jwt` reads from the verification table
    /// and under the predicate `records` names.
    ///
    /// # Errors
    /// Returns the code the read is refused or fails with.
    ///
    /// # Panics
    /// Panics when the client cannot be built.
    async fn counted(
        &self,
        jwt: &str,
        records: &str,
        execution: ExecutionId,
    ) -> Result<usize, &'static str> {
        let sql = format!(
            "SELECT * FROM bifrost.verification.{records} AND execution_id = '{execution}'"
        );
        let batches = self.sql(jwt, sql).await?;
        Ok(batches.iter().map(RecordBatch::num_rows).sum())
    }

    /// The rows of `execution` in each of [`RECORDS`], as `jwt` reads them
    /// once everything accepted is readable.
    ///
    /// # Panics
    /// Panics when a source refuses.
    async fn shown(&self, jwt: &str, execution: ExecutionId) -> [usize; 4] {
        self.server.flush_bifrost().await.expect("Scribe flushes");
        let mut rows = [0; 4];
        for (rows, records) in rows.iter_mut().zip(RECORDS) {
            *rows = self
                .counted(jwt, records, execution)
                .await
                .unwrap_or_else(|error| panic!("{records}: {error}"));
        }
        rows
    }

    /// The first page of what `execution` invoked and of what it published, as
    /// `jwt` reads them.
    ///
    /// # Panics
    /// Panics when either is refused or empty.
    async fn pages(&self, jwt: &str, execution: ExecutionId) -> [Value; 2] {
        let mut pages = [Value::Null, Value::Null];
        for (page, listed) in pages.iter_mut().zip(["invocations", "publications"]) {
            let request = (Method::GET, format!("{}/{listed}", uri(execution)));
            let (status, body) = self.send(jwt, request, &Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{listed}: {body}");
            let items = body["items"].as_array();
            assert!(items.is_some_and(|items| !items.is_empty()), "{body}");
            *page = body;
        }
        pages
    }

    /// The report `execution` published, as `jwt` downloads it.
    ///
    /// # Panics
    /// Panics when the body cannot be read.
    async fn report(&self, jwt: &str, execution: ExecutionId) -> (StatusCode, Vec<u8>) {
        let uri = format!(
            "{}/publications/review/report/content?attempt=1",
            uri(execution)
        );
        let response = read_response(&self.server, jwt, &uri).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await;
        (status, bytes.expect("the body reads").to_vec())
    }
}

/// Inspection follows the queue while lifecycle versions are kept from
/// storage, and SQL shows only what is stored of them: nothing before the
/// admission is, although its history already is, then the summary and input,
/// and progress and output only once the end is. A reader granted outputs
/// alone counts them without naming their kind, gains nothing by naming
/// another, and is refused the summary, alone or joined. Nothing answers to
/// a table executions were once split into. A reader cannot decide the
/// approval. Once the queue row is retired, the same detail, invocations and
/// publications are served from what was published.
///
/// A published report is the exact File its execution stored. With that
/// object gone it is refused, although another execution's report holds the
/// same bytes and is still served.
///
/// # Panics
/// Panics when either view leads or lags what it follows, a grant reads more
/// than its records, detail changes at retirement, or another File is served.
#[tokio::test(flavor = "multi_thread")]
async fn inspection_follows_the_queue_and_sql_the_publication() {
    let site = Site::start(publishing_turn).await;
    let mut spec = reviewed_release();
    spec["steps"].as_array_mut().expect("steps").truncate(2);
    spec["steps"][0]["action"]["agent"]["tool_names"] = json!(["fs.write", "publish"]);
    let seed = site.server.verification_fixture().await.expect("a fixture");
    let verifier = seed.verifier("visible-review", &spec).await;
    let verifier = verifier.expect("the Verifier registers");

    let tenant = site.server.data_tenant_id();
    for (role, permission) in [
        ("visible_executions", Permission::executions_read_any()),
        ("visible_sql", Permission::bifrost_query_read()),
    ] {
        let seeded = site.server.seed_role(role, &[permission]).await;
        seeded.expect("the role seeds");
    }
    let every = ["visible_executions", "visible_sql"];
    let (_, reader) = user(&site.server, "visible-reader", &every).await;
    let (id, narrow) = user(&site.server, "visible-outputs", &["visible_executions"]).await;
    let granted = as_user(id, &narrow);
    bind_records(&site.server, &granted, ExecutionGrant::Output).await;

    let worker = site.worker();
    worker.fault.withhold_after(EXECUTIONS, 0);
    let execution = site.submit_to(&verifier).await;
    site.parked(execution, 0).await;
    site.cleared(execution).await;
    let (_, waiting) = site.inspect(execution).await;
    assert_eq!(waiting["status"], "waiting", "{waiting}");
    assert_eq!(waiting["approvals"][0]["status"], "pending", "{waiting}");
    assert_eq!(site.shown(&reader, execution).await, [0; 4]);
    assert!(site.restore(&worker.fault, 0).await > 0);
    assert_eq!(site.shown(&reader, execution).await, [1, 1, 0, 0]);

    let approval = waiting["approvals"][0]["approval_id"].as_str();
    let decide = format!(
        "{}/approvals/{}",
        uri(execution),
        approval.expect("an approval")
    );
    let decision = json!({"decision": "approved"});
    let (status, refused) = site.send(&reader, (Method::POST, decide), &decision).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");

    worker.fault.withhold_after(EXECUTIONS, 0);
    site.approve(execution).await;
    let done = site.until(execution, |row| row.status == "completed").await;
    site.cleared(execution).await;
    let (_, live) = site.inspect(execution).await;
    assert_eq!(live["status"], "completed", "{live}");
    assert_eq!(live["result"]["outcome"]["verdict"], "passed", "{live}");
    let detail = site.detail(&reader, execution).await;
    assert_eq!(site.shown(&reader, execution).await, [1, 1, 0, 0]);
    assert!(site.restore(&worker.fault, 0).await > 0);
    let [summary, input, progress, output] = site.shown(&reader, execution).await;
    assert_eq!([summary, input, output], [1, 1, 1]);
    assert!(progress > 0, "progress is shown once the end is");

    for (records, rows) in [
        ("execution_history WHERE TRUE", 1),
        (RECORDS[1], 0),
        (RECORDS[2], 0),
        (RECORDS[3], 1),
    ] {
        let read = site.counted(&narrow, records, execution).await;
        assert_eq!(read, Ok(rows), "{records}");
    }
    for ungranted in [
        RECORDS[0],
        "execution_history h JOIN bifrost.verification.executions e USING (execution_id) \
         WHERE TRUE",
    ] {
        let read = site.counted(&narrow, ungranted, execution).await;
        assert_eq!(read, Err(UNGRANTED), "{ungranted}");
    }
    for name in RETIRED {
        let read = site
            .counted(&reader, &format!("{name} WHERE TRUE"), execution)
            .await;
        assert_eq!(read, Err(NO_TABLE), "{name}");
    }
    let whole = "SELECT * FROM bifrost.verification.execution_history";
    let kinds = |batches: Vec<RecordBatch>| -> Vec<Option<String>> {
        let rows = |batch: RecordBatch| {
            (0..batch.num_rows())
                .map(|row| text(&batch, "kind", row).expect("a text column"))
                .collect::<Vec<_>>()
        };
        batches.into_iter().flat_map(rows).collect()
    };
    let everything = site.sql(&reader, whole.to_owned()).await;
    let everything = kinds(everything.expect("the history is read"));
    assert_eq!(everything.len(), input + progress + output);
    let outputs = site.sql(&narrow, whole.to_owned()).await;
    let outputs = kinds(outputs.expect("the history is read"));
    assert_eq!(outputs, [Some("output".to_owned())], "with no predicate");

    let other = site.submit_to(&verifier).await;
    site.parked(other, 0).await;
    let twin = site.row(other).await.selected();
    let mut stored = Vec::new();
    for (execution, pointer) in [(execution, done.selected()), (other, twin)] {
        let state = site.folded(execution, pointer).await.state;
        let [published] = &state.publications[..] else {
            panic!("one publication: {:?}", state.publications);
        };
        stored.push(published.objects[0].clone());
    }
    assert_eq!(stored[0].sha256, stored[1].sha256, "the same bytes");
    assert_ne!(stored[0].storage_path, stored[1].storage_path);

    let pages = site.pages(&reader, execution).await;
    site.retire(execution).await;
    assert_eq!(site.pages(&reader, execution).await, pages);
    assert_eq!(site.inspect(execution).await.1, live);
    assert_eq!(site.detail(&reader, execution).await, detail);
    let served = (StatusCode::OK, REPORT.as_bytes().to_vec());
    for execution in [execution, other] {
        assert_eq!(site.report(&reader, execution).await, served);
    }
    let object = wyrd_storage::tenant_path::validate_evidence(&stored[0].storage_path, tenant)
        .expect("a File path");
    site.server
        .state()
        .storage
        .delete_object(&object)
        .await
        .expect("the object is removed");
    let (status, body) = site.report(&reader, execution).await;
    assert!(!status.is_success(), "another File is served: {body:?}");
    assert_eq!(site.report(&reader, other).await, served);
    worker.stop().await;
    site.server.shutdown().await.expect("the server stops");
}

/// An execution is served only from one consistent history and only to
/// readers of its own parent, with its queue row or without it.
///
/// A sibling revision changes nothing. Before an end is published, a queue row
/// selecting a revision that is missing or holds no result is unavailable
/// rather than guessed at, and so are two different published ends. An unknown execution, one of another parent and one of
/// another tenant are the same not found. A grant on the parent still reads
/// both after the parent Card is deleted, until it is revoked.
///
/// # Panics
/// Panics when a contradiction is served, a hidden execution is disclosed, or
/// a grant is lost with the Card or outlives its revocation.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_proven_history_is_served_to_its_parents_readers() {
    let site = Site::start(agent_turn).await;
    let worker = site.worker();
    // The first execution's end stays unpublished until its row is checked.
    worker.fault.withhold_after(EXECUTIONS, 0);
    let hidden = StatusCode::SERVICE_UNAVAILABLE;
    let mut executions = Vec::new();
    for _ in 0..3 {
        let execution = site.submit_to(&site.assertion).await;
        let row = site.until(execution, |row| row.status == "completed").await;
        site.cleared(execution).await;
        let detail = site.detail(&site.editor, execution).await;
        let history = site.history(execution).await;
        let frames = history.frames(row.accepted_revision).await;
        let frames = frames.expect("the history reads");
        let input = frames.last().expect("an input").header.pointer;
        let sibling = successor(&site.folded(execution, input).await.chain);
        site.store(&sibling.frames().collect::<Vec<_>>()).await;
        assert_eq!(site.detail(&site.editor, execution).await, detail);
        if executions.is_empty() {
            let selected = row.selected();
            let mut missing = selected;
            missing.revision += 1;
            for pointer in [sibling.pointer(), missing] {
                site.repoint(execution, pointer).await;
                site.hides(&site.editor, execution, hidden, UNAVAILABLE)
                    .await;
            }
            site.repoint(execution, selected).await;
            assert!(site.restore(&worker.fault, 0).await > 0);
        }
        executions.push((execution, detail));
    }
    let [(live, _), (retired, _), (torn, _)] = &executions[..] else {
        panic!("three executions");
    };
    let (live, retired, torn) = (*live, *retired, *torn);

    site.change(
        torn,
        "status = 'cancelled', result_id = NULL, publication_pending = true, \
         error = '{\"code\": \"cancelled\", \"message\": \"a second end\"}'",
    )
    .await;
    site.cleared(torn).await;
    worker.stop().await;
    site.server.flush_bifrost().await.expect("Scribe flushes");
    site.retire(torn).await;
    site.hides(&site.editor, torn, hidden, UNAVAILABLE).await;
    site.retire(retired).await;

    for (role, permission) in [
        ("proven_executions", Permission::executions_read_any()),
        ("proven_run", Permission::verifier_run_any()),
    ] {
        let seeded = site.server.seed_role(role, &[permission]).await;
        seeded.expect("the role seeds");
    }
    let (exact_id, exact) = user(&site.server, "proven-exact", &[]).await;
    let (elsewhere_id, elsewhere) = user(&site.server, "proven-elsewhere", &[]).await;
    let (_, runner) = user(&site.server, "proven-runner", &["proven_run"]).await;
    let granted = as_user(exact_id, &exact);
    let role = "proven_executions";
    bind_at(&site.server, &granted, role, &site.service).await;
    let other = as_user(elsewhere_id, &elsewhere);
    bind_at(&site.server, &other, role, &site.assertion).await;
    let tenant = site.server.seed_tenant("proven-other").await;
    let foreign = site
        .server
        .bootstrap_service_in_tenant(tenant.expect("a tenant"), "proven-admin", &["admin"])
        .await
        .expect("the foreign admin registers");
    let foreign = site
        .server
        .exchange_api_key(foreign.api_key().expect("an API key"))
        .await
        .expect("the key exchanges");

    let not_found = StatusCode::NOT_FOUND;
    let unknown = ExecutionId::new_v7();
    site.hides(&site.editor, unknown, not_found, NOT_FOUND)
        .await;
    for (execution, detail) in &executions[..2] {
        assert_eq!(&site.detail(&exact, *execution).await, detail);
        site.hides(&elsewhere, *execution, not_found, NOT_FOUND)
            .await;
        site.hides(&runner, *execution, StatusCode::FORBIDDEN, DENIED)
            .await;
        for path in ["", "/details"] {
            let uri = format!("{}{path}", uri(*execution));
            let uri = uri.replacen("/test-tenant-1/", "/proven-other/", 1);
            let request = (Method::GET, uri);
            let (status, body) = site.send(&foreign, request, &Value::Null).await;
            assert_eq!(
                (status, body["code"].as_str()),
                (not_found, Some(NOT_FOUND)),
                "{body}"
            );
        }
    }
    let read = "verification.execution.details.read";
    let denied = ("executions:read".to_owned(), "denied".to_owned());
    assert_eq!(
        decisions(&site.server, read, elsewhere_id).await,
        [denied.clone(), denied],
        "each hidden read is audited"
    );

    let (_, admin) = user(&site.server, "proven-deleter", &["admin"]).await;
    let card = format!(
        "/v1/tenants/test-tenant-1/cards/by-uid/Service/{}",
        site.service
    );
    let (status, body) = site
        .send(&admin, (Method::DELETE, card), &Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (execution, detail) in &executions[..2] {
        assert_eq!(&site.detail(&exact, *execution).await, detail);
    }
    site.server
        .revoke_role(&granted, role)
        .await
        .expect("the role is revoked");
    for execution in [live, retired] {
        let refused = within_propagation(&StatusCode::FORBIDDEN, || async {
            let request = (Method::GET, uri(execution));
            site.send(&exact, request, &Value::Null).await.0
        });
        assert_eq!(refused.await, StatusCode::FORBIDDEN);
        site.hides(&exact, execution, StatusCode::FORBIDDEN, DENIED)
            .await;
    }
    site.server.shutdown().await.expect("the server stops");
}
