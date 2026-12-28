//! Shared GitHub pull-request deployment fixture for `server_registry` and
//! `server_verification` journeys (`pg_github_pull_requests`,
//! `pg_github_pull_request_extraction`, `pg_github_delivery`, `pg_approvals`,
//! `pg_deferred_evidence`).

use std::time::Duration as StdDuration;

use arrow::array::{Array as _, StringArray};
use arrow::datatypes::DataType;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use chrono::Duration;
use serde_json::{Value, json};
use uuid::Uuid;
use wyrd_client::Bifrost;
use wyrd_loader::{build_declaration_input, load};
use wyrd_server_verification::RuntimeLimits;
use wyrd_spec::github_connection::GithubPullRequestReviewRequest;
use wyrd_spec::ids::RepositoryId;
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_sql::queries::verifier_executions::{ClaimedExecution, VerifierExecutionQueue};

use crate::github::{GithubAppMock, GithubBrowser, PullRequest};
use crate::server_journeys::client;
use crate::{Bootstrap, WyrdTestServer, WyrdTestServerBuilder};

/// The pull request review history table.
const REVIEWS: &str = "bifrost.github.pull_request_reviews";

/// The connected repository.
pub const REPOSITORY: u64 = 4242;
/// A repository the installation reaches that the tenant did not select.
pub const UNSELECTED: u64 = 4343;
/// The connected installation.
pub const INSTALLATION: u64 = 101;

/// The Repository binding the queued review Verifiers `a-review` and
/// `z-review` to pull requests.
pub const POLICY: &str = "apiVersion: wyrd/v1\nkind: Repository\nmetadata:\n  name: policy\n  version: 1.0.0\nspec:\n  repository_id: \"4242\"\n  verified_by:\n    - verifier: ./a-review.yaml\n      runs_on: {kind: pull_request}\n    - verifier: ./z-review.yaml\n      runs_on: {kind: pull_request}\n";

/// An exact queued Verifier named `name`.
#[must_use]
pub fn review_verifier(name: &str) -> String {
    format!(
        "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: {name}\n  version: 1.0.0\nspec:\n  description: The answer is approve.\n  inputs:\n    answer: {{type: json}}\n  requirements:\n    - id: approves\n      statement: The answer is approve\n      check: {{kind: assert, path: inputs.answer, operator: equals, expected: approve}}\n"
    )
}

/// One pull-request execution as the queue holds it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Row {
    /// The execution.
    pub execution_id: Uuid,
    /// Its status.
    pub status: String,
    /// Its settled error code.
    pub code: Option<String>,
    /// The frozen head commit.
    pub head: String,
    /// Whether it is reserved, not yet due.
    pub reserved: bool,
}

/// One recorded review generation of a PR, as an authorized SDK Bifrost query
/// returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    /// The generation's opaque identity.
    pub id: String,
    /// Its PostgreSQL observation time, as text that orders chronologically.
    pub observed_at: String,
    /// Its frozen member executions, in id order.
    pub members: Vec<Uuid>,
}

/// One PR execution's retained input record, as an authorized SDK Bifrost query
/// returns it.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Retained {
    /// The execution.
    pub execution_id: Uuid,
    /// The Repository Card version whose binding admitted it.
    pub workload_card_uid: Option<String>,
    /// Its frozen PR pins.
    pub inputs: Value,
    /// When its generation observed the pull request, as text that orders
    /// chronologically.
    pub recorded_at: String,
}

/// A connected, declared deployment: the mock, the server, and the declaring
/// editor's JWT.
pub struct Deployment {
    /// GitHub mock.
    pub mock: GithubAppMock,
    /// Wyrd test server.
    pub server: WyrdTestServer,
    /// The declaring editor's JWT.
    pub jwt: String,
}

impl Deployment {
    /// Start the deployment, connect the tenant, and declare [`POLICY`].
    ///
    /// # Panics
    /// Panics when a step fails.
    pub async fn start() -> Self {
        Self::start_with(false).await
    }

