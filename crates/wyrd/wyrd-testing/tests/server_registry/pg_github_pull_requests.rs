//! Pull-request deliveries admitted into the Verifier queue through the real
//! webhook route, against the GitHub App mock and repository Postgres.
//!
//! The tenant connects to installation 101 through GitHub's install page
//! with `acme/policy` (4242) selected and declares the `policy` Repository binding two queued review
//! Verifiers to its pull requests. The default test server holds the
//! Verifier runner, so admitted work stays queued until a test claims it.

use arrow::array::{Array as _, StringArray};
use arrow::datatypes::DataType;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use chrono::Duration;
use serde_json::{Value, json};
use uuid::Uuid;
use wyrd_client::Bifrost;
use wyrd_loader::{build_declaration_input, load};
use wyrd_spec::error::WyrdError;
use wyrd_spec::github_connection::{
    GithubPullRequestReviewRequest, GithubPullRequestReviewResponse,
};
use wyrd_spec::ids::{RepositoryId, VerificationResultId};
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_spec::verification::VerificationVerdict;
use wyrd_sql::queries::verifier_executions::{
    AcknowledgedInput, Completion, Settlement, TerminalStatus, VerifierExecutionQueue,
};
use wyrd_testing::github::{GithubAppMock, GithubBrowser, PullRequest};
use wyrd_testing::{Bootstrap, WyrdTestServer, WyrdTestServerBuilder};

use wyrd_testing::server_journeys::client;

/// The pull request review history table.
const REVIEWS: &str = "bifrost.github.pull_request_reviews";

/// The connected repository.
pub(crate) const REPOSITORY: u64 = 4242;
/// A repository the installation reaches that the tenant did not select.
pub(crate) const UNSELECTED: u64 = 4343;
/// The connected installation.
pub(crate) const INSTALLATION: u64 = 101;
/// The Repository binding the queued review Verifiers `a-review` and
/// `z-review` to pull requests.
const POLICY: &str = "apiVersion: wyrd/v1\nkind: Repository\nmetadata:\n  name: policy\n  version: 1.0.0\nspec:\n  repository_id: \"4242\"\n  verified_by:\n    - verifier: ./a-review.yaml\n      runs_on: {kind: pull_request}\n    - verifier: ./z-review.yaml\n      runs_on: {kind: pull_request}\n";

/// [`POLICY`] re-declared binding only `a-review`.
const POLICY_V2: &str = "apiVersion: wyrd/v1\nkind: Repository\nmetadata:\n  name: policy\n  version: 1.0.1\nspec:\n  repository_id: \"4242\"\n  verified_by:\n    - verifier: ./a-review.yaml\n      runs_on: {kind: pull_request}\n";

/// [`POLICY`] re-declared binding no Verifier.
const POLICY_EMPTY: &str = "apiVersion: wyrd/v1\nkind: Repository\nmetadata:\n  name: policy\n  version: 1.0.2\nspec:\n  repository_id: \"4242\"\n  verified_by: []\n";

/// [`POLICY`] re-declared again with both bindings, after [`POLICY_EMPTY`].
const POLICY_RESTORED: &str = "apiVersion: wyrd/v1\nkind: Repository\nmetadata:\n  name: policy\n  version: 1.0.3\nspec:\n  repository_id: \"4242\"\n  verified_by:\n    - verifier: ./a-review.yaml\n      runs_on: {kind: pull_request}\n    - verifier: ./z-review.yaml\n      runs_on: {kind: pull_request}\n";

/// An exact queued Verifier named `name`.
pub(crate) fn review_verifier(name: &str) -> String {
    format!(
        "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: {name}\n  version: 1.0.0\nspec:\n  description: The answer is approve.\n  inputs:\n    answer: {{type: json}}\n  requirements:\n    - id: approves\n      statement: The answer is approve\n      check: {{kind: assert, path: inputs.answer, operator: equals, expected: approve}}\n"
    )
}

/// One pull-request execution as the queue holds it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct Row {
    /// The execution.
    pub(crate) execution_id: Uuid,
    /// Its status.
    pub(crate) status: String,
    /// Its settled error code.
    pub(crate) code: Option<String>,
    /// The frozen head commit.
    pub(crate) head: String,
    /// Whether it is reserved, not yet due.
    pub(crate) reserved: bool,
}

/// One frozen review member as GitHub's member table holds it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
struct Member {
    /// Its execution.
    execution_id: Uuid,
    /// The exact Verifier it runs.
    verifier_card_uid: Uuid,
    /// Whether its generation is the current one.
    current: bool,
}

/// A connected, declared deployment: the mock, the server, and the
/// declaring editor's id and JWT.
pub(crate) struct Deployment {
    /// GitHub.
    pub(crate) mock: GithubAppMock,
    /// Wyrd.
    pub(crate) server: WyrdTestServer,
    /// The declaring editor's JWT.
    pub(crate) jwt: String,
}

impl Deployment {
    /// Start the deployment, connect the tenant, and declare [`POLICY`].
    ///
    /// # Panics
    /// Panics when a step fails.
    pub(crate) async fn start() -> Self {
        Self::start_with(false).await
    }

    /// Start the deployment as [`Self::start`] does, running queued work
    /// when `runtime` is set.
    ///
    /// # Panics
    /// Panics when a step fails.
    pub(crate) async fn start_with(runtime: bool) -> Self {
        Self::launch(|builder| {
            if runtime {
                builder.with_verification_runtime_for_test()
            } else {
                builder
            }
        })
        .await
    }