    /// Start the deployment as [`Self::start`] does, running queued work when
    /// `runtime` is set.
    ///
    /// # Panics
    /// Panics when a step fails.
    pub async fn start_with(runtime: bool) -> Self {
        Self::launch(|builder| {
            if runtime {
                builder.with_verification_runtime_for_test()
            } else {
                builder
            }
        })
        .await
    }

    /// Start the deployment on a `worker` target running queued work under
    /// `limits`.
    ///
    /// # Panics
    /// Panics when a step fails.
    pub async fn start_limited(limits: RuntimeLimits) -> Self {
        Self::launch(|builder| {
            builder
                .with_bifrost_target_for_test(wyrd_server_foundation::ServerTarget::Worker)
                .with_verification_runtime_for_test()
                .with_verification_runtime_limits_for_test(limits)
        })
        .await
    }

    /// Start the deployment as [`Self::start`] does, its server further
    /// configured by `configure`.
    ///
    /// # Panics
    /// Panics when a step fails.
    pub async fn launch(
        configure: impl FnOnce(WyrdTestServerBuilder) -> WyrdTestServerBuilder,
    ) -> Self {
        let mock = GithubAppMock::start().expect("the GitHub mock starts");
        mock.add_installation(INSTALLATION, &[(REPOSITORY, "acme/policy")]);
        mock.add_user("octo", &[INSTALLATION]);
        mock.sign_in("octo");
        mock.install_target(INSTALLATION);
        let builder = configure(WyrdTestServer::builder().with_github_app_for_test(&mock));
        let server = builder
            .start_bound()
            .await
            .expect("bound test server starts");
        Self::connect(&server, &mock).await;
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("pull-request-editor", &["editor", "approver"])
            .await
            .expect("editor bootstraps")
        else {
            panic!("user bootstrap returned a non-user principal");
        };
        let deployment = Self { mock, server, jwt };
        deployment.declare(POLICY, "pull-request-policy").await;
        deployment
    }

    /// Connect the tenant to installation 101 selecting `acme/policy`, then
    /// expose `acme/other` unselected.
    async fn connect(server: &WyrdTestServer, mock: &GithubAppMock) {
        install(
            server,
            mock,
            server.data_tenant_id(),
            server.pg_fixture().tenant_slug(),
            "github_admin",
        )
        .await;
        mock.add_installation(
            INSTALLATION,
            &[(REPOSITORY, "acme/policy"), (UNSELECTED, "acme/other")],
        );
    }

    /// Declare the Repository `policy` with both review Verifiers under
    /// idempotency `key`.
    ///
    /// # Panics
    /// Panics when the declaration is refused.
    pub async fn declare(&self, policy: &str, key: &str) {
        self.declare_files(
            &[
                ("a-review.yaml", review_verifier("a-review")),
                ("z-review.yaml", review_verifier("z-review")),
            ],
            policy,
            key,
        )
        .await;
    }

    /// Declare the Repository `policy` from the checkout holding `files` beside
    /// it under idempotency `key`.
    ///
    /// # Panics
    /// Panics when the declaration is refused.
    pub async fn declare_files(&self, files: &[(&str, String)], policy: &str, key: &str) {
        let dir = tempfile::tempdir().expect("checkout creates");
        for (name, contents) in files {
            std::fs::write(dir.path().join(name), contents).expect("card file writes");
        }
        std::fs::write(dir.path().join("policy.yaml"), policy).expect("policy file writes");
        let input = build_declaration_input(load(&dir.path().join("policy.yaml")).expect("loads"))
            .expect("declaration input builds");
        let body = serde_json::to_value(input.to_declare_card_request()).expect("serializes");
        let request = Request::builder()
            .method(Method::POST)
            .uri("/v1/tenants/test-tenant-1/cards")
            .header(header::CONTENT_TYPE, "application/json")
            .header("Idempotency-Key", key)
            .body(Body::from(body.to_string()))
            .expect("request builds");
        let response = self
            .server
            .oneshot_authenticated(&self.jwt, request)
            .await
            .expect("declaration responds");
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body reads");
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{}",
            String::from_utf8_lossy(&body)
        );
    }

    /// The server's base URL.
    ///
    /// # Panics
    /// Panics when the server was started without a bound listener.
    #[must_use]
    pub fn base(&self) -> &str {
        self.server.base_url().expect("bound")
    }

    /// Deliver `action` on PR `number` from GitHub's current state; returns the
    /// status and delivery id.
    ///
    /// # Panics
    /// Panics when the request cannot be sent.
    pub async fn send(&self, number: u64, action: &str) -> (StatusCode, String) {
        let payload = self
            .mock
            .pull_request_event(INSTALLATION, REPOSITORY, number, action);
        self.mock
            .deliver_new(self.base(), "pull_request", &payload)
            .await
            .expect("delivery sends")
    }

    /// The table holding this server's executions: the queue that selects
    /// progress when its isolated store is installed.
    #[must_use]
    pub fn queue(&self) -> &'static str {
        if self.server.state().postgres.wyrd().selects_progress() {
            "wyrd.verification_queue"
        } else {
            "wyrd.verifier_executions"
        }
    }

    /// Require that this server's executions select progress, and create the
    /// two tables their published records go to. A restarted server is asked
    /// again, since its builder must select progress too.
    ///
    /// # Panics
    /// Panics when the server serves the ordinary queue or a table is not made.
    pub async fn require_selected(&self) {
        assert!(
            self.server.state().postgres.wyrd().selects_progress(),
            "the isolated queue is installed"
        );
        for table in ["execution_history", "executions"] {
            self.server
                .ensure_builtin_table_for_test(self.server.data_tenant_id(), "verification", table)
                .await
                .expect("the isolated table exists");
        }
    }

    /// What `jwt` reads of `execution` in the two published sources, once its
    /// newest lifecycle stands at `status`: the result that lifecycle names, or
    /// `-`, and the kinds of its selected history, in order.
    ///
    /// # Panics
    /// Panics when a source refuses the read, holds the execution twice, or
    /// never shows it at `status` within two minutes.
    pub async fn published(
        &self,
        jwt: &str,
        execution: Uuid,
        status: &str,
    ) -> (String, Vec<String>) {
        let deadline = tokio::time::Instant::now() + StdDuration::from_mins(2);
        let lifecycle = format!(
            "SELECT status, COALESCE(result_id, '-') AS result_id \
               FROM bifrost.verification.executions WHERE execution_id = '{execution}'"
        );
        let result = loop {
            self.server.flush_bifrost().await.expect("rows publish");
            let rows = self.texts(jwt, &lifecycle).await;
            assert!(rows.len() <= 1, "one lifecycle: {rows:?}");
            if let Some(row) = rows.first().filter(|row| row[0] == status) {
                break row[1].clone();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{execution} is never published {status}: {rows:?}"
            );
            tokio::time::sleep(StdDuration::from_millis(100)).await;
        };
        let history = format!(
            "SELECT DISTINCT kind FROM bifrost.verification.execution_history \
              WHERE execution_id = '{execution}' ORDER BY kind"
        );
        let kinds = self.texts(jwt, &history).await;
        (result, kinds.into_iter().flatten().collect())
    }

    /// Every execution of PR `number`, by admission order.
    ///
    /// # Panics
    /// Panics when the read fails.
    pub async fn rows(&self, number: u64) -> Vec<Row> {
        let mut conn = self
            .server
            .tenant_conn_for(self.server.data_tenant_id())
            .await
            .expect("tenant connection opens");
        let rows = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(format!(
            "SELECT execution_id, status, error->>'code' AS code,
                    pull_request->'head'->>'sha' AS head,
                    next_attempt_at IS NOT DISTINCT FROM 'infinity' AS reserved
               FROM {}
              WHERE origin = 'pull_request' AND (pull_request->>'number')::bigint = $1
              ORDER BY pr_observed_at, binding_id",
            self.queue()
        )))
        .bind(i64::try_from(number).expect("small"))
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("executions read");
        conn.commit().await.expect("read commits");
        rows
    }

    /// Wait until the newest recorded status of every one of `executions`, read
    /// through the editor's SDK Bifrost query, is `expected`.
    ///
    /// # Panics
    /// Panics when the query fails or any newest status still differs after ten
    /// seconds.
    pub async fn await_newest(&self, executions: &[Uuid], expected: &str) {
        self.await_newest_as(&self.jwt, executions, expected).await;
    }

    /// [`Self::await_newest`], read as `jwt`.
    ///
    /// # Panics
    /// Panics as [`Self::await_newest`] does.
    pub async fn await_newest_as(&self, jwt: &str, executions: &[Uuid], expected: &str) {
        let ids = executions
            .iter()
            .map(|execution| format!("'{execution}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT e.execution_id, e.status FROM bifrost.verification.execution_events e \
             JOIN (SELECT execution_id, max(occurred_at) AS occurred_at \
                     FROM bifrost.verification.execution_events \
                    WHERE event = 'status' GROUP BY execution_id) l \
               ON e.execution_id = l.execution_id AND e.occurred_at = l.occurred_at \
            WHERE e.event = 'status' AND e.execution_id IN ({ids})"
        );
        let deadline = std::time::Instant::now() + StdDuration::from_secs(10);
        loop {
            let newest: std::collections::BTreeMap<String, String> = self
                .texts(jwt, &sql)
                .await
                .into_iter()
                .map(|row| (row[0].clone(), row[1].clone()))
                .collect();
            if executions.iter().all(|execution| {
                newest.get(&execution.to_string()).map(String::as_str) == Some(expected)
            }) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "newest statuses never all became {expected}: {newest:?}"
            );
            tokio::time::sleep(StdDuration::from_millis(50)).await;
        }
    }

    /// Every row of Bifrost `sql` read as `jwt`, each column cast to text.
    ///
    /// # Panics
    /// Panics when the query fails or a column does not cast to text.
    pub async fn texts(&self, jwt: &str, sql: &str) -> Vec<Vec<String>> {
        let sdk = client(self.base(), jwt);
        let mut stream = Bifrost::query_only(&sdk)
            .query(&BifrostQueryRequest {
                params: Vec::new(),
                sql: sql.to_owned(),
                deadline_ms: Some(30_000),
                profile: false,
                row_limit: None,
            })
            .await
            .expect("Bifrost query");
        let mut rows = Vec::new();
        while let Some(batch) = stream.next_batch().await.expect("batch reads") {
            let columns: Vec<_> = batch
                .columns()
                .iter()
                .map(|column| {
                    arrow::compute::cast(column, &DataType::Utf8).expect("column casts to text")
                })
                .collect();
            for row in 0..batch.num_rows() {
                rows.push(
                    columns
                        .iter()
                        .map(|column| {
                            let text = column.as_any().downcast_ref::<StringArray>().expect("text");
                            text.value(row).to_owned()
                        })
                        .collect(),
                );
            }
        }
        rows
    }

    /// Each recorded review generation of PR `number` with its member
    /// executions, oldest first.
    ///
    /// # Panics
    /// Panics when the rows cannot be published or read.
    pub async fn reviews(&self, number: u64) -> Vec<(String, Vec<Uuid>)> {
        self.server.flush_bifrost().await.expect("rows publish");
        self.generations_as(&self.jwt, number)
            .await
            .expect("generations read")
            .into_iter()
            .map(|generation| (generation.id, generation.members))
            .collect()
    }

    /// Each review generation of PR `number` visible to `jwt` in
    /// `bifrost.github.pull_request_reviews`, oldest first.
    ///
    /// # Errors
    /// Returns the query's refusal, such as a caller with no read.
    pub async fn generations_as(
        &self,
        jwt: &str,
        number: u64,
    ) -> Result<Vec<Generation>, wyrd_client::bifrost::BifrostClientError> {
        #[derive(serde::Deserialize)]
        struct FrozenRow {
            generation: String,
            observed_at: String,
            member: Uuid,
        }
        let rows: Vec<FrozenRow> = Bifrost::query_only(&client(self.base(), jwt))
            .sql_as(
                &format!(
                    "SELECT generation, CAST(observed_at AS VARCHAR) AS observed_at, \
                            execution_id AS member \
                       FROM {REVIEWS} WHERE pr_number = {number} \
                     ORDER BY observed_at, generation, member"
                ),
                &[],
            )
            .await?;
        let mut generations: Vec<Generation> = Vec::new();
        for row in rows {
            match generations.last_mut() {
                Some(last) if last.id == row.generation => last.members.push(row.member),
                _ => generations.push(Generation {
                    id: row.generation,
                    observed_at: row.observed_at,
                    members: vec![row.member],
                }),
            }
        }
        Ok(generations)
    }

    /// The frozen Verifier name and version and the admitting Repository
    /// version of every execution of PR `number`.
    ///
    /// # Panics
    /// Panics when the read fails.
    pub async fn frozen(&self, number: u64) -> Vec<(String, String, String)> {
        let mut conn = self.conn().await;
        let rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT v.name, v.version, o.version
               FROM {} e
               JOIN wyrd.cards v ON v.card_uid = e.verifier_card_uid
               JOIN wyrd.cards o ON o.card_uid = e.owner_card_uid
              WHERE e.origin = 'pull_request' AND (e.pull_request->>'number')::bigint = $1
              ORDER BY e.pr_observed_at, e.binding_id",
            self.queue()
        )))
        .bind(i64::try_from(number).expect("small"))
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("executions read");
        conn.commit().await.expect("read commits");
        rows
    }

    /// The served status of `execution`. A queue that selects progress may
    /// select a revision before it is visible; that one refusal is read again.
    ///
    /// # Panics
    /// Panics when the read fails otherwise, or stays unavailable for a minute.
    pub async fn status(&self, execution: Uuid) -> Value {
        let selects = self.server.state().postgres.wyrd().selects_progress();
        let deadline = tokio::time::Instant::now() + StdDuration::from_mins(1);
        loop {
            let (status, served) = self.inspect(execution).await;
            let unavailable = served["code"] == "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE";
            if !(selects && unavailable && tokio::time::Instant::now() < deadline) {
                assert_eq!(status, StatusCode::OK, "{served}");
                return served;
            }
            tokio::time::sleep(StdDuration::from_millis(50)).await;
        }
    }

    /// The answer to one inspection of `execution`.
    ///
    /// # Panics
    /// Panics when the request cannot be served or its answer is not JSON.
    async fn inspect(&self, execution: Uuid) -> (StatusCode, Value) {
        let request = Request::builder()
            .uri(format!(
                "/v1/tenants/test-tenant-1/verification/executions/{execution}"
            ))
            .body(Body::empty())
            .expect("request builds");
        let response = self
            .server
            .oneshot_authenticated(&self.jwt, request)
            .await
            .expect("status responds");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body reads");
        (
            status,
            serde_json::from_slice(&bytes).expect("status is JSON"),
        )
    }

    /// Deliver `action` on PR `number` on its own task.
    ///
    /// # Panics
    /// Panics when the PR does not exist on GitHub or the delivery fails.
    #[must_use]
    pub fn spawn_send(
        &self,
        number: u64,
        action: &str,
    ) -> tokio::task::JoinHandle<(StatusCode, String)> {
        let payload = self
            .mock
            .pull_request_event(INSTALLATION, REPOSITORY, number, action);
        let mock = self.mock.clone();
        let base = self.base().to_owned();
        tokio::spawn(async move {
            mock.deliver_new(&base, "pull_request", &payload)
                .await
                .expect("delivery sends")
        })
    }

    /// Wait until `delivery` either finished or waits on a pull request's
    /// advisory lock.
    ///
    /// # Panics
    /// Panics when it does neither within a minute.
    pub async fn waits_on_the_pull_request(
        &self,
        delivery: &tokio::task::JoinHandle<(StatusCode, String)>,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + StdDuration::from_mins(1);
        loop {
            let mut conn = self.conn().await;
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks
                  WHERE locktype = 'advisory' AND NOT granted
                    AND classid = x'0CA2D032'::int::oid AND objsubid = 2
                    AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
            )
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("locks read");
            conn.commit().await.expect("read commits");
            if waiting > 0 {
                return true;
            }
            if delivery.is_finished() {
                return false;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the delivery neither finished nor waits"
            );
            tokio::time::sleep(StdDuration::from_millis(20)).await;
        }
    }

    /// A tenant connection.
    ///
    /// # Panics
    /// Panics when the connection cannot open.
    pub async fn conn(&self) -> wyrd_sql::TenantConn<'_> {
        self.server
            .tenant_conn_for(self.server.data_tenant_id())
            .await
            .expect("tenant connection opens")
    }

    /// Claim up to `limit` due executions as a worker would.
    ///
    /// # Panics
    /// Panics when the claim fails.
    pub async fn claim(&self, limit: u32) -> Vec<ClaimedExecution> {
        let mut conn = self.conn().await;
        let claimed = VerifierExecutionQueue::default()
            .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), limit)
            .await
            .expect("claim runs");
        conn.commit().await.expect("claim commits");
        claimed
    }

    /// Wait until no execution of PRs `numbers` is unfinished and return their
    /// rows.
    ///
    /// # Panics
    /// Panics when work is still unfinished after a minute.
    pub async fn settled(&self, numbers: std::ops::RangeInclusive<u64>) -> Vec<Row> {
        let deadline = tokio::time::Instant::now() + StdDuration::from_mins(1);
        loop {
            let mut rows = Vec::new();
            for number in numbers.clone() {
                rows.extend(self.rows(number).await);
            }
            if rows
                .iter()
                .all(|row| !matches!(row.status.as_str(), "pending" | "running" | "retrying"))
            {
                return rows;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "unfinished: {rows:?}"
            );
            tokio::time::sleep(StdDuration::from_millis(100)).await;
        }
    }

    /// Every retained `pull_request` input record of PR `number`, read as `jwt`
    /// once at least `count` are visible.
    ///
    /// # Panics
    /// Panics when the query fails or fewer than `count` are visible after ten
    /// seconds.
    pub async fn retained_as(&self, jwt: &str, number: u64, count: usize) -> Vec<Retained> {
        let deadline = std::time::Instant::now() + StdDuration::from_secs(10);
        loop {
            let rows = self
                .history_as(jwt, number, "TRUE")
                .await
                .expect("retained inputs query");
            if rows.len() >= count {
                return rows;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "only {} of {count} members retained: {rows:?}",
                rows.len()
            );
            tokio::time::sleep(StdDuration::from_millis(50)).await;
        }
    }

    /// The retained `pull_request` input records of PR `number` matching
    /// `predicate`, read once as `jwt`.
    ///
    /// # Errors
    /// Returns the query's refusal, such as a caller lacking the table.
    pub async fn history_as(
        &self,
        jwt: &str,
        number: u64,
        predicate: &str,
    ) -> Result<Vec<Retained>, wyrd_client::bifrost::BifrostClientError> {
        let rows: Vec<Retained> = Bifrost::query_only(&client(self.base(), jwt))
            .sql_as(
                &format!(
                    "SELECT execution_id, workload_card_uid, inputs, \
                            CAST(recorded_at AS VARCHAR) AS recorded_at \
                       FROM bifrost.verification.execution_inputs \
                      WHERE origin = 'pull_request' AND ({predicate}) ORDER BY execution_id"
                ),
                &[],
            )
            .await?;
        Ok(rows
            .into_iter()
            .filter(|row| row.inputs["number"] == json!(number))
            .collect())
    }

    /// The card UID of Repository `policy` at `version`.
    ///
    /// # Panics
    /// Panics when the read fails.
    pub async fn policy_uid(&self, version: &str) -> String {
        let mut conn = self.conn().await;
        let uid: Uuid = sqlx::query_scalar(
            "SELECT card_uid FROM wyrd.cards
              WHERE kind = 'Repository' AND name = 'policy' AND version = $1",
        )
        .bind(version)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("policy reads");
        conn.commit().await.expect("read commits");
        uid.to_string()
    }

    /// The SDK's GitHub connection handle acting as `jwt`.
    ///
    /// # Panics
    /// Panics when the handle cannot connect.
    pub async fn github(&self, jwt: &str) -> wyrd_client::GithubConnection {
        wyrd_client::GithubConnection::connect_with(&client(self.base(), jwt))
            .await
            .expect("GitHub handle connects")
    }

    /// Send one review request for PR `number` under `key` as the editor.
    ///
    /// # Panics
    /// Panics when the request cannot be sent.
    pub async fn review_once(&self, number: u64, key: &str) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/v1/tenants/test-tenant-1/integrations/github/pull-requests/reviews")
            .header(header::CONTENT_TYPE, "application/json")
            .header("Idempotency-Key", key)
            .body(Body::from(
                serde_json::to_vec(&self.review(number)).expect("serializes"),
            ))
            .expect("request builds");
        let response = self
            .server
            .oneshot_authenticated(&self.jwt, request)
            .await
            .expect("review responds");
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body reads");
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    /// The review request for PR `number` of the connected repository.
    ///
    /// # Panics
    /// Panics if [`REPOSITORY`] fails to format as a [`RepositoryId`].
    #[must_use]
    pub fn review(&self, number: u64) -> GithubPullRequestReviewRequest {
        GithubPullRequestReviewRequest {
            host: self.mock.host(),
            repository_id: RepositoryId::new(REPOSITORY.to_string()).expect("valid id"),
            number,
        }
    }

    /// POST `body` to `uri` as `jwt` and return the status and JSON answer.
    ///
    /// # Panics
    /// Panics when the request cannot be served.
    pub async fn post(&self, jwt: &str, uri: &str, body: &Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("request builds");
        let response = self
            .server
            .oneshot_authenticated(jwt, request)
            .await
            .expect("publication responds");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body reads");
        (
            status,
            serde_json::from_slice(&bytes).expect("answer is JSON"),
        )
    }

    /// Publish deferred evidence `body` as `jwt`.
    ///
    /// # Panics
    /// Panics when the request cannot be served.
    pub async fn publish_as(&self, jwt: &str, body: &Value) -> (StatusCode, Value) {
        self.post(
            jwt,
            "/v1/tenants/test-tenant-1/verification/evidence/publish",
            body,
        )
        .await
    }

    /// Open PR `number` at `head` and return its one execution.
    ///
    /// # Panics
    /// Panics when the delivery is refused or admits other than one execution.
    pub async fn open(&self, number: u64, head: &str) -> Uuid {
        self.mock.set_pull_request(
            REPOSITORY,
            number,
            PullRequest::open(REPOSITORY, "b1", head),
        );
        assert_eq!(self.send(number, "opened").await.0, StatusCode::ACCEPTED);
        let rows = self.rows(number).await;
        assert_eq!(rows.len(), 1, "one execution: {rows:?}");
        rows[0].execution_id
    }

    /// Wait until `execution` is served with `status`, and a completed one with
    /// its result, and return it.
    ///
    /// # Panics
    /// Panics when it is not reached within two minutes.
    pub async fn until(&self, execution: Uuid, status: &str) -> Value {
        let deadline = tokio::time::Instant::now() + StdDuration::from_mins(2);
        loop {
            let served = self.status(execution).await;
            if served["status"] == status && (status != "completed" || !served["result"].is_null())
            {
                return served;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{execution} is not {status}: {served}"
            );
            tokio::time::sleep(StdDuration::from_millis(100)).await;
        }
    }

    /// How many executions the tenant holds.
    ///
    /// # Panics
    /// Panics when the read fails.
    pub async fn executions(&self) -> i64 {
        let mut conn = self.conn().await;
        let sql = format!("SELECT count(*) FROM {}", self.queue());
        let (count,) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("executions count");
        conn.commit().await.expect("read commits");
        count
    }

    /// The attempts `execution` has spent and the Verifier version it froze.
    ///
    /// # Panics
    /// Panics when the read fails.
    pub async fn spent(&self, execution: Uuid) -> (i32, String) {
        let mut conn = self.conn().await;
        let spent = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT e.attempts, v.version
               FROM {} e
               JOIN wyrd.cards v ON v.card_uid = e.verifier_card_uid
              WHERE e.execution_id = $1",
            self.queue()
        )))
        .bind(execution)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("execution reads");
        conn.commit().await.expect("read commits");
        spent
    }
}