    /// Start the deployment as [`Self::start`] does, its server further
    /// configured by `configure`.
    ///
    /// # Panics
    /// Panics when a step fails.
    pub(crate) async fn launch(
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

    /// Connect the tenant to installation 101 the way an administrator
    /// does, through GitHub's install page, selecting `acme/policy`; then
    /// let the installation reach `acme/other` without Wyrd being told, so
    /// it stays unselected for the tenant.
    ///
    /// # Panics
    /// Panics when the connection fails.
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
    async fn declare(&self, policy: &str, key: &str) {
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

    /// Declare the Repository `policy` from the checkout holding `files`
    /// beside it under idempotency `key`.
    ///
    /// # Panics
    /// Panics when the declaration is refused.
    pub(crate) async fn declare_files(&self, files: &[(&str, String)], policy: &str, key: &str) {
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
    pub(crate) fn base(&self) -> &str {
        self.server.base_url().expect("bound")
    }

    /// Deliver `action` on PR `number` from GitHub's current state; returns
    /// the status and delivery id.
    ///
    /// # Panics
    /// Panics when the request cannot be sent.
    pub(crate) async fn send(&self, number: u64, action: &str) -> (StatusCode, String) {
        let payload = self
            .mock
            .pull_request_event(INSTALLATION, REPOSITORY, number, action);
        self.mock
            .deliver_new(self.base(), "pull_request", &payload)
            .await
            .expect("delivery sends")
    }

    /// Every execution of PR `number`, by admission order.
    ///
    /// # Panics
    /// Panics when the read fails.
    pub(crate) async fn rows(&self, number: u64) -> Vec<Row> {
        let mut conn = self
            .server
            .tenant_conn_for(self.server.data_tenant_id())
            .await
            .expect("tenant connection opens");
        let rows = sqlx::query_as::<_, Row>(
            "SELECT e.execution_id, e.status, e.error->>'code' AS code,
                    m.review->'head'->>'sha' AS head,
                    e.next_attempt_at IS NOT DISTINCT FROM 'infinity' AS reserved
               FROM wyrd.verification_queue e
               JOIN wyrd.verification_pr_members m ON m.execution_id = e.execution_id
              WHERE m.pr_number = $1
              ORDER BY m.observed_at, m.binding_id",
        )
        .bind(i64::try_from(number).expect("small"))
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("executions read");
        conn.commit().await.expect("read commits");
        rows
    }

    /// Run the production verification runtime, which publishes what the queue
    /// holds and runs whatever is due, until the returned run is stopped.
    ///
    /// # Panics
    /// Panics when the server composes no runtime.
    fn publishing(&self) -> Publishing {
        let runtime = wyrd_server_verification::VerificationRuntime::builder(
            self.server.state().verification_state(),
        )
        .build()
        .expect("the runtime composes");
        let stop = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(runtime.run(stop.clone()));
        Publishing { stop, task }
    }

    /// Run the production verification runtime until the published status of
    /// every one of `executions`, read through the editor's SDK Bifrost query,
    /// is `expected`. The runtime also runs whatever is due.
    ///
    /// # Panics
    /// Panics when the query fails or any status still differs after
    /// ten seconds.
    pub(crate) async fn await_newest(&self, executions: &[Uuid], expected: &str) {
        self.await_newest_as(&self.jwt, executions, expected).await;
    }

    /// [`Self::await_newest`], read as `jwt`.
    ///
    /// # Panics
    /// Panics as [`Self::await_newest`] does.
    pub(crate) async fn await_newest_as(&self, jwt: &str, executions: &[Uuid], expected: &str) {
        let ids = executions
            .iter()
            .map(|execution| format!("'{execution}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT execution_id, status FROM bifrost.verification.executions \
              WHERE execution_id IN ({ids})"
        );
        let publishing = self.publishing();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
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
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "published statuses never all became {expected}: {newest:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        publishing.stop().await;
    }

    /// Every row of Bifrost `sql` read as `jwt`, each column cast to text.
    ///
    /// # Panics
    /// Panics when the query fails or a column does not cast to text.
    pub(crate) async fn texts(&self, jwt: &str, sql: &str) -> Vec<Vec<String>> {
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
    pub(crate) async fn reviews(&self, number: u64) -> Vec<(String, Vec<Uuid>)> {
        self.server.flush_bifrost().await.expect("rows publish");
        self.generations_as(&self.jwt, number)
            .await
            .expect("generations read")
            .into_iter()
            .map(|generation| (generation.id, generation.members))
            .collect()
    }

    /// Each review generation of PR `number` visible to `jwt` in
    /// `bifrost.github.pull_request_reviews`, oldest first, read once
    /// through the SDK's Bifrost query.
    ///
    /// # Errors
    /// Returns the query's refusal, such as a caller with no read.
    pub(crate) async fn generations_as(
        &self,
        jwt: &str,
        number: u64,
    ) -> Result<Vec<Generation>, wyrd_client::bifrost::BifrostClientError> {
        /// One execution row of a generation.
        #[derive(serde::Deserialize)]
        struct FrozenRow {
            /// The generation.
            generation: String,
            /// Its observation time as text that orders chronologically.
            observed_at: String,
            /// The member execution.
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
    /// version of every execution of PR `number`, in [`Self::rows`] order.
    ///
    /// # Panics
    /// Panics when the read fails.
    async fn frozen(&self, number: u64) -> Vec<(String, String, String)> {
        let mut conn = self.conn().await;
        let rows = sqlx::query_as(
            "SELECT v.name, v.version, o.version
               FROM wyrd.verification_queue e
               JOIN wyrd.verification_pr_members m ON m.execution_id = e.execution_id
               JOIN wyrd.cards v ON v.card_uid = e.verifier_card_uid
               JOIN wyrd.cards o ON o.card_uid = e.owner_card_uid
              WHERE m.pr_number = $1
              ORDER BY m.observed_at, m.binding_id",
        )
        .bind(i64::try_from(number).expect("small"))
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("executions read");
        conn.commit().await.expect("read commits");
        rows
    }

    /// The input a handoff of the reserved `execution` selects: every handoff
    /// builds it from the same frozen generation, so it is known before one
    /// is acknowledged.
    ///
    /// # Panics
    /// Panics when the reservation does not read or its input does not encode.
    async fn frozen_input(&self, execution: Uuid) -> AcknowledgedInput {
        use vala_verify_history::{Admission, Candidate, HistoryKey, Source};

        let mut conn = self.conn().await;
        let (observed_at, pins, owner, verifier, subject): (_, Value, Uuid, Value, Value) =
            sqlx::query_as(
                "SELECT m.observed_at, m.review, e.owner_card_uid,
                        jsonb_build_object('kind', v.kind, 'name', v.name,
                                           'version', v.version, 'uid', v.card_uid),
                        jsonb_build_object('kind', s.kind, 'name', s.name,
                                           'version', s.version, 'uid', s.card_uid)
                   FROM wyrd.verification_queue e
                   JOIN wyrd.verification_pr_members m ON m.execution_id = e.execution_id
                   JOIN wyrd.cards v ON v.card_uid = e.verifier_card_uid
                   JOIN wyrd.cards s ON s.card_uid = e.card_uid
                  WHERE e.execution_id = $1",
            )
            .bind(execution)
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("the reservation reads");
        conn.commit().await.expect("read commits");
        // The row keeps what the review recorded beside the source it pins.
        let pins: serde_json::Map<_, _> = pins
            .as_object()
            .expect("frozen pins")
            .iter()
            .filter(|(field, _)| {
                [
                    "host",
                    "repository_id",
                    "number",
                    "base",
                    "head",
                    "head_repository_id",
                ]
                .contains(&field.as_str())
            })
            .map(|(field, value)| (field.clone(), value.clone()))
            .collect();
        let decoded = |value: Value| serde_json::from_value(value).expect("a Card reference");
        let key = HistoryKey {
            tenant: self.server.data_tenant_id(),
            execution: wyrd_spec::ids::ExecutionId::new(execution).expect("a v7 id"),
            admission_at: observed_at,
        };
        let input = Admission {
            identity: wyrd_spec::verification::state::ExecutionIdentity {
                verifier: decoded(verifier),
                subject: decoded(subject),
                deployment_environment: None,
                group_id: None,
                owner_card_uid: Some(wyrd_spec::ids::CardUid::from_uuid(owner).expect("card uid")),
            },
            inputs: std::collections::BTreeMap::new(),
            routes: std::collections::BTreeMap::new(),
            source: Some(Source::PullRequest(
                serde_json::from_value(Value::Object(pins)).expect("the frozen pins decode"),
            )),
        };
        let ledger = wyrd_runtime::resources::ByteLedger::new(u64::MAX);
        let input = Candidate::input(key, &input, &ledger).expect("the input encodes");
        AcknowledgedInput {
            digest: *input.pointer().digest.as_bytes(),
            admission_at: observed_at,
        }
    }

    /// The served status of `execution`, once its selected history is visible.
    ///
    /// # Panics
    /// Panics when the read fails, or stays unavailable for twenty seconds.
    pub(crate) async fn status(&self, execution: Uuid) -> Value {
        let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let (status, body) = read_as(self, &self.jwt, &uri).await;
            if status == StatusCode::OK {
                return body;
            }
            // A row that advances while its history is read is retryable.
            assert_eq!(
                body["code"], "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE",
                "{body}"
            );
            assert!(tokio::time::Instant::now() < deadline, "{body}");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
}

impl Deployment {
    /// Deliver `action` on PR `number` from GitHub's current state on its
    /// own task; joins to the status and delivery id.
    ///
    /// # Panics
    /// Panics when the PR does not exist on GitHub; the task panics when
    /// the request cannot be sent.
    pub(crate) fn spawn_send(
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
    /// lock, and return whether it waits.
    ///
    /// # Panics
    /// Panics when it does neither within a minute.
    async fn waits_on_the_pull_request(
        &self,
        delivery: &tokio::task::JoinHandle<(StatusCode, String)>,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_mins(1);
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
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}

impl Deployment {
    /// A tenant connection.
    ///
    /// # Panics
    /// Panics when the connection cannot open.
    pub(crate) async fn conn(&self) -> wyrd_sql::TenantConn<'_> {
        self.server
            .tenant_conn_for(self.server.data_tenant_id())
            .await
            .expect("tenant connection opens")
    }

    /// Claim up to `limit` due executions as a worker would.
    ///
    /// # Panics
    /// Panics when the claim fails.
    pub(crate) async fn claim(
        &self,
        limit: u32,
    ) -> Vec<wyrd_sql::queries::verifier_executions::ClaimedExecution> {
        let mut conn = self.conn().await;
        let claimed = VerifierExecutionQueue::default()
            .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), limit)
            .await
            .expect("claim runs");
        conn.commit().await.expect("claim commits");
        claimed
    }

    /// Wait until no execution of PRs `numbers` is unfinished and return
    /// their rows.
    ///
    /// # Panics
    /// Panics when work is still unfinished after a minute.
    pub(crate) async fn settled(&self, numbers: std::ops::RangeInclusive<u64>) -> Vec<Row> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_mins(1);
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
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
}

/// Install the App for tenant `tenant` (slug `slug`) through GitHub's
/// install page as its new administrator `admin`, selecting the mock's
/// install target.
///
/// # Panics
/// Panics when the installation is not connected.
pub(super) async fn install(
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

/// The status, code and head of `rows`.
pub(crate) fn summary(rows: &[Row]) -> Vec<(&str, Option<&str>, &str)> {
    rows.iter()
        .map(|row| (row.status.as_str(), row.code.as_deref(), row.head.as_str()))
        .collect()
}

/// A full PR lifecycle through the webhook route.
///
/// Opening admits one frozen, due execution per binding with its pins, and
/// answers only after that commit. A duplicate delivery, and a delivery
/// whose answer was lost and is recovered from GitHub's delivery log,
/// admit nothing twice. A new head supersedes the queued and the running
/// generation, fencing the running worker and keeping its history. A
/// metadata-only edit admits nothing. A newer head's delivery waits while
/// an earlier provider read is outstanding, so that read cannot make its
/// older source current. Draft conversion, close and access loss cancel unfinished
/// work with their codes; ready and reopen admit a new generation.
///
/// # Panics
/// Panics when an admission, replay, supersession or cancellation differs.
#[tokio::test(flavor = "multi_thread")]
async fn pull_request_lifecycle_admits_supersedes_and_ends_through_the_webhook() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    mock.set_pull_request(REPOSITORY, 7, PullRequest::open(REPOSITORY, "b1", "a1"));

    let (status, opened) = deployment.send(7, "opened").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let a = deployment.rows(7).await;
    assert_eq!(
        summary(&a),
        [("pending", None, "a1"), ("pending", None, "a1")],
        "one due execution per binding, committed before the answer"
    );
    assert!(a.iter().all(|row| !row.reserved));
    let served = deployment.status(a[0].execution_id).await;
    assert_eq!(
        served["pull_request"],
        json!({
            "host": mock.host(),
            "repository_id": "4242",
            "number": 7,
            "base": {"ref": "main", "sha": "b1"},
            "head": {"ref": "feature", "sha": "a1"},
            "head_repository_id": "4242",
        }),
        "the execution is pinned to GitHub's current source and nothing else"
    );
    assert_eq!(
        deployment
            .reviews(7)
            .await
            .into_iter()
            .map(|(_, members)| members)
            .collect::<Vec<_>>(),
        [vec![a[0].execution_id, a[1].execution_id]],
        "the generation is recorded once with every member"
    );
    let text = served.to_string();
    for secret in mock.secrets() {
        assert!(!text.contains(&secret), "a credential is never served");
    }
    assert_eq!(
        deployment.frozen(7).await,
        [
            ("a-review".into(), "1.0.0".into(), "1.0.0".into()),
            ("z-review".into(), "1.0.0".into(), "1.0.0".into()),
        ],
        "each pull_request activation binds one Verifier"
    );
    let mut conn = deployment.conn().await;
    let unaccountable: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.verification_queue e
           JOIN wyrd.cards c ON c.card_uid = e.owner_card_uid
           JOIN wyrd.card_declaration_operations o
             ON o.operation_id = c.selection_occurrence
          WHERE e.origin = 'pull_request'
            AND e.sub_principal_id IS DISTINCT FROM o.sub_principal_id",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("authority reads");
    conn.commit().await.expect("read commits");
    assert_eq!(
        unaccountable, 0,
        "each execution acts as the principal that declared the selected policy"
    );

    let title = json!({
        "action": "edited",
        "number": 7,
        "changes": {"title": {"from": "old"}},
        "repository": {"id": REPOSITORY},
        "installation": {"id": INSTALLATION},
    });
    let (status, other) = mock
        .deliver_new(deployment.base(), "pull_request", &title)
        .await
        .expect("delivery sends");
    assert_eq!(status, StatusCode::ACCEPTED);
    let recover = || async {
        deployment
            .server
            .state()
            .github_connections()
            .recover_deliveries()
            .await
            .expect("the delivery log reads")
    };
    mock.lose_answer(&opened);
    assert_eq!(
        recover().await,
        1,
        "only the delivery without a 2xx answer is redelivered"
    );
    assert_eq!(
        mock.delivery_attempts(&opened).last(),
        Some(&(202, true)),
        "the recovered redelivery is answered"
    );
    assert_eq!(
        recover().await,
        0,
        "an answered delivery is not redelivered"
    );
    for _ in 0..2 {
        mock.lose_answer(&opened);
        assert_eq!(recover().await, 1);
    }
    mock.lose_answer(&opened);
    assert_eq!(
        recover().await,
        0,
        "recovery stops after three redeliveries"
    );
    assert_eq!(
        mock.delivery_attempts(&other),
        [(202, false)],
        "an answered delivery is never redelivered"
    );
    assert_eq!(
        mock.redeliver(&opened).await.expect("redelivers"),
        StatusCode::ACCEPTED,
        "a manual redelivery of an admitted delivery is answered"
    );
    assert_eq!(deployment.rows(7).await, a, "replays admit nothing twice");

    let queue = VerifierExecutionQueue::default();
    let mut conn = deployment
        .server
        .tenant_conn_for(deployment.server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let running = queue
        .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 1)
        .await
        .expect("claim runs")
        .pop()
        .expect("A is claimable");
    conn.commit().await.expect("claim commits");

    mock.edit_pull_request(REPOSITORY, 7, |pr| pr.head_sha = "b2".to_owned());
    assert_eq!(
        deployment.send(7, "synchronize").await.0,
        StatusCode::ACCEPTED
    );
    let rows = deployment.rows(7).await;
    assert_eq!(
        summary(&rows),
        [
            ("cancelled", Some("pull_request_superseded"), "a1"),
            ("cancelled", Some("pull_request_superseded"), "a1"),
            ("pending", None, "b2"),
            ("pending", None, "b2"),
        ]
    );
    let mut conn = deployment
        .server
        .tenant_conn_for(deployment.server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let fenced = queue
        .terminate(
            &mut conn,
            running.lease,
            TerminalStatus::Errored,
            &wyrd_spec::verification::VerificationError {
                code: "late".to_owned(),
                message: "the superseded worker finished late".to_owned(),
            },
        )
        .await
        .expect("settlement runs");
    conn.commit().await.expect("settlement commits");
    assert_eq!(
        fenced,
        Settlement::StaleLease,
        "the running worker is fenced"
    );
    let history = deployment.status(a[0].execution_id).await;
    assert_eq!(history["status"], "cancelled");
    assert_eq!(history["error"]["code"], "pull_request_superseded");
    assert_eq!(
        history["pull_request"]["head"]["sha"], "a1",
        "history keeps its pins"
    );

    let edited = json!({
        "action": "edited",
        "number": 7,
        "changes": {"title": {"from": "old"}},
        "repository": {"id": REPOSITORY},
        "installation": {"id": INSTALLATION},
    });
    let (status, _) = mock
        .deliver_new(deployment.base(), "pull_request", &edited)
        .await
        .expect("delivery sends");
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        deployment.rows(7).await.len(),
        4,
        "a metadata edit admits nothing"
    );

    let held = mock.hold_next_pull_request_read();
    let delayed = deployment.spawn_send(7, "synchronize");
    held.arrived().await;
    mock.edit_pull_request(REPOSITORY, 7, |pr| pr.head_sha = "c3".to_owned());
    let newer = deployment.spawn_send(7, "synchronize");
    assert!(
        deployment.waits_on_the_pull_request(&newer).await,
        "the newer delivery waits for the delayed read"
    );
    held.release();
    let (status, _) = delayed.await.expect("joins");
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "the delayed read of the current source owes no new work"
    );
    assert_eq!(newer.await.expect("joins").0, StatusCode::ACCEPTED);
    let rows = deployment.rows(7).await;
    assert_eq!(
        summary(&rows[2..]),
        [
            ("cancelled", Some("pull_request_superseded"), "b2"),
            ("cancelled", Some("pull_request_superseded"), "b2"),
            ("pending", None, "c3"),
            ("pending", None, "c3"),
        ],
        "queued B is replaced by C and the delayed read of B never returns"
    );

    mock.edit_pull_request(REPOSITORY, 7, |pr| pr.draft = true);
    assert_eq!(
        deployment.send(7, "converted_to_draft").await.0,
        StatusCode::ACCEPTED
    );
    let rows = deployment.rows(7).await;
    assert_eq!(
        summary(&rows[4..]),
        [
            ("cancelled", Some("pull_request_draft"), "c3"),
            ("cancelled", Some("pull_request_draft"), "c3"),
        ]
    );
    assert_eq!(
        deployment.send(7, "synchronize").await.0,
        StatusCode::ACCEPTED
    );
    assert_eq!(deployment.rows(7).await.len(), 6, "a draft admits nothing");

    mock.edit_pull_request(REPOSITORY, 7, |pr| pr.draft = false);
    assert_eq!(
        deployment.send(7, "ready_for_review").await.0,
        StatusCode::ACCEPTED
    );
    mock.edit_pull_request(REPOSITORY, 7, |pr| pr.open = false);
    assert_eq!(deployment.send(7, "closed").await.0, StatusCode::ACCEPTED);
    let rows = deployment.rows(7).await;
    assert_eq!(
        summary(&rows[6..]),
        [
            ("cancelled", Some("pull_request_closed"), "c3"),
            ("cancelled", Some("pull_request_closed"), "c3"),
        ],
        "ready admits the same source anew, and close cancels it"
    );

    mock.edit_pull_request(REPOSITORY, 7, |pr| pr.open = true);
    assert_eq!(deployment.send(7, "reopened").await.0, StatusCode::ACCEPTED);
    assert_eq!(
        deployment.rows(7).await.len(),
        10,
        "reopen admits a new generation"
    );
    let removed = json!({
        "action": "removed",
        "installation": {"id": INSTALLATION},
        "repositories_removed": [{"id": REPOSITORY}],
    });
    let status = mock
        .deliver(deployment.base(), "installation_repositories", &removed)
        .await
        .expect("delivery sends");
    assert_eq!(status, StatusCode::ACCEPTED);
    let rows = deployment.rows(7).await;
    assert_eq!(
        summary(&rows[8..]),
        [
            ("cancelled", Some("repository_access_lost"), "c3"),
            ("cancelled", Some("repository_access_lost"), "c3"),
        ]
    );
    assert_eq!(
        summary(&rows[..2]),
        [
            ("cancelled", Some("pull_request_superseded"), "a1"),
            ("cancelled", Some("pull_request_superseded"), "a1"),
        ],
        "access loss keeps settled history"
    );
    // Supersession, draft, close and access loss each record the
    // cancellation as the execution's current status.
    let cancelled: Vec<Uuid> = rows.iter().map(|row| row.execution_id).collect();
    deployment.await_newest(&cancelled, "cancelled").await;

    // None of them wrote a checkpoint: one was claimed and fenced, the rest
    // never ran. Once each scheduling row is gone, its status, cancellation
    // reason, pins and delivery read the same from retained history.
    let pool = deployment
        .server
        .pg_fixture()
        .superuser_pool()
        .expect("fixture exposes a superuser pool");
    for execution in cancelled {
        let before = deployment.status(execution).await;
        let deleted = sqlx::query("DELETE FROM wyrd.verification_queue WHERE execution_id = $1")
            .bind(execution)
            .execute(&pool)
            .await
            .expect("the queue row deletes")
            .rows_affected();
        assert_eq!(deleted, 1, "the terminal scheduling row is removed");
        let retained = deployment.status(execution).await;
        for field in ["status", "error", "pull_request", "github_delivery"] {
            assert_eq!(retained[field], before[field], "{field}: {retained}");
        }
    }
}

/// Forty-one PRs opened at once each admit exactly one execution per
/// binding, every delivery answered only after its admission committed, and
/// the fair queue runs every one to completion with typed status.
///
/// # Panics
/// Panics when a delivery is refused or any PR's fanout differs.
#[tokio::test(flavor = "multi_thread")]
async fn burst_of_forty_one_pull_requests_admits_each_binding_once() {
    let deployment = Deployment::start_with(true).await;
    for number in 1..=41 {
        deployment.mock.set_pull_request(
            REPOSITORY,
            number,
            PullRequest::open(REPOSITORY, "b1", &format!("h{number}")),
        );
    }
    let mut burst = tokio::task::JoinSet::new();
    for number in 1..=41 {
        let payload =
            deployment
                .mock
                .pull_request_event(INSTALLATION, REPOSITORY, number, "opened");
        let mock = deployment.mock.clone();
        let base = deployment.base().to_owned();
        burst.spawn(async move { mock.deliver_new(&base, "pull_request", &payload).await });
    }
    while let Some(answer) = burst.join_next().await {
        let (status, _) = answer.expect("joins").expect("delivery sends");
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    let rows = deployment.settled(1..=41).await;
    assert_eq!(rows.len(), 82, "one execution per binding per PR: {rows:?}");
    for number in 1..=41 {
        let head = format!("h{number}");
        assert_eq!(
            rows.iter().filter(|row| row.head == head).count(),
            2,
            "PR {number}"
        );
    }
    assert!(
        rows.iter().all(|row| row.status == "completed"),
        "every admitted execution progresses to completion: {rows:?}"
    );
    for row in &rows {
        let served = deployment.status(row.execution_id).await;
        assert_eq!(served["status"], "completed");
        assert_eq!(served["pull_request"]["head"]["sha"], row.head);
    }
}

/// Open PR `number` and interrupt its delivery after the generation was
/// reserved and one binding activated, with the rest of the handoff
/// unacknowledged; restart the server and return it with the reserved rows.
///
/// # Panics
/// Panics when the generation is not reserved first or the interrupted
/// delivery is acknowledged.
async fn interrupted(number: u64) -> (Deployment, Vec<Row>) {
    let Deployment {
        mock,
        server,
        jwt: _,
    } = Deployment::start().await;
    mock.set_pull_request(
        REPOSITORY,
        number,
        PullRequest::open(REPOSITORY, "b1", "a1"),
    );
    server.flush_bifrost().await.expect("setup settles");
    let held = server
        .stall_next_bifrost_write_into("bifrost.verification.execution_history")
        .expect("Scribe stalls");
    let payload = mock.pull_request_event(INSTALLATION, REPOSITORY, number, "opened");
    let delivery = {
        let mock = mock.clone();
        let base = server.base_url().expect("bound").to_owned();
        tokio::spawn(async move { mock.deliver_new(&base, "pull_request", &payload).await })
    };
    held.wait_entered().await;
    let deployment = Deployment {
        mock: mock.clone(),
        server,
        jwt: String::new(),
    };
    let reserved = deployment.rows(number).await;
    assert_eq!(
        reserved.len(),
        2,
        "the generation is frozen before the handoff"
    );
    let input = deployment.frozen_input(reserved[0].execution_id).await;
    let mut conn = deployment.conn().await;
    let partial = VerifierExecutionQueue::default()
        .activate_pull_requests(
            &mut conn,
            &[(
                wyrd_spec::ids::ExecutionId::new(reserved[0].execution_id).expect("a v7 id"),
                input,
            )],
        )
        .await
        .expect("activation runs");
    conn.commit().await.expect("activation commits");
    assert_eq!(partial.len(), 1, "one binding of the fanout is already due");
    let restarted = Box::pin(
        deployment
            .server
            .restart_bound(WyrdTestServer::builder().with_github_app_for_test(&mock)),
    )
    .await
    .expect("server restarts");
    held.release();
    let answered = delivery.await.expect("joins");
    assert!(
        !matches!(answered, Ok((StatusCode::ACCEPTED, _))),
        "an interrupted handoff is not acknowledged: {answered:?}"
    );
    let Bootstrap::User { jwt, .. } = restarted
        .bootstrap_user("pull-request-reader", &["editor"])
        .await
        .expect("reader bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let deployment = Deployment {
        mock,
        server: restarted,
        jwt,
    };
    (deployment, reserved)
}

/// A delivery interrupted after its generation was reserved, with one
/// binding already due and the rest of its handoff unacknowledged, is
/// answered with no 2xx; after a restart, failed-delivery recovery
/// redelivers it and completes the same frozen fanout under the same
/// execution IDs, never a second generation or a second run of the due
/// binding, and only then records the generation's review rows.
///
/// # Panics
/// Panics when the interrupted delivery is acknowledged, recovery admits
/// other or duplicate executions, or the generation is not recorded once.
#[tokio::test(flavor = "multi_thread")]
async fn interrupted_handoff_completes_the_same_fanout_after_restart() {
    let (deployment, reserved) = interrupted(9).await;
    let asked = deployment
        .server
        .state()
        .github_connections()
        .recover_deliveries()
        .await
        .expect("the delivery log reads");
    assert_eq!(asked, 1);
    let rows = deployment.rows(9).await;
    assert_eq!(
        rows.iter().map(|row| row.execution_id).collect::<Vec<_>>(),
        reserved
            .iter()
            .map(|row| row.execution_id)
            .collect::<Vec<_>>(),
        "recovery completes the same executions"
    );
    assert_eq!(
        summary(&rows),
        [("pending", None, "a1"), ("pending", None, "a1")],
        "every binding of the frozen fanout is due once"
    );
    for row in &rows {
        let served = deployment.status(row.execution_id).await;
        assert_eq!(served["execution_id"], row.execution_id.to_string());
    }
    assert_eq!(
        deployment
            .reviews(9)
            .await
            .into_iter()
            .map(|(_, members)| members)
            .collect::<Vec<_>>(),
        [sorted(ids(&rows))],
        "the completed replay records the generation once"
    );
}

/// An interrupted delivery whose PR moved to a new head before recovery
/// admits the current source under the selected policy and cancels the
/// interrupted generation, the binding already due included. Only the
/// generation whose handoff completed is recorded in PR history: the
/// superseded one stopped before its rows were staged and no recovery
/// reconstructs them.
///
/// # Panics
/// Panics when recovery completes the stale generation or records other
/// review rows.
#[tokio::test(flavor = "multi_thread")]
async fn recovery_after_a_new_head_admits_the_current_source() {
    let (deployment, reserved) = interrupted(10).await;
    deployment
        .mock
        .edit_pull_request(REPOSITORY, 10, |pr| pr.head_sha = "a2".to_owned());
    assert_eq!(
        deployment
            .server
            .state()
            .github_connections()
            .recover_deliveries()
            .await
            .expect("the delivery log reads"),
        1
    );
    let rows = deployment.rows(10).await;
    assert_eq!(
        rows[..2]
            .iter()
            .map(|row| row.execution_id)
            .collect::<Vec<_>>(),
        reserved
            .iter()
            .map(|row| row.execution_id)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        summary(&rows),
        [
            ("cancelled", Some("pull_request_superseded"), "a1"),
            ("cancelled", Some("pull_request_superseded"), "a1"),
            ("pending", None, "a2"),
            ("pending", None, "a2"),
        ]
    );
    assert_eq!(
        deployment
            .reviews(10)
            .await
            .into_iter()
            .map(|(_, members)| members)
            .collect::<Vec<_>>(),
        [sorted(ids(&rows[2..]))]
    );
}

/// A pull request's review history never holds back its verification:
/// while Scribe holds the generation's review write, the delivery is still
/// answered 2xx with every binding due, the queued executions are claimed
/// and run to completion, and the history lands once the write is
/// released with each row's frozen admission facts, not the executions'
/// later status. Ordinary keyed submissions, spread over every key lane,
/// are admitted and complete meanwhile too.
///
/// # Panics
/// Panics when the held history write delays the answer, activation or
/// execution, an ordinary submission's admission or completion, or the
/// released write does not record the generation as admitted.
#[tokio::test(flavor = "multi_thread")]
async fn held_review_history_never_holds_back_verification() {
    let deployment = Deployment::start_with(true).await;
    deployment
        .mock
        .set_pull_request(REPOSITORY, 12, PullRequest::open(REPOSITORY, "b1", "a1"));
    deployment
        .server
        .flush_bifrost()
        .await
        .expect("setup settles");
    let held = deployment
        .server
        .stall_next_bifrost_write_into(REVIEWS)
        .expect("Scribe stalls");
    let (status, _) = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        deployment.send(12, "opened"),
    )
    .await
    .expect("the held history write does not delay the answer");
    assert_eq!(status, StatusCode::ACCEPTED);
    held.wait_entered().await;
    let rows = deployment.settled(12..=12).await;
    assert_eq!(
        summary(&rows),
        [("completed", None, "a1"), ("completed", None, "a1")],
        "every binding is claimed and runs while its history write is held"
    );
    deployment.submit_while_history_is_held().await;
    held.release();
    assert_eq!(
        deployment
            .reviews(12)
            .await
            .into_iter()
            .map(|(_, members)| members)
            .collect::<Vec<_>>(),
        [sorted(ids(&rows))],
        "the released write records the generation"
    );
    assert_eq!(
        deployment
            .texts(
                &deployment.jwt,
                &format!(
                    "SELECT admission_disposition, COALESCE(refusal_code, '-') \
                       FROM {REVIEWS} WHERE pr_number = 12"
                ),
            )
            .await,
        [["reserved", "-"], ["reserved", "-"]].map(|row| row.map(str::to_owned).to_vec()),
        "rows keep the admission decision, not the completed status"
    );
}

impl Deployment {
    /// Enqueue 64 ordinary keyed submissions of the `a-review` Verifier over
    /// the policy Repository, each under its own Idempotency-Key so they
    /// spread over every submission lane, and wait for each to be admitted
    /// and to complete.
    ///
    /// # Panics
    /// Panics when a submission is not admitted within 30 seconds or its
    /// execution does not complete within a minute.
    async fn submit_while_history_is_held(&self) {
        let mut conn = self.conn().await;
        let verifier: Uuid = sqlx::query_scalar(
            "SELECT card_uid FROM wyrd.cards WHERE kind = 'Verifier' AND name = 'a-review'",
        )
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("the Verifier reads");
        conn.commit().await.expect("read commits");
        let body = json!({
            "verifier_card_uid": verifier,
            "card_uid": self.policy_uid("1.0.0").await,
            "inputs": { "answer": { "kind": "json", "value": "approve" } }
        })
        .to_string();
        let mut executions: Vec<Uuid> = Vec::new();
        for key in 0..64 {
            let request = Request::builder()
                .method(Method::POST)
                .uri("/v1/tenants/test-tenant-1/verification/enqueue")
                .header(header::CONTENT_TYPE, "application/json")
                .header("Idempotency-Key", format!("held-history-{key}"))
                .body(Body::from(body.clone()))
                .expect("request builds");
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                self.server.oneshot_authenticated(&self.jwt, request),
            )
            .await
            .expect("the held history write does not delay an ordinary admission")
            .expect("enqueue responds");
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 1 << 20)
                .await
                .expect("body reads");
            let accepted: Value = serde_json::from_slice(&bytes).expect("response is JSON");
            assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
            executions.push(
                serde_json::from_value(accepted["execution_id"].clone())
                    .expect("execution_id is an ID"),
            );
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_mins(1);
        loop {
            let mut conn = self.conn().await;
            let completed: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM wyrd.verification_queue
                  WHERE execution_id = ANY($1) AND status = 'completed'",
            )
            .bind(&executions)
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("executions read");
            conn.commit().await.expect("read commits");
            if usize::try_from(completed).expect("a count") == executions.len() {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{completed} of {} ordinary executions completed",
                executions.len()
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
}

/// An exhausted ingress `reject` budget settles an open PR's bindings as
/// it does a revoked principal: one errored execution per binding with the
/// typed budget refusal, nothing runnable, and the delivery still answered;
/// once the budget only tracks, the next PR's bindings are admitted.
///
/// # Panics
/// Panics when a delivery is refused, refused work becomes runnable, or a
/// tracked PR's binding is refused.
#[tokio::test(flavor = "multi_thread")]
async fn exhausted_ingress_budget_settles_pull_request_bindings_refused() {
    let deployment = Deployment::start().await;
    let server = &deployment.server;
    let exhaust = |on_exhaustion: &'static str| async move {
        let state = server.state();
        state
            .tenant_policies
            .set_usage_for_test(
                &state.postgres,
                server.data_tenant_id(),
                &serde_json::from_value(serde_json::json!({ "bifrost_ingress": {
                    "period": "calendar_month_utc", "bytes": 10, "on_exhaustion": on_exhaustion,
                } }))
                .expect("valid resource rules"),
                10,
            )
            .await;
    };
    exhaust("reject").await;
    deployment
        .mock
        .set_pull_request(REPOSITORY, 3, PullRequest::open(REPOSITORY, "b1", "a1"));

    assert_eq!(deployment.send(3, "opened").await.0, StatusCode::ACCEPTED);
    let rows = deployment.rows(3).await;
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter().all(|row| row.status == "errored"
            && row.code.as_deref() == Some("WYRD_USAGE_429_BUDGET_EXCEEDED")),
        "{rows:?}"
    );
    let queue = VerifierExecutionQueue::default();
    let mut conn = deployment
        .server
        .tenant_conn_for(deployment.server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    assert!(
        queue
            .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 10)
            .await
            .expect("claim runs")
            .is_empty(),
        "a refusal is not runnable work"
    );
    conn.commit().await.expect("the claim read commits");

    exhaust("allow_and_report").await;
    deployment
        .mock
        .set_pull_request(REPOSITORY, 4, PullRequest::open(REPOSITORY, "b2", "a1"));
    assert_eq!(deployment.send(4, "opened").await.0, StatusCode::ACCEPTED);
    let rows = deployment.rows(4).await;
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter().all(|row| row.status != "errored"),
        "a tracking budget admits: {rows:?}"
    );
}

/// P completed, A running, B pushed: B cancels A and fences its worker, and
/// P's completed results stay as B's usable baseline.
///
/// # Panics
/// Panics when P changes, A survives or its worker can still settle.
#[tokio::test(flavor = "multi_thread")]
async fn completed_baseline_survives_when_a_new_head_supersedes_running_work() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    mock.set_pull_request(REPOSITORY, 8, PullRequest::open(REPOSITORY, "b1", "p0"));
    assert_eq!(deployment.send(8, "opened").await.0, StatusCode::ACCEPTED);
    let queue = VerifierExecutionQueue::default();
    let mut conn = deployment.conn().await;
    for claimed in deployment.claim(2).await {
        let settled = queue
            .complete(
                &mut conn,
                &Completion {
                    lease: claimed.lease,
                    result_id: VerificationResultId::new_v7(),
                    verdict: VerificationVerdict::Passed,
                    summary: "P passes".into(),
                    drift: None,
                    pr_source_extracted: true,
                },
            )
            .await
            .expect("P completes");
        assert_eq!(settled, Settlement::Applied);
    }
    conn.commit().await.expect("P commits");

    mock.edit_pull_request(REPOSITORY, 8, |pr| pr.head_sha = "a1".to_owned());
    assert_eq!(
        deployment.send(8, "synchronize").await.0,
        StatusCode::ACCEPTED
    );
    let running = deployment.claim(2).await;
    assert_eq!(running.len(), 2, "A runs");
    mock.edit_pull_request(REPOSITORY, 8, |pr| pr.head_sha = "b2".to_owned());
    assert_eq!(
        deployment.send(8, "synchronize").await.0,
        StatusCode::ACCEPTED
    );

    assert_eq!(
        summary(&deployment.rows(8).await),
        [
            ("completed", None, "p0"),
            ("completed", None, "p0"),
            ("cancelled", Some("pull_request_superseded"), "a1"),
            ("cancelled", Some("pull_request_superseded"), "a1"),
            ("pending", None, "b2"),
            ("pending", None, "b2"),
        ]
    );
    let mut conn = deployment.conn().await;
    for claimed in running {
        let late = queue
            .complete(
                &mut conn,
                &Completion {
                    lease: claimed.lease,
                    result_id: VerificationResultId::new_v7(),
                    verdict: VerificationVerdict::Passed,
                    summary: "A finished late".into(),
                    drift: None,
                    pr_source_extracted: false,
                },
            )
            .await
            .expect("settlement runs");
        assert_eq!(late, Settlement::StaleLease, "A's worker is fenced");
    }
    conn.commit().await.expect("commits");
}

/// A new head supersedes unfinished work even after the Repository was
/// re-declared binding no Verifier: the re-declaration itself changes
/// nothing, the new head cancels and fences queued and running work,
/// keeps the completed baseline and admits nothing, and the cancelled
/// generation is never replayed as current once Verifiers are bound again.
///
/// # Panics
/// Panics when the empty policy sweeps, leaves older work runnable, admits
/// work, or replays the cancelled generation.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_head_supersedes_work_when_the_policy_binds_nothing() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    mock.set_pull_request(REPOSITORY, 29, PullRequest::open(REPOSITORY, "b1", "p0"));
    assert_eq!(deployment.send(29, "opened").await.0, StatusCode::ACCEPTED);
    let queue = VerifierExecutionQueue::default();
    let mut conn = deployment.conn().await;
    for claimed in deployment.claim(2).await {
        let settled = queue
            .complete(
                &mut conn,
                &Completion {
                    lease: claimed.lease,
                    result_id: VerificationResultId::new_v7(),
                    verdict: VerificationVerdict::Passed,
                    summary: "P passes".into(),
                    drift: None,
                    pr_source_extracted: true,
                },
            )
            .await
            .expect("P completes");
        assert_eq!(settled, Settlement::Applied);
    }
    conn.commit().await.expect("P commits");
    mock.edit_pull_request(REPOSITORY, 29, |pr| pr.head_sha = "a1".to_owned());
    assert_eq!(
        deployment.send(29, "synchronize").await.0,
        StatusCode::ACCEPTED
    );
    let running = deployment.claim(1).await.pop().expect("one of A runs");

    deployment
        .declare(POLICY_EMPTY, "pull-request-policy-empty")
        .await;
    let mut before = deployment.rows(29).await;
    // Which of A's two was claimed first is not part of the contract.
    before[2..].sort_by_key(|row| row.status == "pending");
    assert_eq!(
        summary(&before),
        [
            ("completed", None, "p0"),
            ("completed", None, "p0"),
            ("running", None, "a1"),
            ("pending", None, "a1"),
        ],
        "selecting the empty policy sweeps nothing"
    );

    mock.edit_pull_request(REPOSITORY, 29, |pr| pr.head_sha = "b2".to_owned());
    assert_eq!(
        deployment.send(29, "synchronize").await.0,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        summary(&deployment.rows(29).await),
        [
            ("completed", None, "p0"),
            ("completed", None, "p0"),
            ("cancelled", Some("pull_request_superseded"), "a1"),
            ("cancelled", Some("pull_request_superseded"), "a1"),
        ],
        "the new head cancels A, keeps P and admits nothing"
    );
    let mut conn = deployment.conn().await;
    let late = queue
        .complete(
            &mut conn,
            &Completion {
                lease: running.lease,
                result_id: VerificationResultId::new_v7(),
                verdict: VerificationVerdict::Passed,
                summary: "A finished late".into(),
                drift: None,
                pr_source_extracted: false,
            },
        )
        .await
        .expect("settlement runs");
    conn.commit().await.expect("commits");
    assert_eq!(late, Settlement::StaleLease, "A's worker is fenced");

    deployment
        .declare(POLICY_RESTORED, "pull-request-policy-restored")
        .await;
    mock.edit_pull_request(REPOSITORY, 29, |pr| pr.head_sha = "a1".to_owned());
    assert_eq!(
        deployment.send(29, "synchronize").await.0,
        StatusCode::ACCEPTED
    );
    let rows = deployment.rows(29).await;
    assert_eq!(
        summary(&rows[4..]),
        [("pending", None, "a1"), ("pending", None, "a1")],
        "returning to A admits a new generation instead of replaying the cancelled one"
    );
    assert!(
        rows[4..].iter().all(|row| before
            .iter()
            .all(|old| old.execution_id != row.execution_id)),
        "the new generation has new executions"
    );
}

/// Re-declaring the Repository changes only later admissions: an open PR's
/// accepted executions stay, a redelivery of its delivery keeps the first
/// policy and IDs, and only a new source generation uses the new policy.
///
/// # Panics
/// Panics when the re-declaration sweeps or resamples accepted work.
#[tokio::test(flavor = "multi_thread")]
async fn policy_reselection_affects_only_later_admissions() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    mock.set_pull_request(REPOSITORY, 5, PullRequest::open(REPOSITORY, "b1", "a1"));
    let (_, opened) = deployment.send(5, "opened").await;
    let first = deployment.rows(5).await;
    assert_eq!(first.len(), 2);

    deployment
        .declare(POLICY_V2, "pull-request-policy-v2")
        .await;
    assert_eq!(
        deployment.rows(5).await,
        first,
        "selection sweeps no open PR"
    );
    assert_eq!(
        mock.redeliver(&opened).await.expect("redelivers"),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        deployment.rows(5).await,
        first,
        "a redelivery keeps the first policy and IDs"
    );

    mock.edit_pull_request(REPOSITORY, 5, |pr| pr.head_sha = "b2".to_owned());
    assert_eq!(
        deployment.send(5, "synchronize").await.0,
        StatusCode::ACCEPTED
    );
    let rows = deployment.rows(5).await;
    assert_eq!(
        summary(&rows[2..]),
        [("pending", None, "b2")],
        "the new generation uses the new policy's one binding"
    );
    assert_eq!(
        deployment.frozen(5).await,
        [
            ("a-review".into(), "1.0.0".into(), "1.0.0".into()),
            ("z-review".into(), "1.0.0".into(), "1.0.0".into()),
            ("a-review".into(), "1.0.0".into(), "1.0.1".into()),
        ],
        "each generation freezes the policy selected when it was admitted"
    );

    mock.edit_pull_request(REPOSITORY, 5, |pr| pr.base_ref = "release".to_owned());
    let retargeted = json!({
        "action": "edited",
        "number": 5,
        "changes": {"base": {"ref": {"from": "main"}}},
        "repository": {"id": REPOSITORY},
        "installation": {"id": INSTALLATION},
    });
    let (status, _) = mock
        .deliver_new(deployment.base(), "pull_request", &retargeted)
        .await
        .expect("delivery sends");
    assert_eq!(status, StatusCode::ACCEPTED);
    let rows = deployment.rows(5).await;
    assert_eq!(
        summary(&rows[2..]),
        [
            ("cancelled", Some("pull_request_superseded"), "b2"),
            ("pending", None, "b2"),
        ],
        "a base branch change at the same head is a new generation"
    );
    let served = deployment.status(rows[3].execution_id).await;
    assert_eq!(served["pull_request"]["base"]["ref"], "release");
}

/// Installation suspension and disconnect cancel unfinished PR work with
/// `repository_access_lost`; unsigned and mis-signed deliveries, draft PRs
/// and unselected repositories admit nothing.
///
/// # Panics
/// Panics when ineligible work is admitted or access loss leaves it due.
#[tokio::test(flavor = "multi_thread")]
async fn suspension_disconnect_and_ineligible_pull_requests_owe_no_work() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    let mut draft = PullRequest::open(REPOSITORY, "b1", "d1");
    draft.draft = true;
    mock.set_pull_request(REPOSITORY, 12, draft);
    assert_eq!(deployment.send(12, "opened").await.0, StatusCode::ACCEPTED);
    assert!(
        deployment.rows(12).await.is_empty(),
        "a draft admits nothing"
    );
    mock.set_pull_request(UNSELECTED, 13, PullRequest::open(UNSELECTED, "b1", "u1"));
    let payload = mock.pull_request_event(INSTALLATION, UNSELECTED, 13, "opened");
    let (status, _) = mock
        .deliver_new(deployment.base(), "pull_request", &payload)
        .await
        .expect("delivery sends");
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(
        deployment.rows(13).await.is_empty(),
        "an unselected repository admits nothing"
    );

    mock.add_installation(999, &[(5151, "elsewhere/repo")]);
    mock.set_pull_request(5151, 15, PullRequest::open(5151, "b1", "e1"));
    let payload = mock.pull_request_event(999, 5151, 15, "opened");
    let (status, _) = mock
        .deliver_new(deployment.base(), "pull_request", &payload)
        .await
        .expect("delivery sends");
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(
        deployment.rows(15).await.is_empty(),
        "an installation no tenant connected admits nothing"
    );

    mock.set_pull_request(REPOSITORY, 14, PullRequest::open(REPOSITORY, "b1", "s1"));
    let payload = mock.pull_request_event(INSTALLATION, REPOSITORY, 14, "opened");
    for signature in [None, Some("sha256=00")] {
        let status = mock
            .deliver_with_signature(deployment.base(), "pull_request", &payload, signature)
            .await
            .expect("delivery sends");
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{signature:?}");
    }
    assert!(
        deployment.rows(14).await.is_empty(),
        "an unsigned or mis-signed delivery admits nothing"
    );

    mock.set_pull_request(REPOSITORY, 11, PullRequest::open(REPOSITORY, "b1", "a1"));
    assert_eq!(deployment.send(11, "opened").await.0, StatusCode::ACCEPTED);
    let event = |action: &str| json!({"action": action, "installation": {"id": INSTALLATION}});
    mock.set_suspended(INSTALLATION, true);
    let status = mock
        .deliver(deployment.base(), "installation", &event("suspend"))
        .await
        .expect("delivery sends");
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        summary(&deployment.rows(11).await),
        [
            ("cancelled", Some("repository_access_lost"), "a1"),
            ("cancelled", Some("repository_access_lost"), "a1"),
        ]
    );
    mock.set_suspended(INSTALLATION, false);
    mock.deliver(deployment.base(), "installation", &event("unsuspend"))
        .await
        .expect("delivery sends");
    mock.edit_pull_request(REPOSITORY, 11, |pr| pr.head_sha = "b2".to_owned());
    assert_eq!(
        deployment.send(11, "synchronize").await.0,
        StatusCode::ACCEPTED
    );
    assert_eq!(deployment.rows(11).await.len(), 4, "unsuspend admits again");

    let Bootstrap::User { jwt, .. } = deployment
        .server
        .bootstrap_user("pull-request-admin", &["admin"])
        .await
        .expect("admin bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let disconnected = deployment
        .server
        .oneshot_authenticated(
            &jwt,
            Request::delete("/v1/tenants/test-tenant-1/integrations/github")
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("disconnect responds");
    assert_eq!(disconnected.status(), StatusCode::OK);
    assert_eq!(
        summary(&deployment.rows(11).await[2..]),
        [
            ("cancelled", Some("repository_access_lost"), "b2"),
            ("cancelled", Some("repository_access_lost"), "b2"),
        ]
    );
}

/// Uninstalling the App cancels the connected tenant's unfinished PR work
/// with `repository_access_lost`.
///
/// # Panics
/// Panics when the uninstall leaves PR work due.
#[tokio::test(flavor = "multi_thread")]
async fn uninstalling_the_app_cancels_unfinished_pull_request_work() {
    let deployment = Deployment::start().await;
    deployment
        .mock
        .set_pull_request(REPOSITORY, 16, PullRequest::open(REPOSITORY, "b1", "a1"));
    assert_eq!(deployment.send(16, "opened").await.0, StatusCode::ACCEPTED);
    let deleted = json!({"action": "deleted", "installation": {"id": INSTALLATION}});
    let status = deployment
        .mock
        .deliver(deployment.base(), "installation", &deleted)
        .await
        .expect("delivery sends");
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        summary(&deployment.rows(16).await),
        [
            ("cancelled", Some("repository_access_lost"), "a1"),
            ("cancelled", Some("repository_access_lost"), "a1"),
        ]
    );
}

/// Close fences a running execution as well as queued ones; the close waits
/// for an observation taken before it, which cannot admit afterwards; a failed GitHub read,
/// whether GitHub is unavailable or rate-limits the read with a 403, is not
/// acknowledged and its redelivery admits exactly once.
///
/// # Panics
/// Panics when deactivated work can still settle, an outdated observation
/// admits, or a failed read is acknowledged or lost.
#[tokio::test(flavor = "multi_thread")]
async fn close_fences_running_work_and_failed_reads_stay_retryable() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    mock.set_pull_request(REPOSITORY, 17, PullRequest::open(REPOSITORY, "b1", "a1"));
    assert_eq!(deployment.send(17, "opened").await.0, StatusCode::ACCEPTED);
    let running = deployment.claim(1).await.pop().expect("one runs");

    let held = mock.hold_next_pull_request_read();
    let delayed = deployment.spawn_send(17, "synchronize");
    held.arrived().await;
    mock.edit_pull_request(REPOSITORY, 17, |pr| pr.open = false);
    let close = deployment.spawn_send(17, "closed");
    assert!(
        deployment.waits_on_the_pull_request(&close).await,
        "the close waits for the delayed read"
    );
    held.release();
    assert_eq!(delayed.await.expect("joins").0, StatusCode::ACCEPTED);
    assert_eq!(close.await.expect("joins").0, StatusCode::ACCEPTED);
    assert_eq!(
        summary(&deployment.rows(17).await),
        [
            ("cancelled", Some("pull_request_closed"), "a1"),
            ("cancelled", Some("pull_request_closed"), "a1"),
        ],
        "the running and the queued execution end, and the open state read \
         before the close admits nothing"
    );
    let mut conn = deployment.conn().await;
    let late = VerifierExecutionQueue::default()
        .complete(
            &mut conn,
            &Completion {
                lease: running.lease,
                result_id: VerificationResultId::new_v7(),
                verdict: VerificationVerdict::Passed,
                summary: "finished after the close".into(),
                drift: None,
                pr_source_extracted: false,
            },
        )
        .await
        .expect("settlement runs");
    conn.commit().await.expect("commits");
    assert_eq!(late, Settlement::StaleLease, "the running worker is fenced");

    for (number, failure) in [(18, StatusCode::BAD_GATEWAY), (26, StatusCode::FORBIDDEN)] {
        mock.set_pull_request(
            REPOSITORY,
            number,
            PullRequest::open(REPOSITORY, "b1", "f1"),
        );
        mock.fail_next_pull_request_read(failure);
        let (status, failed) = deployment.send(number, "opened").await;
        assert!(
            !status.is_success(),
            "a source GitHub answered {failure} for is not acknowledged: {status}"
        );
        assert!(deployment.rows(number).await.is_empty());
        assert_eq!(
            mock.redeliver(&failed).await.expect("redelivers"),
            StatusCode::ACCEPTED
        );
        assert_eq!(
            summary(&deployment.rows(number).await),
            [("pending", None, "f1"), ("pending", None, "f1")],
            "the redelivery after {failure} admits once GitHub answers"
        );
    }
}