/// Connect `tenant` to the test GitHub App installation through the browser
/// install flow.
///
/// # Panics
/// Panics when admin bootstrap, user enrollment, or installation fails.
pub async fn install(
    server: &WyrdTestServer,
    mock: &GithubAppMock,
    tenant: wyrd_spec::ids::DataTenantId,
    slug: &str,
    admin: &str,
) {
    let admin = server
        .bootstrap_service_in_tenant(tenant, admin, &["admin"])
        .await
        .expect("administrator bootstraps");
    let api_key = admin.api_key().expect("a machine principal").clone();
    let jwt = server
        .exchange_api_key(&api_key)
        .await
        .expect("admin token");
    let base = server.base_url().expect("bound");
    let username = format!("gh-installer-{}", uuid::Uuid::now_v7().simple());
    let password = "github install journey password 2026";
    let enrolled = reqwest::Client::new()
        .post(format!("{base}/v1/tenants/{slug}/principals/users"))
        .header("x-wyrd-access-token", format!("Bearer {jwt}"))
        .json(&json!({
            "username": username,
            "password": password,
            "assignments": [{ "role": "admin", "scope": "all" }]
        }))
        .send()
        .await
        .expect("installer user enrolls");
    assert_eq!(enrolled.status(), StatusCode::CREATED);
    let mut browser = GithubBrowser::sign_in_password_with_origin(
        base,
        &server.public_origin(),
        slug,
        &username,
        password,
    )
    .await
    .expect("browser signs in");
    let answer = browser
        .open(&format!(
            "{}apps/wyrd-test-app/installations/new",
            mock.origin()
        ))
        .await
        .expect("browser navigates");
    assert_eq!(answer.status, 200, "{:?}", answer.body);
}