/// A delivery admits only into the tenant connected to its installation:
/// another tenant's installation reaching the same repository owes the
/// first tenant nothing, and the first tenant's delivery writes nothing in
/// the other.
///
/// # Panics
/// Panics when a delivery admits work into a tenant not connected to it.
#[tokio::test(flavor = "multi_thread")]
async fn deliveries_admit_only_into_the_connected_tenant() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    let other = deployment
        .server
        .seed_tenant("other-tenant")
        .await
        .expect("second tenant seeds");
    mock.add_installation(202, &[(REPOSITORY, "acme/policy")]);
    mock.add_user("octo", &[INSTALLATION, 202]);
    mock.install_target(202);
    install(
        &deployment.server,
        mock,
        other,
        "other-tenant",
        "github_admin",
    )
    .await;
    mock.set_pull_request(REPOSITORY, 19, PullRequest::open(REPOSITORY, "b1", "t1"));

    let payload = mock.pull_request_event(202, REPOSITORY, 19, "opened");
    let (status, _) = mock
        .deliver_new(deployment.base(), "pull_request", &payload)
        .await
        .expect("delivery sends");
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(
        deployment.rows(19).await.is_empty(),
        "the other tenant's installation admits nothing here"
    );

    assert_eq!(deployment.send(19, "opened").await.0, StatusCode::ACCEPTED);
    assert_eq!(deployment.rows(19).await.len(), 2);
    let mut conn = deployment
        .server
        .tenant_conn_for(other)
        .await
        .expect("tenant connection opens");
    let foreign: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.verification_queue WHERE origin = 'pull_request'",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("count reads");
    conn.commit().await.expect("read commits");
    assert_eq!(foreign, 0, "nothing is admitted into the other tenant");
}

/// Failed-delivery recovery stops at shutdown even while GitHub has not
/// answered its delivery log read, and asks for no redelivery afterwards.
///
/// The worker must join well inside GitHub's ten-second request deadline,
/// which would otherwise end the held read and let a stalled scan look
/// like a prompt stop.
///
/// # Panics
/// Panics when the worker outlives its shutdown or redelivers after it.
#[tokio::test(flavor = "multi_thread")]
async fn delivery_recovery_yields_to_shutdown_mid_scan() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    mock.set_pull_request(REPOSITORY, 27, PullRequest::open(REPOSITORY, "b1", "s1"));
    let (status, failed) = deployment.send(27, "opened").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    mock.lose_answer(&failed);

    let shutdown = tokio_util::sync::CancellationToken::new();
    let held = mock.hold_next_delivery_log_read();
    let worker = deployment
        .server
        .state()
        .github_connections()
        .run_delivery_recovery(shutdown.clone());
    let stop = async {
        held.arrived().await;
        shutdown.cancel();
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(worker, stop)
    })
    .await
    .expect("the worker stops while GitHub still holds its read");
    held.release();
    assert_eq!(
        mock.delivery_attempts(&failed),
        [(0, false)],
        "no redelivery is asked for after shutdown"
    );
}

/// A close of a PR with no work yet is never undone by an open read begun
/// before it: the close waits while that read is outstanding, then cancels
/// what it admitted.
///
/// # Panics
/// Panics when the earlier read leaves work due or the close does not wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_close_waits_for_an_earlier_open_read() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    mock.set_pull_request(REPOSITORY, 20, PullRequest::open(REPOSITORY, "b1", "o1"));
    let held = mock.hold_next_pull_request_read();
    let open = deployment.spawn_send(20, "opened");
    held.arrived().await;
    mock.edit_pull_request(REPOSITORY, 20, |pr| pr.open = false);
    let close = deployment.spawn_send(20, "closed");
    let waited = deployment.waits_on_the_pull_request(&close).await;
    held.release();
    assert_eq!(open.await.expect("joins").0, StatusCode::ACCEPTED);
    assert_eq!(close.await.expect("joins").0, StatusCode::ACCEPTED);
    assert_eq!(
        summary(&deployment.rows(20).await),
        [
            ("cancelled", Some("pull_request_closed"), "o1"),
            ("cancelled", Some("pull_request_closed"), "o1"),
        ],
        "the open read before the close cannot admit after it"
    );
    assert!(waited, "the close waits for the outstanding read");
}

/// A replay of the current source is never undone by a read of an
/// intermediate source begun before it: the source GitHub shows last stays
/// under review.
///
/// # Panics
/// Panics when the intermediate source ends up under review or the replay
/// does not wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_replay_waits_for_an_earlier_intermediate_read() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    mock.set_pull_request(REPOSITORY, 21, PullRequest::open(REPOSITORY, "b1", "a1"));
    assert_eq!(deployment.send(21, "opened").await.0, StatusCode::ACCEPTED);
    mock.edit_pull_request(REPOSITORY, 21, |pr| pr.head_sha = "b1".to_owned());
    let held = mock.hold_next_pull_request_read();
    let intermediate = deployment.spawn_send(21, "synchronize");
    held.arrived().await;
    mock.edit_pull_request(REPOSITORY, 21, |pr| pr.head_sha = "a1".to_owned());
    let replay = deployment.spawn_send(21, "synchronize");
    let waited = deployment.waits_on_the_pull_request(&replay).await;
    held.release();
    assert_eq!(intermediate.await.expect("joins").0, StatusCode::ACCEPTED);
    assert_eq!(replay.await.expect("joins").0, StatusCode::ACCEPTED);
    let rows = deployment.rows(21).await;
    let due: Vec<_> = summary(&rows)
        .into_iter()
        .filter(|(status, _, _)| *status == "pending")
        .collect();
    assert_eq!(
        due,
        [("pending", None, "a1"), ("pending", None, "a1")],
        "the source GitHub shows last is the one under review"
    );
    assert!(waited, "the replay waits for the outstanding read");
}

/// A repeated draft conversion is never undone by a ready read begun before
/// it, although the draft finds nothing left to cancel when it is decided.
///
/// # Panics
/// Panics when the ready read leaves work due or the draft does not wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_draft_waits_for_an_earlier_ready_read() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    mock.set_pull_request(REPOSITORY, 22, PullRequest::open(REPOSITORY, "b1", "a1"));
    assert_eq!(deployment.send(22, "opened").await.0, StatusCode::ACCEPTED);
    mock.edit_pull_request(REPOSITORY, 22, |pr| pr.draft = true);
    assert_eq!(
        deployment.send(22, "converted_to_draft").await.0,
        StatusCode::ACCEPTED
    );
    mock.edit_pull_request(REPOSITORY, 22, |pr| {
        pr.draft = false;
        pr.head_sha = "c1".to_owned();
    });
    let held = mock.hold_next_pull_request_read();
    let ready = deployment.spawn_send(22, "ready_for_review");
    held.arrived().await;
    mock.edit_pull_request(REPOSITORY, 22, |pr| pr.draft = true);
    let draft = deployment.spawn_send(22, "converted_to_draft");
    let waited = deployment.waits_on_the_pull_request(&draft).await;
    held.release();
    assert_eq!(ready.await.expect("joins").0, StatusCode::ACCEPTED);
    assert_eq!(draft.await.expect("joins").0, StatusCode::ACCEPTED);
    assert_eq!(
        summary(&deployment.rows(22).await),
        [
            ("cancelled", Some("pull_request_draft"), "a1"),
            ("cancelled", Some("pull_request_draft"), "a1"),
            ("cancelled", Some("pull_request_draft"), "c1"),
            ("cancelled", Some("pull_request_draft"), "c1"),
        ],
        "the ready read before the second draft leaves nothing due"
    );
    assert!(waited, "the second draft waits for the outstanding read");
}

/// Hold GitHub's answer to the open read of PR `number` at `head` and
/// deliver it on its own task.
///
/// # Panics
/// Panics as [`Deployment::spawn_send`] does.
fn read_held(
    deployment: &Deployment,
    number: u64,
    head: &str,
) -> (
    wyrd_testing::github::HeldAnswer,
    tokio::task::JoinHandle<(StatusCode, String)>,
) {
    let mock = &deployment.mock;
    mock.set_pull_request(
        REPOSITORY,
        number,
        PullRequest::open(REPOSITORY, "b1", head),
    );
    let held = mock.hold_next_pull_request_read();
    (held, deployment.spawn_send(number, "opened"))
}

/// `action` on installation 101 as GitHub delivers it.
fn installation_event(action: &str) -> Value {
    json!({"action": action, "installation": {"id": INSTALLATION}})
}

/// A suspension committed while GitHub answers a PR read leaves the delayed
/// delivery nothing to admit.
///
/// # Panics
/// Panics when the delayed read admits work.
#[tokio::test(flavor = "multi_thread")]
async fn a_suspension_during_a_pull_request_read_admits_nothing() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    let (held, delayed) = read_held(&deployment, 23, "s1");
    held.arrived().await;
    mock.set_suspended(INSTALLATION, true);
    let status = mock
        .deliver(
            deployment.base(),
            "installation",
            &installation_event("suspend"),
        )
        .await
        .expect("delivery sends");
    assert_eq!(status, StatusCode::ACCEPTED);
    held.release();
    delayed.await.expect("joins");
    assert!(
        deployment.rows(23).await.is_empty(),
        "a read begun before the suspension admits nothing"
    );
}

/// Disconnecting the GitHub integration in Wyrd while GitHub answers a PR
/// read leaves the delayed delivery nothing to admit.
///
/// # Panics
/// Panics when the delayed read admits work.
#[tokio::test(flavor = "multi_thread")]
async fn a_disconnect_during_a_pull_request_read_admits_nothing() {
    let deployment = Deployment::start().await;
    let (held, delayed) = read_held(&deployment, 28, "d1");
    held.arrived().await;
    let Bootstrap::User { jwt, .. } = deployment
        .server
        .bootstrap_user("pull-request-admin", &["admin"])
        .await
        .expect("admin bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let disconnected = deployment
        .server
        .oneshot_authenticated(
            &jwt,
            Request::delete("/v1/tenants/test-tenant-1/integrations/github")
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("disconnect responds");
    assert_eq!(disconnected.status(), StatusCode::OK);
    held.release();
    delayed.await.expect("joins");
    assert!(
        deployment.rows(28).await.is_empty(),
        "a read begun before the disconnect admits nothing"
    );
}

/// Uninstalling and reconnecting the App while GitHub answers a PR read
/// leaves the delayed delivery nothing to admit under the new connection,
/// while a delivery after the reconnect admits as usual.
///
/// # Panics
/// Panics when the delayed read admits work, or a later delivery does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_reconnect_during_a_pull_request_read_admits_nothing_for_the_old_connection() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    let (held, delayed) = read_held(&deployment, 24, "u1");
    held.arrived().await;
    let status = mock
        .deliver(
            deployment.base(),
            "installation",
            &installation_event("deleted"),
        )
        .await
        .expect("delivery sends");
    assert_eq!(status, StatusCode::ACCEPTED);
    install(
        &deployment.server,
        mock,
        deployment.server.data_tenant_id(),
        deployment.server.pg_fixture().tenant_slug(),
        "github_reconnecting_admin",
    )
    .await;
    held.release();
    delayed.await.expect("joins");
    assert!(
        deployment.rows(24).await.is_empty(),
        "a read begun under the uninstalled connection admits nothing under the new one"
    );
    assert_eq!(deployment.send(24, "opened").await.0, StatusCode::ACCEPTED);
    assert_eq!(
        summary(&deployment.rows(24).await),
        [("pending", None, "u1"), ("pending", None, "u1")],
        "a delivery after the reconnect admits"
    );
}

/// Removing the repository from the installation while GitHub answers a PR
/// read leaves the delayed delivery nothing to admit.
///
/// # Panics
/// Panics when the delayed read admits work.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_removal_during_a_pull_request_read_admits_nothing() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    let (held, delayed) = read_held(&deployment, 25, "r1");
    held.arrived().await;
    let removed = json!({
        "action": "removed",
        "installation": {"id": INSTALLATION},
        "repositories_removed": [{"id": REPOSITORY}],
    });
    let status = mock
        .deliver(deployment.base(), "installation_repositories", &removed)
        .await
        .expect("delivery sends");
    assert_eq!(status, StatusCode::ACCEPTED);
    held.release();
    delayed.await.expect("joins");
    assert!(
        deployment.rows(25).await.is_empty(),
        "a read begun before the repository was removed admits nothing"
    );
}

/// The status code of `GET uri` as the caller holding `jwt`.
///
/// # Panics
/// Panics when the request cannot be served.
pub(crate) async fn read_as(deployment: &Deployment, jwt: &str, uri: &str) -> (StatusCode, Value) {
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

/// Inspecting a PR execution, and its sibling progress read, needs
/// `executions:read` on its trusted parent, the Repository: the same grant
/// on the shared Verifier reads it as unknown, also once the queue row is gone and
/// only the accepted state remains. Then a role reading only that
/// Repository's executions reads the same PR source, result and delivery
/// until it is revoked, which refuses it within the authority propagation
/// bound without naming the execution, and another tenant's administrator
/// reads it as unknown.
///
/// # Panics
/// Panics when a caller reading only the Verifier reads a PR execution, or
/// one reading the Repository is refused.
#[tokio::test(flavor = "multi_thread")]
async fn pull_request_inspection_requires_repository_read() {
    use wyrd_runtime::Permission;

    let deployment = Deployment::start_with(true).await;
    let server = &deployment.server;
    deployment
        .mock
        .set_pull_request(REPOSITORY, 30, PullRequest::open(REPOSITORY, "b1", "i1"));
    assert_eq!(deployment.send(30, "opened").await.0, StatusCode::ACCEPTED);
    let execution = deployment.settled(30..=30).await[0].execution_id;
    let verifier = {
        let mut conn = deployment.conn().await;
        let (uid,): (Uuid,) = sqlx::query_as(
            "SELECT verifier_card_uid FROM wyrd.verification_queue WHERE execution_id = $1",
        )
        .bind(execution)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("execution reads");
        let uid = wyrd_spec::ids::CardUid::from_uuid(uid).expect("card uid");
        let mut scopes =
            wyrd_sql::queries::cards::card_scopes(&mut conn, std::slice::from_ref(&uid))
                .await
                .expect("scope reads");
        conn.commit().await.expect("read commits");
        scopes.remove(&uid).expect("the Verifier is registered")
    };
    server
        .seed_role("pr_verifier_only", &[Permission::executions_read(verifier)])
        .await
        .expect("role seeds");
    server
        .seed_role(
            "pr_verifier_and_repository",
            &[Permission::executions_read_any(), Permission::card_read()],
        )
        .await
        .expect("role seeds");
    let jwt = |name: &'static str, role: &'static str| async move {
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user(name, &[role])
            .await
            .expect("reader bootstraps")
        else {
            panic!("user bootstrap returned a non-user principal");
        };
        jwt
    };
    let verifier_only = jwt("pr-verifier-only", "pr_verifier_only").await;
    let both = jwt("pr-verifier-and-repository", "pr_verifier_and_repository").await;
    let status = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");
    let invocations = format!("{status}/invocations");

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_mins(1);
    loop {
        let (code, body) = read_as(&deployment, &both, &status).await;
        if code == StatusCode::OK && !body["result"].is_null() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the result never became visible"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    for uri in [&status, &invocations] {
        // Without the Repository parent the execution reads as unknown.
        let (code, body) = read_as(&deployment, &verifier_only, uri).await;
        assert_eq!(code, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_eq!(body["code"], "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND");
        assert_eq!(
            read_as(&deployment, &both, uri).await.0,
            StatusCode::OK,
            "{uri}"
        );
    }

    // Cleanup removes a row only once its last version is published.
    server
        .flush_bifrost()
        .await
        .expect("the execution publishes");
    let mut conn = deployment.conn().await;
    let deleted = sqlx::query("DELETE FROM wyrd.verification_queue WHERE execution_id = $1")
        .bind(execution)
        .execute(&mut **conn.transaction())
        .await
        .expect("the queue row deletes")
        .rows_affected();
    conn.commit().await.expect("delete commits");
    assert_eq!(deleted, 1);
    let (code, body) = read_as(&deployment, &verifier_only, &status).await;
    assert_eq!(
        code,
        StatusCode::NOT_FOUND,
        "retained PR state still needs repository read: {body}"
    );
    let (code, body) = read_as(&deployment, &both, &status).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["pull_request"]["number"], 30, "{body}");

    // A custom role reading only executions of this Repository, with no
    // Verifier definition or GitHub configuration grant, reads the same
    // retained PR execution until its grant is revoked; another tenant's
    // administrator learns nothing.
    let repository = {
        let uid: wyrd_spec::ids::CardUid =
            serde_json::from_value(body["result"]["subject"]["uid"].clone())
                .expect("the subject is the exact Repository");
        let mut conn = deployment.conn().await;
        let mut scopes =
            wyrd_sql::queries::cards::card_scopes(&mut conn, std::slice::from_ref(&uid))
                .await
                .expect("scope reads");
        conn.commit().await.expect("read commits");
        scopes.remove(&uid).expect("the Repository is registered")
    };
    server
        .seed_role(
            "pr_repository_only",
            &[Permission::executions_read(repository)],
        )
        .await
        .expect("role seeds");
    let principal = server
        .bootstrap_user("pr-repository-reader", &[])
        .await
        .expect("reader bootstraps");
    // A direct grant, which revocation removes; provider-sourced bindings
    // belong to the provider projection.
    server
        .grant_role(&principal, "pr_repository_only")
        .await
        .expect("the role is granted");
    let Bootstrap::User { jwt: reader, .. } = &principal else {
        panic!("user bootstrap returned a non-user principal");
    };
    let granted = wyrd_testing::principal::within_propagation(&StatusCode::OK, || async {
        read_as(&deployment, reader, &status).await.0
    })
    .await;
    assert_eq!(granted, StatusCode::OK, "the granted reader reads it");
    let (_, scoped) = read_as(&deployment, reader, &status).await;
    for field in ["status", "pull_request", "result", "github_delivery"] {
        assert_eq!(scoped[field], body[field], "{field}: {scoped}");
    }
    server
        .revoke_role(&principal, "pr_repository_only")
        .await
        .expect("the role is revoked");
    // The revocation reaches the existing bearer through the authority
    // cache's notification, within its propagation bound. With no
    // executions grant left the route itself refuses, naming no execution.
    let refused = wyrd_testing::principal::within_propagation(&StatusCode::FORBIDDEN, || async {
        read_as(&deployment, reader, &status).await.0
    })
    .await;
    assert_eq!(
        refused,
        StatusCode::FORBIDDEN,
        "the revoked reader is refused"
    );
    let (_, body) = read_as(&deployment, reader, &status).await;
    assert_eq!(body["code"], "WYRD_PERMISSION_403_DENIED_RBAC", "{body}");

    let foreign = server
        .seed_tenant("pr-foreign")
        .await
        .expect("another tenant seeds");
    let Bootstrap::User { jwt: foreign, .. } = server
        .bootstrap_user_in_tenant(foreign, "pr-foreign-admin", &["admin"])
        .await
        .expect("foreign admin bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let elsewhere = status.replacen("/test-tenant-1/", "/pr-foreign/", 1);
    let (code, body) = read_as(&deployment, &foreign, &elsewhere).await;
    assert_eq!(code, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND");
}

/// A verification runtime a journey runs only while it waits for what the
/// runtime publishes.
struct Publishing {
    /// Stops it.
    stop: tokio_util::sync::CancellationToken,
    /// Its task.
    task: tokio::task::JoinHandle<()>,
}

impl Publishing {
    /// Stop the runtime and wait until its claims have ended.
    ///
    /// # Panics
    /// Panics when the runtime panicked.
    async fn stop(self) {
        self.stop.cancel();
        self.task.await.expect("the runtime stops");
    }
}

/// One recorded review generation of a PR, as an authorized SDK Bifrost
/// query returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Generation {
    /// The generation's opaque identity.
    pub(crate) id: String,
    /// Its PostgreSQL observation time, as text that orders chronologically.
    pub(crate) observed_at: String,
    /// Its frozen member executions, in id order.
    pub(crate) members: Vec<Uuid>,
}

/// One PR execution's retained input record, as an authorized SDK Bifrost
/// query returns it.
#[derive(Debug, Clone, serde::Deserialize)]
pub(crate) struct Retained {
    /// The execution.
    pub(crate) execution_id: Uuid,
    /// The Repository Card version whose binding admitted it.
    pub(crate) workload_card_uid: Option<String>,
    /// Its frozen PR pins.
    pub(crate) inputs: Value,
    /// When its generation observed the pull request, as text that orders
    /// chronologically.
    pub(crate) recorded_at: String,
}

impl Deployment {
    /// Every retained `pull_request` input record of PR `number`, read as
    /// `jwt` through the SDK's Bifrost query once at least `count` are
    /// visible. An input is published with its execution, so the runtime runs
    /// until then.
    ///
    /// # Panics
    /// Panics when the query fails or fewer than `count` are visible after
    /// ten seconds.
    pub(crate) async fn retained_as(&self, jwt: &str, number: u64, count: usize) -> Vec<Retained> {
        let publishing = self.publishing();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let rows = self
                .history_as(jwt, number, "TRUE")
                .await
                .expect("retained inputs query");
            if rows.len() >= count {
                publishing.stop().await;
                return rows;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "only {} of {count} members retained: {rows:?}",
                rows.len()
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// The retained `pull_request` input records of PR `number` matching
    /// the SQL `predicate`, read once as `jwt` through the SDK's Bifrost
    /// query.
    ///
    /// # Errors
    /// Returns the query's refusal, such as a caller lacking the table.
    pub(crate) async fn history_as(
        &self,
        jwt: &str,
        number: u64,
        predicate: &str,
    ) -> Result<Vec<Retained>, wyrd_client::bifrost::BifrostClientError> {
        let rows: Vec<Retained> = Bifrost::query_only(&client(self.base(), jwt))
            .sql_as(
                &format!(
                    "SELECT execution_id, workload_card_uid, inputs, \
                            CAST(admission_at AS VARCHAR) AS recorded_at \
                       FROM bifrost.verification.execution_history \
                      WHERE kind = 'input' AND origin = 'pull_request' AND ({predicate}) ORDER BY execution_id"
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
    pub(crate) async fn policy_uid(&self, version: &str) -> String {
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
}

/// Assert `retained` holds one input for each of `rows`' executions that was
/// not refused, each under the selected `policy`, and that PR `number`'s
/// newest recorded generation froze every member, refused ones included.
///
/// # Panics
/// Panics when an input is missing, duplicated or a refused member's, or the
/// generation names other membership.
async fn assert_complete(
    deployment: &Deployment,
    number: u64,
    retained: &[Retained],
    rows: &[Row],
    policy: &str,
) {
    let mut ids: Vec<Uuid> = retained.iter().map(|row| row.execution_id).collect();
    ids.sort_unstable();
    let mut expected: Vec<Uuid> = rows.iter().map(|row| row.execution_id).collect();
    expected.sort_unstable();
    let runnable = rows.iter().filter(|row| row.status != "errored");
    assert_eq!(
        ids,
        sorted(runnable.map(|row| row.execution_id).collect()),
        "every runnable member's input is retained once"
    );
    for row in retained {
        assert_eq!(row.workload_card_uid.as_deref(), Some(policy), "{row:?}");
    }
    let reviews = deployment.reviews(number).await;
    let (_, members) = reviews.last().expect("the generation is recorded");
    assert_eq!(members, &expected, "the generation froze every member");
}

/// Every member of an admitted generation is recorded with its generation,
/// selected policy and complete membership, refused members included: a
/// mixed generation keeps its runnable and its refused member, and an
/// all-refused generation keeps both refusals. A refused member's decision is
/// read from its frozen row; it has no input, so execution SQL never shows
/// it, and it never becomes runnable.
///
/// # Panics
/// Panics when a member is not retained, membership is incomplete, a refusal
/// has no recorded status, or a refused member is claimable.
#[tokio::test(flavor = "multi_thread")]
async fn every_admitted_member_is_retained_with_its_status() {
    let deployment = Deployment::start().await;
    let Bootstrap::User { jwt: reader, .. } = deployment
        .server
        .bootstrap_user("pull-request-reader", &["editor"])
        .await
        .expect("reader bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let policy = deployment.policy_uid("1.0.0").await;
    let pool = deployment
        .server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    sqlx::query(
        "UPDATE wyrd.cards SET status = 'deleted' WHERE kind = 'Verifier' AND name = 'z-review'",
    )
    .execute(&pool)
    .await
    .expect("z-review is deleted");
    deployment
        .mock
        .set_pull_request(REPOSITORY, 21, PullRequest::open(REPOSITORY, "b1", "m1"));

    assert_eq!(deployment.send(21, "opened").await.0, StatusCode::ACCEPTED);
    let mixed = deployment.rows(21).await;
    let mut statuses: Vec<&str> = mixed.iter().map(|row| row.status.as_str()).collect();
    statuses.sort_unstable();
    assert_eq!(statuses, ["errored", "pending"], "{mixed:?}");
    // Its lease keeps the runtime that publishes both from running it.
    let claimed = deployment.claim(10).await;
    assert_eq!(
        claimed
            .iter()
            .map(|claim| claim.lease.execution_id.as_uuid())
            .collect::<Vec<_>>(),
        mixed
            .iter()
            .filter(|row| row.status == "pending")
            .map(|row| row.execution_id)
            .collect::<Vec<_>>(),
        "only the runnable member is claimable"
    );
    assert_complete(
        &deployment,
        21,
        &deployment.retained_as(&reader, 21, 1).await,
        &mixed,
        &policy,
    )
    .await;
    // Each execution is one row repeating what GitHub reported and what
    // admitted the generation, with its own Verifier and admission decision.
    deployment
        .server
        .settle_bifrost_outbox()
        .await
        .expect("history settles");
    let flat_sql = format!(
        "SELECT execution_id, verifier_card_uid, verifier_ref['uid'], \
                verifier_ref['name'], admission_disposition, \
                COALESCE(refusal_code, '-'), COALESCE(refusal_message, '-'), \
                title, full_name, admission_cause, head_sha, \
                repository_policy_ref['uid'], COALESCE(request_key, '-'), \
                delivery_id IS NOT NULL, generation, CAST(observed_at AS VARCHAR) \
           FROM {REVIEWS} WHERE pr_number = 21 ORDER BY execution_id"
    );
    let flat = deployment.texts(&deployment.jwt, &flat_sql).await;
    assert_eq!(
        flat.iter()
            .map(|row| Uuid::parse_str(&row[0]).expect("an execution id"))
            .collect::<Vec<_>>(),
        sorted(ids(&mixed)),
        "one row per admitted execution: {flat:?}"
    );
    let mut verifiers: Vec<&str> = flat.iter().map(|row| row[3].as_str()).collect();
    verifiers.sort_unstable();
    assert_eq!(verifiers, ["a-review", "z-review"]);
    for row in &flat {
        assert_eq!(row[1], row[2], "the UID is its frozen reference's: {row:?}");
        assert_eq!(
            row[7..14],
            [
                "Change",
                "acme/policy",
                "opened",
                "m1",
                &policy,
                "-",
                "true"
            ],
            "{row:?}"
        );
        assert_eq!(row[14..], flat[0][14..], "one generation and observation");
        let execution = mixed
            .iter()
            .find(|execution| execution.execution_id.to_string() == row[0])
            .expect("an admitted execution");
        if execution.status == "errored" {
            assert_eq!(row[4], "refused", "{row:?}");
            assert_eq!(Some(row[5].as_str()), execution.code.as_deref(), "{row:?}");
            assert_ne!(row[6], "-", "{row:?}");
        } else {
            assert_eq!(row[4..7], ["reserved", "-", "-"], "{row:?}");
        }
    }
    // Running and completing the member rewrites none of its metadata row.
    let mut conn = deployment.conn().await;
    for claim in claimed {
        let settled = VerifierExecutionQueue::default()
            .complete(
                &mut conn,
                &Completion {
                    lease: claim.lease,
                    result_id: VerificationResultId::new_v7(),
                    verdict: VerificationVerdict::Passed,
                    summary: "the member passes".into(),
                    drift: None,
                    pr_source_extracted: true,
                },
            )
            .await
            .expect("the member completes");
        assert_eq!(settled, Settlement::Applied);
    }
    conn.commit().await.expect("completion commits");
    deployment
        .server
        .settle_bifrost_outbox()
        .await
        .expect("history settles");
    assert_eq!(
        deployment.texts(&deployment.jwt, &flat_sql).await,
        flat,
        "execution transitions leave the frozen rows unchanged"
    );

    sqlx::query(
        "UPDATE wyrd.auth_users SET status = 'suspended'
          WHERE id = (SELECT o.sub_principal_id FROM wyrd.cards c
                        JOIN wyrd.card_declaration_operations o
                          ON o.operation_id = c.selection_occurrence
                       WHERE c.kind = 'Repository' AND c.name = 'policy')",
    )
    .execute(&pool)
    .await
    .expect("the editor is suspended");
    deployment
        .mock
        .set_pull_request(REPOSITORY, 22, PullRequest::open(REPOSITORY, "b1", "r1"));
    assert_eq!(deployment.send(22, "opened").await.0, StatusCode::ACCEPTED);
    let refusals = deployment.rows(22).await;
    assert!(
        refusals.iter().all(|row| row.status == "errored"),
        "{refusals:?}"
    );
    assert_complete(
        &deployment,
        22,
        &deployment.retained_as(&reader, 22, 0).await,
        &refusals,
        &policy,
    )
    .await;
    assert_eq!(
        deployment
            .texts(
                &deployment.jwt,
                &format!(
                    "SELECT DISTINCT admission_disposition, refusal_code \
                       FROM {REVIEWS} WHERE pr_number = 22"
                ),
            )
            .await,
        [[
            "refused".to_owned(),
            refusals[0].code.clone().expect("a refusal has a code")
        ]],
        "each refused member keeps its decision"
    );
    let ids_sql = |rows: &[Row]| {
        let ids = rows.iter().map(|row| format!("'{}'", row.execution_id));
        ids.collect::<Vec<_>>().join(", ")
    };
    let shown = deployment
        .texts(
            &reader,
            &format!(
                "SELECT execution_id FROM bifrost.verification.executions \
                  WHERE execution_id IN ({}, {})",
                ids_sql(&mixed),
                ids_sql(&refusals)
            ),
        )
        .await;
    let runnable = mixed.iter().find(|row| row.status == "pending");
    assert_eq!(
        shown,
        [[runnable
            .expect("one runnable member")
            .execution_id
            .to_string()]],
        "execution SQL shows only the runnable member"
    );
    assert!(
        deployment.claim(10).await.is_empty(),
        "a refusal is never runnable"
    );
}

impl Deployment {
    /// The SDK's GitHub connection handle acting as `jwt`.
    ///
    /// # Panics
    /// Panics when the handle cannot connect.
    pub(crate) async fn github(&self, jwt: &str) -> wyrd_client::GithubConnection {
        wyrd_client::GithubConnection::connect_with(&client(self.base(), jwt))
            .await
            .expect("GitHub handle connects")
    }

    /// Send one review request for PR `number` under `key` as the editor,
    /// without the SDK's transport retry, and return its status and body.
    ///
    /// # Panics
    /// Panics when the request cannot be sent.
    pub(crate) async fn review_once(&self, number: u64, key: &str) -> (StatusCode, Value) {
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

    /// Every frozen member of the tenant's reviews, by generation and then
    /// binding.
    ///
    /// # Panics
    /// Panics when the read fails.
    async fn members(&self) -> Vec<Member> {
        let mut conn = self.conn().await;
        let members = sqlx::query_as(
            "SELECT execution_id, verifier_card_uid, deactivated_at IS NULL AS current
               FROM wyrd.verification_pr_members
              ORDER BY observed_at, binding_id",
        )
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("members read");
        conn.commit().await.expect("read commits");
        members
    }

    /// The review request for PR `number` of the connected repository.
    pub(crate) fn review(&self, number: u64) -> GithubPullRequestReviewRequest {
        GithubPullRequestReviewRequest {
            host: self.mock.host(),
            repository_id: RepositoryId::new(REPOSITORY.to_string()).expect("valid id"),
            number,
        }
    }
}

/// The execution ids of `rows`.
pub(crate) fn ids(rows: &[Row]) -> Vec<Uuid> {
    rows.iter().map(|row| row.execution_id).collect()
}

/// `ids` in ascending order, as [`Deployment::reviews`] lists members.
pub(crate) fn sorted(mut ids: Vec<Uuid>) -> Vec<Uuid> {
    ids.sort_unstable();
    ids
}

/// The execution ids a review response accepted.
pub(crate) fn accepted(response: &GithubPullRequestReviewResponse) -> Vec<Uuid> {
    response
        .executions
        .iter()
        .map(wyrd_spec::ids::ExecutionId::as_uuid)
        .collect()
}

/// An explicit review request admits a new generation at an unchanged head
/// under each distinct key and supersedes the older one; a sequential,
/// concurrent or post-restart retry of a key returns its generation and
/// members unchanged; a policy change applies only to later requests;
/// ordinary redelivery still replays the current generation; and a retry of
/// an older key after the head advanced returns its superseded generation
/// without admitting or reactivating work.
///
/// # Panics
/// Panics when a request admits other members than expected, a retry
/// changes membership, or superseded work becomes runnable again.
#[tokio::test(flavor = "multi_thread")]
async fn explicit_review_requests_admit_new_generations_and_replay_by_key() {
    let deployment = Deployment::start().await;
    deployment
        .mock
        .set_pull_request(REPOSITORY, 31, PullRequest::open(REPOSITORY, "b1", "s1"));
    assert_eq!(deployment.send(31, "opened").await.0, StatusCode::ACCEPTED);
    let delivered = ids(&deployment.rows(31).await);
    let github = deployment.github(&deployment.jwt).await;
    let request = deployment.review(31);

    let first = github
        .review_pull_request(&request, "review-31-a")
        .await
        .expect("a fresh review is accepted");
    assert_eq!(first.executions.len(), 2, "{first:?}");
    let rows = deployment.rows(31).await;
    assert_eq!(rows.len(), 4, "a new generation at the same head: {rows:?}");
    assert_eq!(
        ids(&rows[2..]),
        accepted(&first),
        "members in binding order"
    );
    assert!(
        rows[..2].iter().all(|row| row.status == "cancelled"
            && row.code.as_deref() == Some("pull_request_superseded")),
        "the delivered generation is superseded: {rows:?}"
    );
    assert!(
        rows[2..]
            .iter()
            .all(|row| row.status == "pending" && !row.reserved && row.head == "s1"),
        "{rows:?}"
    );
    assert_eq!(ids(&rows[..2]), delivered);

    assert_eq!(
        github
            .review_pull_request(&request, "review-31-a")
            .await
            .expect("a retry is accepted"),
        first,
        "a retry returns the same generation and members"
    );
    let (left, right) = tokio::join!(
        github.review_pull_request(&request, "review-31-b"),
        github.review_pull_request(&request, "review-31-b"),
    );
    let second = left.expect("a concurrent request is accepted");
    assert_eq!(
        right.expect("its concurrent retry"),
        second,
        "concurrent retries share one generation"
    );
    assert_ne!(second.generation, first.generation);
    assert_eq!(deployment.rows(31).await.len(), 6, "one generation per key");

    assert_eq!(deployment.send(31, "edited").await.0, StatusCode::ACCEPTED);
    let (status, _) = deployment.send(31, "reopened").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        deployment.rows(31).await.len(),
        6,
        "an ordinary redelivery replays the current generation"
    );

    deployment
        .declare(POLICY_V2, "pull-request-policy-v2")
        .await;
    let narrowed = github
        .review_pull_request(&request, "review-31-c")
        .await
        .expect("a request under the new policy is accepted");
    assert_eq!(
        narrowed.executions.len(),
        1,
        "the newly selected policy binds one Verifier"
    );

    deployment
        .mock
        .edit_pull_request(REPOSITORY, 31, |pr| pr.head_sha = "s2".to_owned());
    assert_eq!(
        deployment.send(31, "synchronize").await.0,
        StatusCode::ACCEPTED
    );
    let advanced = deployment.rows(31).await;
    assert_eq!(advanced.len(), 8, "{advanced:?}");
    assert_eq!(advanced[7].head, "s2");
    assert_eq!(
        advanced[6].status, "cancelled",
        "the head advance supersedes it"
    );

    assert_eq!(
        github
            .review_pull_request(&request, "review-31-a")
            .await
            .expect("an old retry is answered"),
        first,
        "an old retry returns its own generation"
    );
    let after = deployment.rows(31).await;
    assert_eq!(
        after, advanced,
        "an old retry admits and reactivates nothing"
    );

    let Deployment { mock, server, jwt } = deployment;
    let restarted =
        Box::pin(server.restart_bound(WyrdTestServer::builder().with_github_app_for_test(&mock)))
            .await
            .expect("server restarts");
    let deployment = Deployment {
        mock,
        server: restarted,
        jwt,
    };
    let github = deployment.github(&deployment.jwt).await;
    assert_eq!(
        github
            .review_pull_request(&request, "review-31-c")
            .await
            .expect("a retry after restart is answered"),
        narrowed,
        "a retry after a restart returns the same generation"
    );
    assert_eq!(deployment.rows(31).await, after);
}

/// The current and superseded reviews of a pull request, none of whose jobs is
/// queued any more, answer after a restart as they first did. GitHub, whose
/// delivery's answer was lost, redelivers it, and a requester whose own answer
/// was lost repeats its key after both the policy and the head moved on: the
/// first replays the current generation, the second its original generation and
/// ordered members, and neither admits or activates anything. A caller that
/// lost its grant on one original member, though not on the one the policy
/// still binds, is then refused that key, told of no execution or generation,
/// and creates nothing.
///
/// # Panics
/// Panics when a replay admits work or answers other members, or the refusal
/// is missing or discloses the review.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_replays_by_delivery_and_key_after_its_jobs_are_removed() {
    use wyrd_runtime::Permission;

    let deployment = Deployment::launch(|builder| builder).await;
    let open = PullRequest::open(REPOSITORY, "b1", "s1");
    deployment.mock.set_pull_request(REPOSITORY, 32, open);
    let (status, opened) = deployment.send(32, "opened").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let delivered = deployment.members().await;
    assert_eq!(delivered.len(), 2, "{delivered:?}");
    deployment.mock.lose_answer(&opened);
    let redelivered = deployment.mock.redeliver(&opened).await;
    assert_eq!(redelivered.expect("redelivers"), StatusCode::ACCEPTED);
    assert_eq!(
        deployment.members().await,
        delivered,
        "replayed while queued"
    );

    let (status, lost) = deployment.review_once(32, "review-32").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{lost}");
    let requested = deployment.members().await[2..].to_vec();
    assert_eq!(requested.len(), 2, "{requested:?}");
    let ordered: Vec<_> = requested.iter().map(|member| member.execution_id).collect();
    assert_eq!(lost["executions"], json!(ordered), "in binding order");

    deployment
        .declare(POLICY_V2, "pull-request-policy-v2")
        .await;
    deployment
        .mock
        .edit_pull_request(REPOSITORY, 32, |pr| pr.head_sha = "s2".to_owned());
    let (status, advanced) = deployment.send(32, "synchronize").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    deployment.mock.lose_answer(&advanced);
    let members = deployment.members().await;
    assert_eq!(
        members
            .iter()
            .map(|member| member.current)
            .collect::<Vec<_>>(),
        [false, false, false, false, true],
        "the narrowed policy reviews the new head alone"
    );

    let superseded: Vec<_> = members[..4].iter().map(|m| m.execution_id).collect();
    deployment.await_newest(&superseded, "cancelled").await;
    deployment
        .await_newest(&[members[4].execution_id], "completed")
        .await;
    let pool = deployment.server.pg_fixture().superuser_pool();
    let pool = pool.expect("superuser pool opens");
    let removed = sqlx::query("DELETE FROM wyrd.verification_queue WHERE settled_at IS NOT NULL")
        .execute(&pool)
        .await
        .expect("the settled jobs are removed");
    assert_eq!(removed.rows_affected(), 5);

    let Deployment { mock, server, jwt } = deployment;
    let server =
        Box::pin(server.restart_bound(WyrdTestServer::builder().with_github_app_for_test(&mock)))
            .await
            .expect("server restarts");
    let mut deployment = Deployment { mock, server, jwt };
    let unchanged = async |deployment: &Deployment, case: &str| {
        assert_eq!(deployment.members().await, members, "{case}");
        let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM wyrd.verification_queue")
            .fetch_one(&pool)
            .await
            .expect("the queue reads");
        assert_eq!(queued, 0, "{case} activates nothing");
    };
    let redelivered = deployment.mock.redeliver(&advanced).await;
    assert_eq!(redelivered.expect("redelivers"), StatusCode::ACCEPTED);
    unchanged(&deployment, "the redelivery").await;
    let replayed = deployment.review_once(32, "review-32").await;
    assert_eq!(replayed, (StatusCode::ACCEPTED, lost.clone()));
    unchanged(&deployment, "the repeated key").await;

    let verifiers: Vec<_> = requested
        .iter()
        .map(|member| {
            wyrd_spec::ids::CardUid::from_uuid(member.verifier_card_uid).expect("a Card uid")
        })
        .collect();
    let mut conn = deployment.conn().await;
    let mut scopes = wyrd_sql::queries::cards::card_scopes(&mut conn, &verifiers)
        .await
        .expect("scopes read");
    conn.commit().await.expect("read commits");
    let mut run = |member: usize| {
        Permission::verifier_run(scopes.remove(&verifiers[member]).expect("registered"))
    };
    // The policy still binds the first member's Verifier, never the second's.
    let bound = usize::from(requested[0].verifier_card_uid != members[4].verifier_card_uid);
    let kept = [Permission::card_read(), run(bound)];
    let revocable = [run(1 - bound)];
    let server = &deployment.server;
    let seeded = server.seed_role("review_bound", &kept).await;
    seeded.expect("role seeds");
    let seeded = server.seed_role("review_unbound", &revocable).await;
    seeded.expect("role seeds");
    let requester = server
        .bootstrap_user("review-requester", &["review_bound"])
        .await
        .expect("requester bootstraps");
    server
        .grant_role(&requester, "review_unbound")
        .await
        .expect("the role is granted");
    let Bootstrap::User { jwt, .. } = &requester else {
        panic!("user bootstrap returned a non-user principal");
    };
    deployment.jwt.clone_from(jwt);
    let granted = wyrd_testing::principal::within_propagation(&StatusCode::ACCEPTED, || async {
        deployment.review_once(32, "review-32").await.0
    });
    assert_eq!(granted.await, StatusCode::ACCEPTED, "both grants suffice");

    let revoked = deployment
        .server
        .revoke_role(&requester, "review_unbound")
        .await;
    revoked.expect("the role is revoked");
    let refused = wyrd_testing::principal::within_propagation(&StatusCode::FORBIDDEN, || async {
        deployment.review_once(32, "review-32").await.0
    });
    assert_eq!(refused.await, StatusCode::FORBIDDEN);
    let (_, denied) = deployment.review_once(32, "review-32").await;
    assert_eq!(
        denied["code"], "WYRD_PERMISSION_403_DENIED_RBAC",
        "{denied}"
    );
    let text = denied.to_string();
    let generation = lost["generation"].as_str().expect("a generation");
    for hidden in ordered
        .iter()
        .map(Uuid::to_string)
        .chain([generation.to_owned()])
    {
        assert!(!text.contains(&hidden), "{hidden} is disclosed: {denied}");
    }
    unchanged(&deployment, "the refusal").await;
}

/// A review request accepts no work when the caller may not run a selected
/// Verifier, names another host, or names a pull request that is missing,
/// closed, draft or bound by no Verifier; a provider or accountable
/// authority failure is a typed retryable error whose retry under the same
/// key is then accepted.
///
/// # Panics
/// Panics when a refused request admits work or answers another code.
#[tokio::test(flavor = "multi_thread")]
async fn refused_review_requests_accept_nothing() {
    let deployment = Deployment::start().await;
    let code = |error: WyrdError| error.code().to_owned();
    let Bootstrap::User { jwt: viewer, .. } = deployment
        .server
        .bootstrap_user("pull-request-viewer", &["viewer"])
        .await
        .expect("viewer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    deployment
        .mock
        .set_pull_request(REPOSITORY, 41, PullRequest::open(REPOSITORY, "b1", "d1"));
    let denied = deployment
        .github(&viewer)
        .await
        .review_pull_request(&deployment.review(41), "denied-41")
        .await
        .expect_err("a viewer may not request a review");
    assert_eq!(code(denied), "WYRD_PERMISSION_403_DENIED_RBAC");
    assert!(deployment.rows(41).await.is_empty());

    let github = deployment.github(&deployment.jwt).await;
    let mut other = deployment.review(41);
    other.host = "github.example".to_owned();
    assert_eq!(
        code(
            github
                .review_pull_request(&other, "host-key-41")
                .await
                .expect_err("another host")
        ),
        "WYRD_GITHUB_400_INVALID_REQUEST"
    );

    deployment.mock.set_pull_request(
        REPOSITORY,
        42,
        PullRequest {
            open: false,
            ..PullRequest::open(REPOSITORY, "b1", "c1")
        },
    );
    deployment.mock.set_pull_request(
        REPOSITORY,
        43,
        PullRequest {
            draft: true,
            ..PullRequest::open(REPOSITORY, "b1", "c1")
        },
    );
    for (number, reason) in [(42, "closed"), (43, "draft"), (44, "not_found")] {
        let refused = github
            .review_pull_request(&deployment.review(number), "ineligible")
            .await
            .expect_err("an ineligible pull request is not reviewable");
        assert_eq!(
            refused.code(),
            "WYRD_GITHUB_409_PULL_REQUEST_NOT_REVIEWABLE",
            "{refused}"
        );
        assert_eq!(
            refused.as_problem_json()["details"]["reason"],
            json!(reason),
            "{refused}"
        );
        assert!(deployment.rows(number).await.is_empty());
    }

    deployment
        .mock
        .fail_next_pull_request_read(StatusCode::BAD_GATEWAY);
    let (status, unavailable) = deployment.review_once(41, "retry-41").await;
    assert_eq!(
        (status, &unavailable["code"]),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            &json!("WYRD_GITHUB_503_PROVIDER_UNAVAILABLE")
        ),
        "{unavailable}"
    );
    assert!(deployment.rows(41).await.is_empty());
    let retried = github
        .review_pull_request(&deployment.review(41), "retry-41")
        .await
        .expect("the retry under the same key is accepted");
    assert_eq!(accepted(&retried), ids(&deployment.rows(41).await));

    let pool = deployment
        .server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    // The schema keeps every SYSTEM principal active; this fixture database
    // lifts that check so the accountable authority has no SYSTEM actor.
    let system = |sql: &'static str| sqlx::raw_sql(sql).execute(&pool);
    deployment
        .mock
        .set_pull_request(REPOSITORY, 45, PullRequest::open(REPOSITORY, "b1", "u1"));
    system(
        "ALTER TABLE wyrd.auth_service_accounts
             DROP CONSTRAINT auth_service_accounts_system_active_check;
         UPDATE wyrd.auth_service_accounts SET status = 'suspended'
          WHERE principal_kind = 'system';",
    )
    .await
    .expect("SYSTEM is suspended");
    let (status, undecided) = deployment.review_once(45, "authority-45").await;
    assert_eq!(
        (status, &undecided["code"]),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            &json!("WYRD_SERVER_503_SERVICE_UNAVAILABLE")
        ),
        "{undecided}"
    );
    assert!(deployment.rows(45).await.is_empty());
    system(
        "UPDATE wyrd.auth_service_accounts SET status = 'active'
          WHERE principal_kind = 'system';
         ALTER TABLE wyrd.auth_service_accounts
           ADD CONSTRAINT auth_service_accounts_system_active_check
           CHECK (principal_kind <> 'system' OR status = 'active');",
    )
    .await
    .expect("SYSTEM is restored");
    let decided = github
        .review_pull_request(&deployment.review(45), "authority-45")
        .await
        .expect("the retry under the same key is accepted");
    assert_eq!(accepted(&decided), ids(&deployment.rows(45).await));

    deployment
        .declare(POLICY_EMPTY, "pull-request-policy-empty")
        .await;
    let unbound = github
        .review_pull_request(&deployment.review(41), "unbound-41")
        .await
        .expect_err("a policy binding nothing reviews nothing");
    assert_eq!(
        unbound.as_problem_json()["details"]["reason"],
        json!("no_bindings")
    );
    assert_eq!(
        accepted(&retried),
        ids(&deployment.rows(41).await),
        "no state changed"
    );
}

/// The newest generation in `generations` by its observation time, and
/// whether every member it froze has a visible record in `retained`.
fn current(generations: &[Generation], retained: &[Retained]) -> Option<(String, bool)> {
    let newest = generations
        .iter()
        .max_by(|a, b| (&a.observed_at, &a.id).cmp(&(&b.observed_at, &b.id)))?;
    Some((
        newest.id.clone(),
        newest
            .members
            .iter()
            .all(|member| retained.iter().any(|row| row.execution_id == *member)),
    ))
}

/// The retained records of the members of `generation` in `retained`.
fn of<'r>(retained: &'r [Retained], generation: &Generation) -> Vec<&'r Retained> {
    retained
        .iter()
        .filter(|row| generation.members.contains(&row.execution_id))
        .collect()
}

/// Authorized retained reads resolve a pull request's current review set
/// and history from its records alone: while a generation's handoff is
/// interrupted its visible records are fewer than the members its recorded
/// generation names, so it is never presented as complete, and recovery
/// completes it; the current set is the generation with the latest
/// PostgreSQL observation, whatever order generations are read in, and
/// every earlier set keeps its complete membership; a time bound selects
/// history before it. A caller with no read is refused before any row or
/// count, a table grant alone and a reader of another Repository family see
/// none of them and count none, a custom role reading this Repository's
/// executions reads the generations with no GitHub table grant, and another
/// tenant's reader sees none of them.
///
/// # Panics
/// Panics when visibility is reported complete early, latest regresses,
/// history differs, or an unauthorized reader sees membership or counts.
#[tokio::test(flavor = "multi_thread")]
async fn retained_reads_resolve_current_and_history_membership() {
    let deployment = Deployment::start().await;
    let Bootstrap::User { jwt: reader, .. } = deployment
        .server
        .bootstrap_user("pull-request-historian", &["viewer"])
        .await
        .expect("reader bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let github = deployment.github(&deployment.jwt).await;
    deployment
        .mock
        .set_pull_request(REPOSITORY, 51, PullRequest::open(REPOSITORY, "b1", "h1"));
    let first = github
        .review_pull_request(&deployment.review(51), "history-51-a")
        .await
        .expect("the first review is accepted");
    let first_generation = first.generation.to_string();
    let generations_of = |jwt: String| {
        let deployment = &deployment;
        async move {
            deployment
                .generations_as(&jwt, 51)
                .await
                .expect("generations read")
        }
    };
    let retained = deployment.retained_as(&reader, 51, 2).await;
    deployment
        .server
        .settle_bifrost_outbox()
        .await
        .expect("history settles");
    assert_eq!(
        current(&generations_of(reader.clone()).await, &retained),
        Some((first_generation.clone(), true))
    );

    deployment
        .server
        .flush_bifrost()
        .await
        .expect("setup settles");
    let held = deployment
        .server
        .stall_next_bifrost_write_into("bifrost.verification.execution_history")
        .expect("Scribe stalls");
    let delayed = {
        let github = deployment.github(&deployment.jwt).await;
        let request = deployment.review(51);
        tokio::spawn(async move {
            github
                .review_pull_request(&request, "history-51-b")
                .await
                .expect("the delayed review is accepted")
        })
    };
    held.wait_entered().await;
    let rows = deployment.rows(51).await;
    assert_eq!(
        rows.len(),
        4,
        "the delayed generation is reserved: {rows:?}"
    );
    let reserved = sorted(vec![rows[2].execution_id, rows[3].execution_id]);
    let interrupted = generations_of(reader.clone()).await;
    let during = deployment
        .history_as(&reader, 51, "TRUE")
        .await
        .expect("history reads");
    assert!(
        during
            .iter()
            .filter(|row| reserved.contains(&row.execution_id))
            .count()
            < 2,
        "the interrupted set is not fully visible: {during:?}"
    );
    assert_eq!(
        current(&interrupted, &during),
        Some((first_generation.clone(), true)),
        "an interrupted handoff records no history, so it is never presented as current"
    );

    held.release();
    let recovered = delayed.await.expect("the delayed review joins");
    let after = deployment.retained_as(&reader, 51, 4).await;
    deployment
        .server
        .settle_bifrost_outbox()
        .await
        .expect("history settles");
    let recorded = generations_of(reader.clone()).await;
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].id, first_generation);
    assert_ne!(recorded[0].id, recorded[1].id);
    assert!(recorded[0].members.iter().all(|id| !reserved.contains(id)));
    assert_eq!(recorded[0].members.len(), 2);
    let delayed_generation = recorded
        .last()
        .expect("the completed generation is recorded")
        .clone();
    assert_eq!(recovered.generation.to_string(), delayed_generation.id);
    assert_eq!(
        delayed_generation.members, reserved,
        "the recorded generation names the whole set"
    );
    assert_eq!(
        current(&recorded, &after),
        Some((delayed_generation.id.clone(), true)),
        "recovery completes the interrupted set"
    );

    // A later title edit never rewrites the frozen facts of earlier reviews.
    deployment.mock.edit_pull_request(REPOSITORY, 51, |pr| {
        "Renamed".clone_into(&mut pr.title);
    });
    let newest = github
        .review_pull_request(&deployment.review(51), "history-51-c")
        .await
        .expect("the newer review is accepted");
    let newest_generation = newest.generation.to_string();
    let history = deployment.retained_as(&reader, 51, 6).await;
    deployment
        .server
        .settle_bifrost_outbox()
        .await
        .expect("history settles");
    let generations = generations_of(reader.clone()).await;
    assert_eq!(
        deployment
            .texts(
                &deployment.jwt,
                &format!(
                    "SELECT DISTINCT generation, title, admission_cause, request_key, \
                            CAST(observed_at AS VARCHAR) AS observed \
                       FROM {REVIEWS} WHERE pr_number = 51 ORDER BY observed, generation"
                ),
            )
            .await
            .into_iter()
            .map(|row| row[..4].to_vec())
            .collect::<Vec<_>>(),
        [
            [&first_generation, "Change", "fresh_review", "history-51-a"],
            [
                &delayed_generation.id,
                "Change",
                "fresh_review",
                "history-51-b"
            ],
            [
                &newest_generation,
                "Renamed",
                "fresh_review",
                "history-51-c"
            ],
        ]
        .map(|row| row.map(str::to_owned).to_vec()),
        "each fresh review of the same head is its own generation with its frozen facts"
    );
    assert_eq!(
        current(&generations, &history),
        Some((newest_generation.clone(), true))
    );
    assert_eq!(
        generations
            .iter()
            .map(|generation| generation.id.as_str())
            .collect::<Vec<_>>(),
        [
            &first_generation,
            &delayed_generation.id,
            &newest_generation
        ],
        "each generation records its own later observation"
    );
    for generation in &generations {
        assert_eq!(generation.members.len(), 2, "{generation:?}");
        assert_eq!(of(&history, generation).len(), 2, "{generation:?}");
    }
    // The reader orders history newest first by observation, generation
    // breaking ties; each review's own observation decides it.
    assert_eq!(
        deployment
            .texts(
                &reader,
                &format!(
                    "SELECT generation, COUNT(*) OVER (PARTITION BY observed_at) \
                       FROM {REVIEWS} WHERE pr_number = 51 \
                      GROUP BY generation, observed_at \
                      ORDER BY observed_at DESC, generation DESC"
                ),
            )
            .await,
        [
            &newest_generation,
            &delayed_generation.id,
            &first_generation
        ]
        .map(|generation| vec![generation.clone(), "1".to_owned()]),
        "the latest review leads and no two reviews tie"
    );
    let mut reversed = generations.clone();
    reversed.reverse();
    assert_eq!(
        current(&reversed, &history),
        Some((newest_generation.clone(), true)),
        "older generations read last do not replace the current set"
    );
    let newest_set = generations.last().expect("the newest generation");
    // Pinned generation membership continues via the canonical 4-tuple keyset
    // `(verifier_name, verifier_version, verifier_uid, execution_id)` scoped by
    // repository, PR, and generation without duplicating, omitting, or reordering members.
    let member_tuple_sql = |after: Option<(&str, &str, &str, &str)>| {
        let cursor_pred = match after {
            Some((n, v, u, e)) => format!(
                " AND (verifier_ref['name'] > '{n}' \
                   OR (verifier_ref['name'] = '{n}' AND (verifier_ref['version'] > '{v}' \
                   OR (verifier_ref['version'] = '{v}' AND (verifier_ref['uid'] > '{u}' \
                   OR (verifier_ref['uid'] = '{u}' AND execution_id > '{e}'))))))"
            ),
            None => String::new(),
        };
        format!(
            "SELECT verifier_ref['name'], verifier_ref['version'], verifier_ref['uid'], execution_id \
               FROM {REVIEWS} \
              WHERE repository_id = '{REPOSITORY}' AND pr_number = 51 AND generation = '{}'{cursor_pred} \
              ORDER BY verifier_ref['name'] ASC, verifier_ref['version'] ASC, verifier_ref['uid'] ASC, execution_id ASC \
              LIMIT 1",
            newest_set.id
        )
    };
    let first_member_page = deployment.texts(&reader, &member_tuple_sql(None)).await;
    assert_eq!(first_member_page.len(), 1, "{first_member_page:?}");
    let p1 = &first_member_page[0];
    let second_member_page = deployment
        .texts(
            &reader,
            &member_tuple_sql(Some((&p1[0], &p1[1], &p1[2], &p1[3]))),
        )
        .await;
    assert_eq!(second_member_page.len(), 1, "{second_member_page:?}");
    let p2 = &second_member_page[0];
    let third_member_page = deployment
        .texts(
            &reader,
            &member_tuple_sql(Some((&p2[0], &p2[1], &p2[2], &p2[3]))),
        )
        .await;
    assert!(third_member_page.is_empty(), "{third_member_page:?}");
    assert_eq!(
        vec![p1[0].as_str(), p2[0].as_str()],
        vec!["a-review", "z-review"],
        "keyset continuation must preserve canonical Verifier name order without post-sorting"
    );
    assert_eq!(p1[1], "1.0.0");
    assert_eq!(p2[1], "1.0.0");
    assert_ne!(p1[3], p2[3], "member pages must be disjoint");
    let paged_set: std::collections::BTreeSet<Uuid> = [
        Uuid::parse_str(&p1[3]).expect("first member uuid"),
        Uuid::parse_str(&p2[3]).expect("second member uuid"),
    ]
    .into_iter()
    .collect();
    let expected_set: std::collections::BTreeSet<Uuid> =
        newest_set.members.iter().copied().collect();
    assert_eq!(
        paged_set, expected_set,
        "4-tuple keyset continuation over pinned generation must yield the exact complete member set"
    );
    let cutoff = &of(&history, newest_set)[0].recorded_at;
    let earlier = deployment
        .history_as(
            &reader,
            51,
            &format!("admission_at < CAST('{cutoff}' AS TIMESTAMP)"),
        )
        .await
        .expect("bounded history reads");
    assert_eq!(earlier.len(), 4, "{earlier:?}");
    assert!(
        earlier
            .iter()
            .all(|row| !newest_set.members.contains(&row.execution_id)),
        "a bound before the current set selects only history"
    );

    let refusal = |error: wyrd_client::bifrost::BifrostClientError| match error {
        wyrd_client::bifrost::BifrostClientError::Transport(error) => error.code().to_owned(),
        other => format!("{other:?}"),
    };
    let reader_of = |name: &'static str, grants: Vec<wyrd_runtime::Permission>| {
        let server = &deployment.server;
        async move {
            server.seed_role(name, &grants).await.expect("role seeds");
            let Bootstrap::User { jwt, .. } = server
                .bootstrap_user(&name.replace('_', "-"), &[name])
                .await
                .expect("reader bootstraps")
            else {
                panic!("user bootstrap returned a non-user principal");
            };
            jwt
        }
    };
    let counted = |jwt: String| {
        let base = deployment.base().to_owned();
        async move {
            Bifrost::query_only(&client(&base, &jwt))
                .sql_as::<Value>(
                    "SELECT count(*) AS members FROM bifrost.verification.execution_history WHERE kind = 'input'",
                    &[],
                )
                .await
        }
    };

    // A caller with no read is refused before any row or count.
    let blind = reader_of("pull_request_blind", Vec::new()).await;
    let members = deployment
        .history_as(&blind, 51, "TRUE")
        .await
        .expect_err("membership is refused");
    assert_eq!(refusal(members), "WYRD_PERMISSION_403_DENIED_RBAC");
    let generations_refused = deployment
        .generations_as(&blind, 51)
        .await
        .expect_err("generations are refused");
    assert_eq!(
        refusal(generations_refused),
        "WYRD_PERMISSION_403_DENIED_RBAC"
    );
    let refused = counted(blind).await.expect_err("counts are refused");
    assert_eq!(refusal(refused), "WYRD_PERMISSION_403_DENIED_RBAC");

    // A table grant alone proves no parent, so it reads no generation.
    let table_only = reader_of(
        "pull_request_table_only",
        vec![wyrd_runtime::Permission::bifrost_query_read()],
    )
    .await;
    let table_generations = generations_of(table_only.clone()).await;
    let table_counts = counted(table_only).await.expect("table-only count");

    // A reader of another Repository family's Cards alone holds no execution
    // read and is refused history, generations, and counts; a reader holding
    // `executions:read` on that sibling family sees no membership and counts
    // none. Reading execution SQL also takes a grant of each record kind.
    let other_family =
        wyrd_runtime::PermissionScope::Card(wyrd_runtime::CardPermissionScope::family(
            wyrd_spec::envelope::CardKind::Repository,
            wyrd_spec::ids::CardName::new("other").expect("name"),
        ));
    let elsewhere_cards = reader_of(
        "pull_request_elsewhere_cards",
        vec![wyrd_runtime::Permission::card_read().at(other_family.clone())],
    )
    .await;
    assert_eq!(
        refusal(
            deployment
                .history_as(&elsewhere_cards, 51, "TRUE")
                .await
                .expect_err("card-only sibling is refused history")
        ),
        "WYRD_PERMISSION_403_DENIED_RBAC"
    );
    assert_eq!(
        refusal(
            deployment
                .generations_as(&elsewhere_cards, 51)
                .await
                .expect_err("card-only sibling is refused generations")
        ),
        "WYRD_PERMISSION_403_DENIED_RBAC"
    );
    assert_eq!(
        refusal(
            counted(elsewhere_cards)
                .await
                .expect_err("card-only sibling is refused counts")
        ),
        "WYRD_PERMISSION_403_DENIED_RBAC"
    );
    // Execution SQL shows a parent's records only beside a grant of each kind.
    let tenant = deployment.server.data_tenant_id();
    let with_records = |parent: wyrd_runtime::Permission| {
        use vala_sql::queries::olap_catalog::ExecutionGrant;
        let mut grants = vec![parent];
        grants.extend(
            [ExecutionGrant::Summary, ExecutionGrant::Input]
                .map(|kind| wyrd_testing::verification::execution_read(tenant, kind)),
        );
        grants
    };
    let elsewhere = reader_of(
        "pull_request_elsewhere",
        with_records(wyrd_runtime::Permission::executions_read_any().at(other_family)),
    )
    .await;
    assert!(
        deployment
            .history_as(&elsewhere, 51, "TRUE")
            .await
            .expect("another family's history reads")
            .is_empty()
    );
    let sibling_generations = generations_of(elsewhere.clone()).await;
    assert_eq!(
        counted(elsewhere.clone())
            .await
            .expect("another family counts"),
        [json!({"members": 0})]
    );

    // A reader of executions at this Repository's family sees exactly the
    // viewer's membership and count, and opens each member through the
    // dedicated execution read, which another family's reader cannot tell
    // from an absent execution.
    let policy = reader_of(
        "pull_request_policy",
        with_records(wyrd_runtime::Permission::executions_read(
            wyrd_runtime::CardPermissionScope::family(
                wyrd_spec::envelope::CardKind::Repository,
                wyrd_spec::ids::CardName::new("policy").expect("name"),
            ),
        )),
    )
    .await;
    let scoped = deployment
        .history_as(&policy, 51, "TRUE")
        .await
        .expect("the family reader's history reads");
    let ids = |rows: &[Retained]| rows.iter().map(|row| row.execution_id).collect::<Vec<_>>();
    let viewed = deployment
        .history_as(&reader, 51, "TRUE")
        .await
        .expect("the viewer's history reads");
    assert_eq!(ids(&scoped), ids(&viewed));
    assert_eq!(scoped.len(), 6, "{scoped:?}");
    // The same custom role reads the generations with no GitHub table grant.
    assert_eq!(generations_of(policy.clone()).await, generations);
    assert_eq!(
        counted(policy.clone())
            .await
            .expect("the family reader counts"),
        counted(reader.clone()).await.expect("the viewer counts"),
    );
    let read_as = |jwt: String, execution: Uuid| {
        let server = &deployment.server;
        async move {
            server
                .oneshot_authenticated(
                    &jwt,
                    Request::builder()
                        .uri(format!(
                            "/v1/tenants/test-tenant-1/verification/executions/{execution}"
                        ))
                        .body(Body::empty())
                        .expect("request builds"),
                )
                .await
                .expect("the execution read responds")
                .status()
        }
    };
    let (execution, unknown) = (scoped[0].execution_id, Uuid::now_v7());
    assert_eq!(read_as(policy, execution).await, StatusCode::OK);
    assert_eq!(
        read_as(elsewhere.clone(), execution).await,
        read_as(elsewhere, unknown).await,
        "another family's execution reads as an unknown one"
    );

    let other = deployment
        .server
        .seed_tenant("pull-request-foreign")
        .await
        .expect("second tenant seeds");
    let foreigner = deployment
        .server
        .bootstrap_service_in_tenant(other, "pull-request-foreigner", &["viewer"])
        .await
        .expect("foreign reader bootstraps");
    let foreign = deployment
        .server
        .exchange_api_key(foreigner.api_key().expect("a machine principal"))
        .await
        .expect("foreign key exchanges");
    assert!(
        deployment
            .history_as(&foreign, 51, "TRUE")
            .await
            .expect("foreign history reads")
            .is_empty()
    );
    assert!(generations_of(foreign.clone()).await.is_empty());
    let counted: Vec<Value> = Bifrost::query_only(&client(deployment.base(), &foreign))
        .sql_as(
            "SELECT count(*) AS members FROM bifrost.verification.execution_history WHERE kind = 'input'",
            &[],
        )
        .await
        .expect("foreign count reads");
    assert_eq!(counted, [json!({ "members": 0 })]);
    assert!(
        sibling_generations.is_empty() && table_generations.is_empty(),
        "sibling grant saw {} generations, table grant saw {}",
        sibling_generations.len(),
        table_generations.len()
    );
    assert!(
        table_counts == [json!({"members":0})],
        "table grant exposed {} generations and {table_counts:?}",
        table_generations.len()
    );
}

/// Connected-listener cold/warm Oracle evidence and delayed-recording completion
/// on the parent-scoped `bifrost.github.pull_request_reviews` path:
///
/// 1. Establishes a positive cold catalog lookup (`oracle_read_table_cut`) and
///    populated authorized result while keeping sibling-family, table-only, and
///    Card-only readers denied.
/// 2. Accounts for authentication separately via the shared auth-only control
///    and asserts a warm query submits exactly once with zero additional warm
///    catalog statements.
/// 3. Delays recording via `stall_next_bifrost_write_into` and proves the
///    authorized caller still receives the exact populated result before
///    recording resumes.
///
/// # Panics
/// Panics when cold lookup is absent, warm query adds catalog SQL or deviates
/// from 1 submission, denied controls leak rows, or delayed recording blocks
/// the reader.
#[tokio::test(flavor = "multi_thread")]
async fn retained_review_warm_query_and_delayed_recording() {
    use wyrd_client::environment::Environment;
    use wyrd_spec::vala::api::BifrostQueryRequest;

    let capture = wyrd_testing::StatementCapture::installed(&[
        "transport.lookup",
        "transport.product",
        "card_inventory_http",
    ]);
    let deployment = Deployment::start().await;
    let mut listener =
        wyrd_testing::server_journeys::TransportListener::start(&deployment.server).await;
    let Bootstrap::User { jwt: reader, .. } = deployment
        .server
        .bootstrap_user("pull-request-warm-reader", &["viewer"])
        .await
        .expect("reader bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let github = deployment.github(&deployment.jwt).await;
    deployment
        .mock
        .set_pull_request(REPOSITORY, 52, PullRequest::open(REPOSITORY, "b1", "h1"));
    let first = github
        .review_pull_request(&deployment.review(52), "warm-52-a")
        .await
        .expect("first review accepted");
    let first_generation = first.generation.to_string();
    let expected_rows: Vec<(String, String)> = sorted(accepted(&first))
        .into_iter()
        .map(|id| (first_generation.clone(), id.to_string()))
        .collect();
    assert_eq!(expected_rows.len(), 2, "expected 2 accepted review members");
    deployment
        .server
        .flush_bifrost()
        .await
        .expect("review settles");

    let sdk = wyrd_client::WyrdClient::from_environment(Environment::from([
        ("WYRD_SERVER_URL", listener.origin.as_str()),
        ("WYRD_ACCESS_TOKEN", reader.as_str()),
    ]))
    .expect("client");
    let bifrost = Bifrost::query_only(&sdk);
    let request = BifrostQueryRequest {
        sql: format!(
            "SELECT generation, CAST(execution_id AS VARCHAR) AS execution_id \
               FROM {REVIEWS} WHERE pr_number = 52 \
              ORDER BY generation, execution_id"
        ),
        params: Vec::new(),
        deadline_ms: Some(30_000),
        profile: false,
        row_limit: None,
    };
    let query_once = async |phase: &str| {
        let mut stream = bifrost.query(&request).await.expect("review query");
        let mut observed = Vec::new();
        while let Some(batch) = stream.next_batch().await.expect("batch") {
            let generations = batch
                .column(0)
                .as_any()
                .downcast_ref::<arrow::array::StringArray>()
                .expect("generation utf8");
            let executions = batch
                .column(1)
                .as_any()
                .downcast_ref::<arrow::array::StringArray>()
                .expect("execution_id utf8");
            for row in 0..batch.num_rows() {
                observed.push((
                    generations.value(row).to_owned(),
                    executions.value(row).to_owned(),
                ));
            }
        }
        assert_eq!(
            observed, expected_rows,
            "{phase} query rows did not match accepted review response"
        );
        (capture.take(), capture.take_submissions())
    };

    // Cold read BEFORE any other query touches `bifrost.github.pull_request_reviews`:
    // proves `oracle_read_table_cut` fires and returns the exact accepted 2-member generation.
    capture.take();
    let _ = capture.take_submissions();
    let (cold, cold_submitted) = query_once("cold").await;
    assert_eq!(cold_submitted, 1);
    assert!(
        cold.iter()
            .any(|(_, sql)| sql.contains("oracle_read_table_cut")),
        "expected cold catalog lookup on {REVIEWS}: {cold:?}"
    );

    // Seed sibling-family, table-only, and Card-only denied controls.
    let make_role_user = |name: &'static str, permissions: Vec<wyrd_runtime::Permission>| {
        let server = &deployment.server;
        async move {
            server
                .seed_role(name, &permissions)
                .await
                .expect("role seeds");
            let Bootstrap::User { jwt, .. } = server
                .bootstrap_user(&name.replace('_', "-"), &[name])
                .await
                .expect("user bootstraps")
            else {
                panic!("user bootstrap returned non-user");
            };
            jwt
        }
    };
    let table_only = make_role_user(
        "pr_warm_table_only",
        vec![wyrd_runtime::Permission::bifrost_query_read()],
    )
    .await;
    let cards_only = make_role_user(
        "pr_warm_cards_only",
        vec![wyrd_runtime::Permission::card_read()],
    )
    .await;
    let other_family =
        wyrd_runtime::PermissionScope::Card(wyrd_runtime::CardPermissionScope::family(
            wyrd_spec::envelope::CardKind::Repository,
            wyrd_spec::ids::CardName::new("other").expect("name"),
        ));
    let sibling = make_role_user(
        "pr_warm_sibling",
        vec![wyrd_runtime::Permission::executions_read_any().at(other_family)],
    )
    .await;
    assert!(
        deployment
            .generations_as(&table_only, 52)
            .await
            .expect("table_only reads")
            .is_empty()
    );
    assert!(
        deployment
            .generations_as(&sibling, 52)
            .await
            .expect("sibling reads")
            .is_empty()
    );
    let cards_err = deployment
        .generations_as(&cards_only, 52)
        .await
        .expect_err("cards_only refused");
    assert_eq!(
        match cards_err {
            wyrd_client::bifrost::BifrostClientError::Transport(e) => e.code().to_owned(),
            other => panic!("unexpected cards_only error: {other}"),
        },
        "WYRD_PERMISSION_403_DENIED_RBAC"
    );

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let (statements, submitted) = query_once("warm-loop").await;
        assert_eq!(submitted, 1);
        if statements.is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Oracle caches never warmed: {statements:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    while listener.paths.try_recv().is_ok() {}
    let authentication =
        wyrd_testing::server_journeys::authentication_cost(&mut listener, &reader, capture).await;
    let (warm_stmts, warm_submitted) = query_once("warm").await;
    let warm_sql: Vec<String> = warm_stmts.into_iter().map(|(_, sql)| sql).collect();
    assert_eq!(
        warm_sql, authentication,
        "warm query on {REVIEWS} diverged from auth-only baseline"
    );
    assert_eq!(warm_submitted, 1, "warm query submits exactly once");

    // Delayed recording: stall the next write into execution_history and prove
    // the reader still completes with the exact accepted prior result and
    // identical auth-only SQL before recording resumes.
    let held = deployment
        .server
        .stall_next_bifrost_write_into("bifrost.verification.execution_history")
        .expect("Scribe stalls");
    let delayed_task = {
        let github = deployment.github(&deployment.jwt).await;
        let review = deployment.review(52);
        tokio::spawn(async move {
            github
                .review_pull_request(&review, "warm-52-b")
                .await
                .expect("delayed review accepted")
        })
    };
    held.wait_entered().await;
    let (during_stmts, during_submitted) = query_once("delayed").await;
    let during_sql: Vec<String> = during_stmts.into_iter().map(|(_, sql)| sql).collect();
    assert_eq!(
        during_sql, authentication,
        "delayed-recording query on {REVIEWS} diverged from auth-only baseline"
    );
    assert_eq!(during_submitted, 1, "delayed-recording query submits once");
    held.release();
    let _ = delayed_task.await.expect("delayed review joins");

    listener.shutdown().await;
}

/// A review set whose handoff was lost to a restart, then superseded by a
/// newer request before it was retried, is still recorded with its complete
/// membership when its key is retried, while the newer set stays current. A
/// superseded member whose input was lost is never activated, so only the
/// recorded generation names it.
///
/// # Panics
/// Panics when the interrupted request is acknowledged, the retry does not
/// replay its generation or activates a lost member, or the generation does
/// not name them all.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_review_set_superseded_before_its_retry_is_still_retained() {
    let Deployment { mock, server, jwt } = Deployment::start().await;
    mock.set_pull_request(REPOSITORY, 61, PullRequest::open(REPOSITORY, "b1", "l1"));
    server.flush_bifrost().await.expect("setup settles");
    let held = server
        .stall_next_bifrost_write_into("bifrost.verification.execution_history")
        .expect("Scribe stalls");
    let lost = {
        let url = format!(
            "{}/v1/tenants/{}/integrations/github/pull-requests/reviews",
            server.base_url().expect("bound").trim_end_matches('/'),
            server.pg_fixture().tenant_slug(),
        );
        let body = GithubPullRequestReviewRequest {
            host: mock.host(),
            repository_id: RepositoryId::new(REPOSITORY.to_string()).expect("valid id"),
            number: 61,
        };
        tokio::spawn(async move {
            reqwest::Client::new()
                .post(url)
                .header("X-Wyrd-Access-Token", format!("Bearer {jwt}"))
                .header("Idempotency-Key", "lost-61-a")
                .json(&body)
                .send()
                .await
                .map(|response| response.status())
        })
    };
    held.wait_entered().await;
    let restarted =
        Box::pin(server.restart_bound(WyrdTestServer::builder().with_github_app_for_test(&mock)))
            .await
            .expect("server restarts");
    held.release();
    let answered = lost.await.expect("joins");
    assert!(
        !matches!(answered, Ok(status) if status.is_success()),
        "an interrupted request is not accepted: {answered:?}"
    );
    let Bootstrap::User { jwt, .. } = restarted
        .bootstrap_user("pull-request-retrier", &["editor"])
        .await
        .expect("retrier bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let deployment = Deployment {
        mock,
        server: restarted,
        jwt,
    };
    let lost_rows = deployment.rows(61).await;
    assert_eq!(
        lost_rows.len(),
        2,
        "the lost set was reserved: {lost_rows:?}"
    );

    let github = deployment.github(&deployment.jwt).await;
    let newer = github
        .review_pull_request(&deployment.review(61), "newer-61-b")
        .await
        .expect("the newer review is accepted");
    let retried = github
        .review_pull_request(&deployment.review(61), "lost-61-a")
        .await
        .expect("the lost key replays");
    assert_eq!(accepted(&retried), ids(&lost_rows));
    let current_members = sorted(accepted(&newer));
    let publishing = deployment.publishing();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let retained = loop {
        let retained = deployment
            .history_as(&deployment.jwt, 61, "TRUE")
            .await
            .expect("history reads");
        let shown = |member: &Uuid| retained.iter().any(|row| row.execution_id == *member);
        if current_members.iter().all(shown) {
            break retained;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the newer set is not retained: {retained:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    publishing.stop().await;
    deployment
        .server
        .settle_bifrost_outbox()
        .await
        .expect("history settles");
    let generations = deployment
        .generations_as(&deployment.jwt, 61)
        .await
        .expect("generations read");
    let lost_generation = generations
        .iter()
        .find(|generation| generation.id == retried.generation.to_string())
        .expect("the lost generation is recorded");
    assert_eq!(
        lost_generation.members,
        sorted(ids(&lost_rows)),
        "the lost generation names its whole set"
    );
    let selected: Vec<Uuid> = {
        let mut conn = deployment.conn().await;
        let selected = sqlx::query_scalar(
            "SELECT execution_id FROM wyrd.verification_queue
              WHERE execution_id = ANY($1) AND accepted_revision IS NOT NULL",
        )
        .bind(ids(&lost_rows))
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("selections read");
        conn.commit().await.expect("read commits");
        selected
    };
    assert!(
        selected.len() < lost_rows.len(),
        "the lost input is never activated: {selected:?}"
    );
    assert_eq!(
        current(&generations, &retained),
        Some((newer.generation.to_string(), true)),
        "the retried older set does not become current"
    );
}

/// The answer to `POST /v1/tenants/{slug}/verification/reviews/{read}` as the
/// caller holding `jwt`.
///
/// # Panics
/// Panics when the request cannot be served or its answer is not JSON.
async fn review_read(
    server: &WyrdTestServer,
    slug: &str,
    jwt: &str,
    read: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("/v1/tenants/{slug}/verification/reviews/{read}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("request builds");
    let response = server
        .oneshot_authenticated(jwt, request)
        .await
        .expect("read responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("body reads");
    (
        status,
        serde_json::from_slice(&bytes).expect("the answer is JSON"),
    )
}

/// Two reviews of one head commit stay two reviews through the typed reads:
/// each lists its own admitted and refused Verifiers, pages newest first and
/// then by Verifier without a gap or repeat, and pins its members to its own
/// generation. The list and history each spend one Bifrost statement and a
/// member page at most three, at 1 and at 50 rows, with no catalog or Card
/// metadata statement once warm. A caller outside the recorded Repository
/// learns no identifier, count or content.
///
/// # Panics
/// Panics when reviews of one head merge, a page repeats or drops a row, a
/// foreign cursor is served, a read exceeds its budget, or a denied caller
/// learns anything.
#[tokio::test(flavor = "multi_thread")]
async fn typed_review_reads_keep_each_review_apart_within_budget() {
    use wyrd_runtime::Permission;
    use wyrd_spec::auth::{CardPermissionScope, PermissionScope};
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::CardName;

    const TENANT: &str = "test-tenant-1";
    // Rejects without reading the pull request, so its judgment is real.
    const REJECTS: &str = "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: m-00\n  version: 1.0.0\nspec:\n  description: The answer is approve.\n  steps:\n    - id: answer\n      action:\n        kind: code\n        entrypoint: review\n        source: {inline: \"def review():\\n    return 'reject'\\n\"}\n  requirements:\n    - id: approves\n      statement: The answer is approve\n      check: {kind: assert, path: steps.answer.output, operator: equals, expected: approve}\n";

    let capture = wyrd_testing::StatementCapture::installed(&["search_reviews", "review_members"]);
    let mut deployment = Deployment::start_with(true).await;
    let started = chrono::Utc::now();

    // 51 reviews by the two-Verifier policy fill more than one list page.
    deployment
        .mock
        .set_pull_request(REPOSITORY, 71, PullRequest::open(REPOSITORY, "b1", "h1"));
    {
        let github = deployment.github(&deployment.jwt).await;
        for index in 0..51 {
            github
                .review_pull_request(&deployment.review(71), &format!("typed-71-{index}"))
                .await
                .expect("the review is accepted");
        }
    }

    // A policy of 51 Verifiers whose owner may later run only two of them.
    let runs = |name: &str| {
        Permission::verifier_run_any().at(PermissionScope::Card(CardPermissionScope::family(
            CardKind::Verifier,
            CardName::new(name).expect("name"),
        )))
    };
    deployment
        .server
        .seed_role("typed_review_owner", &[runs("m-00"), runs("m-01")])
        .await
        .expect("role seeds");
    let owner = deployment
        .server
        .bootstrap_user("typed-review-owner", &[])
        .await
        .expect("owner bootstraps");
    for role in ["editor", "typed_review_owner"] {
        deployment
            .server
            .grant_role(&owner, role)
            .await
            .expect("role grants");
    }
    let Bootstrap::User { jwt: owner_jwt, .. } = &owner else {
        panic!("user bootstrap returned a non-user principal");
    };
    let editor_jwt = std::mem::replace(&mut deployment.jwt, owner_jwt.clone());
    let names: Vec<String> = (0..51).map(|index| format!("m-{index:02}")).collect();
    let files: Vec<(String, String)> = names
        .iter()
        .map(|name| {
            let card = if name == "m-00" {
                REJECTS.to_owned()
            } else {
                review_verifier(name)
            };
            (format!("{name}.yaml"), card)
        })
        .collect();
    let bindings = names
        .iter()
        .map(|name| {
            format!("    - verifier: ./{name}.yaml\n      runs_on: {{kind: pull_request}}\n")
        })
        .collect::<Vec<_>>()
        .concat();
    deployment
        .declare_files(
            &files
                .iter()
                .map(|(file, card)| (file.as_str(), card.clone()))
                .collect::<Vec<_>>(),
            &format!(
                "apiVersion: wyrd/v1\nkind: Repository\nmetadata:\n  name: policy\n  version: 1.1.0\nspec:\n  repository_id: \"4242\"\n  verified_by:\n{bindings}"
            ),
            "typed-review-policy",
        )
        .await;
    deployment.jwt = editor_jwt;
    deployment
        .server
        .revoke_role(&owner, "editor")
        .await
        .expect("role revokes");

    // One head reviewed twice, the first settled before the second.
    deployment
        .mock
        .set_pull_request(REPOSITORY, 70, PullRequest::open(REPOSITORY, "b1", "h1"));
    let mut reviewed = Vec::new();
    for key in ["typed-70-a", "typed-70-b"] {
        let response = deployment
            .github(&deployment.jwt)
            .await
            .review_pull_request(&deployment.review(70), key)
            .await
            .expect("the review is accepted");
        reviewed.push(response.generation.to_string());
        deployment.settled(70..=70).await;
    }
    deployment
        .server
        .flush_bifrost()
        .await
        .expect("reviews publish");
    let [older, newer] = [reviewed[0].clone(), reviewed[1].clone()];

    let pull_request = json!({
        "host": deployment.mock.host(),
        "repository_id": REPOSITORY.to_string(),
        "number": 70,
    });
    let window = json!({
        "kind": "window",
        "from": started - Duration::hours(1),
        "to": started + Duration::hours(1),
    });
    let history = json!({ "kind": "pull_request", "pull_request": pull_request });
    let Bootstrap::User { jwt: reader, .. } = deployment
        .server
        .bootstrap_user("typed-review-reader", &["viewer"])
        .await
        .expect("reader bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let as_reader = async |read: &str, body: Value| {
        review_read(&deployment.server, TENANT, &reader, read, &body).await
    };
    let generations = |page: &Value| -> Vec<String> {
        page["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| item["generation"].as_str().expect("generation").to_owned())
            .collect()
    };

    // The workspace list: 53 reviews over two pages, newest first.
    let (status, first) = as_reader("search", json!({ "scope": window })).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["items"].as_array().map(Vec::len), Some(50));
    let (status, rest) = as_reader(
        "search",
        json!({ "scope": window, "cursor": first["next_cursor"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rest}");
    assert!(rest["next_cursor"].is_null(), "{rest}");
    let mut listed = generations(&first);
    listed.extend(generations(&rest));
    assert_eq!(listed.len(), 53);
    assert_eq!(
        listed
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        53,
        "no review repeats across pages"
    );
    assert_eq!(listed[..2], [newer.clone(), older.clone()]);
    for (item, generation) in [(0, &newer), (1, &older)] {
        let item = &first["items"][item];
        assert_eq!(item["generation"], **generation);
        assert_eq!(item["head_sha"], "h1", "both reviews are of one head");
        assert_eq!(item["pull_request"], pull_request);
        assert_eq!(item["full_name"], "acme/policy");
        assert_eq!(item["admission_cause"], "fresh_review");
        assert_eq!(item["policy"]["version"], "1.1.0");
        assert_eq!(
            (&item["admitted"], &item["refused"]),
            (&json!(2), &json!(49))
        );
    }
    assert_eq!(
        (
            &first["items"][2]["admitted"],
            &first["items"][2]["refused"]
        ),
        (&json!(2), &json!(0))
    );

    // One pull request's history holds only its own reviews.
    let (_, page) = as_reader("search", json!({ "scope": history, "limit": 1 })).await;
    assert_eq!(generations(&page), std::slice::from_ref(&newer), "{page}");
    let history_cursor = page["next_cursor"].clone();
    let (_, page) = as_reader(
        "search",
        json!({ "scope": history, "limit": 1, "cursor": history_cursor }),
    )
    .await;
    assert_eq!(generations(&page), std::slice::from_ref(&older), "{page}");
    assert!(page["next_cursor"].is_null(), "{page}");

    // Each review pages its own 50 + 1 members.
    let mut executions = std::collections::BTreeSet::new();
    let mut member_cursor = Value::Null;
    let mut first_execution = Value::Null;
    let mut last_execution = Value::Null;
    let unknown = wyrd_spec::ids::ExecutionId::new_v7().to_string();
    for generation in [&older, &newer] {
        let select = json!({ "pull_request": pull_request, "generation": generation });
        let (status, first) = as_reader("members", select.clone()).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["review"]["generation"], **generation);
        assert!(first["executions_problem"].is_null(), "{first}");
        assert!(first["judgments_problem"].is_null(), "{first}");
        let mut next = select;
        next["cursor"] = first["next_cursor"].clone();
        member_cursor = first["next_cursor"].clone();
        let (status, rest) = as_reader("members", next).await;
        assert_eq!(status, StatusCode::OK, "{rest}");
        assert!(rest["next_cursor"].is_null(), "{rest}");
        assert_eq!(
            (&rest["review"]["admitted"], &rest["review"]["refused"]),
            (&json!(2), &json!(49)),
            "counts cover the whole review on every page"
        );
        // A named execution opens the page that holds it, and pages on from there.
        for (named, page) in [
            (&rest["items"][0]["execution_id"], &rest),
            (&first["items"][49]["execution_id"], &first),
            (&json!(unknown), &first),
        ] {
            let (status, located) = as_reader(
                "members",
                json!({ "pull_request": pull_request, "generation": generation, "execution_id": named }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{located}");
            assert_eq!(&located, page, "{named}");
        }
        first_execution = first["items"][0]["execution_id"].clone();
        last_execution = rest["items"][0]["execution_id"].clone();
        let first = first["items"].as_array().expect("items");
        let rest = rest["items"].as_array().expect("items");
        assert_eq!((first.len(), rest.len()), (50, 1));
        let members: Vec<&Value> = first.iter().chain(rest).collect();
        assert_eq!(
            members
                .iter()
                .map(|member| member["verifier"]["name"].as_str().expect("name"))
                .collect::<Vec<_>>(),
            names
        );
        executions.extend(
            members
                .iter()
                .map(|member| member["execution_id"].as_str().expect("id").to_owned()),
        );
        assert_eq!(members[0]["admission"], "reserved");
        assert_eq!(
            members[0]["execution"]["status"], "completed",
            "{}",
            members[0]
        );
        assert_eq!(
            members[0]["execution"]["verdict"], "failed",
            "{}",
            members[0]
        );
        assert_eq!(
            members[0]["execution"]["failed_requirements"],
            json!(["approves"])
        );
        assert_eq!(members[1]["admission"], "reserved");
        for refused in &members[2..] {
            assert_eq!(refused["admission"], "refused");
            assert_eq!(refused["refusal_code"], "WYRD_PERMISSION_403_DENIED_RBAC");
            assert!(refused["execution"]["verdict"].is_null(), "{refused}");
        }
    }
    assert_eq!(executions.len(), 102, "the reviews share no execution");

    // A cursor continues only the selection it was issued for, and a page is
    // bounded.
    for (read, body) in [
        (
            "search",
            json!({ "scope": window, "cursor": history_cursor }),
        ),
        (
            "members",
            json!({ "pull_request": pull_request, "generation": older, "cursor": member_cursor }),
        ),
        (
            "search",
            json!({ "scope": history, "cursor": "not-a-cursor" }),
        ),
        ("search", json!({ "scope": history, "limit": 0 })),
        ("search", json!({ "scope": history, "limit": 51 })),
        (
            "members",
            json!({ "pull_request": pull_request, "generation": older, "limit": 51 }),
        ),
        (
            "members",
            json!({ "pull_request": pull_request, "generation": newer, "cursor": member_cursor,
                    "execution_id": last_execution }),
        ),
    ] {
        let (status, answer) = as_reader(read, body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {answer}");
        assert_eq!(answer["code"], "WYRD_SPEC_400_VALIDATION", "{answer}");
    }

    // Budgets hold at 1 and at 50 rows.
    let mut last = json!({ "pull_request": pull_request, "generation": newer });
    last["cursor"] = member_cursor;
    let mut long_history = history.clone();
    long_history["pull_request"]["number"] = json!(71);
    for (read, mut body, submissions, sizes) in [
        (
            "search",
            json!({ "scope": window }),
            1,
            &[(1, 1), (50, 50)][..],
        ),
        (
            "search",
            json!({ "scope": long_history }),
            1,
            &[(1, 1), (50, 50)][..],
        ),
        (
            "members",
            json!({ "pull_request": pull_request, "generation": newer }),
            3,
            &[(1, 1), (50, 50)][..],
        ),
        (
            "members",
            json!({ "pull_request": pull_request, "generation": newer, "execution_id": first_execution }),
            3,
            &[(1, 1), (50, 50)][..],
        ),
        // The last member is alone on its page and was refused, so no judgment
        // is read.
        ("members", last, 2, &[(50, 1)]),
        (
            "members",
            json!({ "pull_request": pull_request, "generation": newer, "execution_id": last_execution }),
            2,
            &[(1, 1), (50, 1)],
        ),
    ] {
        for &(limit, rows) in sizes {
            if body["cursor"].is_null() {
                body["limit"] = json!(limit);
            }
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                capture.take();
                let _ = capture.take_submissions();
                let (status, answer) = as_reader(read, body.clone()).await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert_eq!(
                    answer["items"].as_array().map(Vec::len),
                    Some(rows),
                    "{read} {body}"
                );
                assert_eq!(capture.take_submissions(), submissions, "{read} {body}");
                let product: Vec<String> = capture
                    .take()
                    .into_iter()
                    .map(|(_, sql)| sql)
                    .filter(|sql| {
                        !["BEGIN", "COMMIT", "ROLLBACK"].contains(&sql.trim())
                            && !sql.contains("set_config('app.current_tenant'")
                            && !sql.contains("wyrd.auth_")
                            && !sql.contains("platform.")
                    })
                    .collect();
                if product.is_empty() {
                    break;
                }
                assert!(
                    product
                        .iter()
                        .all(|sql| sql.contains("oracle_read_table_cut")),
                    "{read} {body} read product metadata: {product:?}"
                );
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the catalog cuts never warmed: {product:?}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }

    // A reader of only this Repository family reads the same review; a caller
    // outside it learns nothing.
    let at_repository = |name: &str| {
        Permission::executions_read_any().at(PermissionScope::Card(CardPermissionScope::family(
            CardKind::Repository,
            CardName::new(name).expect("name"),
        )))
    };
    let mut callers = std::collections::BTreeMap::new();
    for (role, permission) in [
        ("typed_review_family", at_repository("policy")),
        ("typed_review_sibling", at_repository("other")),
        ("typed_review_tables", Permission::bifrost_query_read()),
        ("typed_review_cards", Permission::card_read()),
    ] {
        let mut permissions = vec![permission];
        // A member's execution is shown only beside a grant of summaries.
        if role == "typed_review_family" {
            permissions.push(wyrd_testing::verification::execution_read(
                deployment.server.data_tenant_id(),
                vala_sql::queries::olap_catalog::ExecutionGrant::Summary,
            ));
        }
        deployment
            .server
            .seed_role(role, &permissions)
            .await
            .expect("role seeds");
        let Bootstrap::User { jwt, .. } = deployment
            .server
            .bootstrap_user(&role.replace('_', "-"), &[role])
            .await
            .expect("caller bootstraps")
        else {
            panic!("user bootstrap returned a non-user principal");
        };
        callers.insert(role, (TENANT, jwt));
    }
    let foreign = deployment
        .server
        .seed_tenant("typed-foreign")
        .await
        .expect("another tenant seeds");
    let Bootstrap::User { jwt: foreign, .. } = deployment
        .server
        .bootstrap_user_in_tenant(foreign, "typed-foreign-admin", &["admin"])
        .await
        .expect("foreign admin bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    callers.insert("foreign", ("typed-foreign", foreign));
    let (slug, family) = callers.remove("typed_review_family").expect("seeded");
    let members = json!({ "pull_request": pull_request, "generation": newer });
    let (status, page) = review_read(&deployment.server, slug, &family, "members", &members).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["review"]["refused"], 49);
    assert_eq!(page["items"][0]["execution"]["verdict"], "failed", "{page}");
    for (caller, (slug, jwt)) in &callers {
        for (read, body) in [
            ("search", json!({ "scope": window })),
            ("search", json!({ "scope": history })),
            ("members", members.clone()),
        ] {
            let (status, answer) = review_read(&deployment.server, slug, jwt, read, &body).await;
            if *caller == "typed_review_cards" {
                assert_eq!(status, StatusCode::FORBIDDEN, "{caller} {read}: {answer}");
            } else if read == "members" {
                assert_eq!(status, StatusCode::NOT_FOUND, "{caller}: {answer}");
            } else {
                assert_eq!(status, StatusCode::OK, "{caller}: {answer}");
                assert_eq!(answer, json!({ "items": [] }), "{caller}");
            }
            // The requested generation may be echoed; nothing recorded is.
            let raw = answer.to_string();
            for secret in [older.as_str(), "acme/policy", "m-00", "admitted", "refused"]
                .into_iter()
                .chain(executions.iter().map(String::as_str))
            {
                assert!(
                    !raw.contains(secret),
                    "{caller} {read} learned {secret}: {raw}"
                );
            }
        }
    }
}