/// The status code and JSON body of `GET uri` as `jwt`.
///
/// # Panics
/// Panics when the request cannot be served.
pub async fn read_as(deployment: &Deployment, jwt: &str, uri: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("request builds");
    let response = deployment
        .server
        .oneshot_authenticated(jwt, request)
        .await
        .expect("read responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("body reads");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Publish everything `server`'s Scribe holds, then remove every batch receipt
/// of the tenant's `tables`.
///
/// # Panics
/// Panics when the flush or removal fails, or no receipt was held.
pub async fn expire_receipts(server: &WyrdTestServer, tables: &[&str]) {
    server.flush_bifrost().await.expect("accepted rows publish");
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("fixture exposes a superuser pool");
    let removed = sqlx::query(
        "DELETE FROM vala.scribe_batch_commits \
          WHERE data_tenant_id = $1 AND logical_table_fqn = ANY($2)",
    )
    .bind(server.data_tenant_id().as_uuid())
    .bind(tables)
    .execute(&pool)
    .await
    .expect("the receipts are removed");
    assert!(removed.rows_affected() > 0, "receipts were held");
}

/// Record a recent receipt of the tenant's `table` under `batch_id` whose row
/// no query can see yet.
///
/// # Panics
/// Panics when the receipt cannot be written.
pub async fn invisible_receipt(server: &WyrdTestServer, table: &str, batch_id: Uuid) {
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("fixture exposes a superuser pool");
    sqlx::query(
        "INSERT INTO vala.scribe_batch_commits \
         (data_tenant_id, logical_table_fqn, batch_id, slice_set_digest, slice_count, \
          wal_node_id, wal_writer_epoch, wal_shard_id, wal_segment_sequence, wal_lsn_min, \
          wal_lsn_max, request_id, ingested_at, table_version) \
         VALUES ($1, $2, $3, decode(repeat('00', 16), 'hex'), 1, gen_random_uuid(), 1, 0, \
                 0, 0, 0, gen_random_uuid(), statement_timestamp(), 1)",
    )
    .bind(server.data_tenant_id().as_uuid())
    .bind(table)
    .bind(batch_id)
    .execute(&pool)
    .await
    .expect("the receipt is recorded");
}
