//! Verify and Drift discovery over published lifecycles: exact windows across UTC midnight, bounded cost, and plans that open
//! only the admission days a window needs.

use axum::http::Method;
use bifrost_oracle::tables::github::{AdmissionDisposition, FrozenMember, PullRequestReview};
use vala_sql::queries::olap_catalog::ExecutionGrant;
use wyrd_client::bifrost::rows::text;
use wyrd_client::environment::Environment;
use wyrd_client::{Bifrost, WyrdClient};
use wyrd_server_analytics::query::executions::ExecutionSelection;
use wyrd_server_outbox::scribe_outbox::ScribeWrite;
use wyrd_server_verification::authority::BackgroundAuthority;
use wyrd_server_verification::control::sql::VerifyPage;
use wyrd_spec::error::WyrdError;
use wyrd_spec::reference::CardRef;
use wyrd_spec::vala::query_profile::QueryExecutionProfile;
use wyrd_spec::verification::{DriftWindow, VerificationExecutionStatus};
use wyrd_sql::queries::verifier_executions::{ScheduleOutcome, VerifierExecutionQueue};
use wyrd_testing::lock_waits::forget_read_cuts;
use wyrd_testing::principal::within_propagation;
use wyrd_testing::verification::{LOSING_SCORE, PublishedLifecycle};

use super::*;
use crate::pg_durable_verifier_work::selected_progress::{admission::scheduler, reads::opened};
use crate::pg_verification_routes::{as_user, bind_at, bind_records, user};

/// The verdict and score of an execution that ended, after how long.
type Ended = (Duration, VerificationVerdict, f64);

/// A server and the Cards whose executions a test publishes.
struct Board {
    /// The server.
    server: WyrdTestServer,
    /// The tenant's seeded state.
    fixture: VerificationFixture,
    /// The Service most executions verify.
    card: CardUid,
    /// The Verifier judging them.
    verifier: CardUid,
    /// The binding they were all activated by.
    binding: BindingId,
    /// A caller who may read every execution.
    admin: String,
    /// The start of the UTC day two days ago, so whatever a test places around
    /// it has already happened.
    midnight: DateTime<Utc>,
}

impl Board {
    /// Start an empty one.
    ///
    /// # Panics
    /// Panics when the server or a fixture does not start.
    async fn start() -> Self {
        let server = Box::pin(WyrdTestServer::builder().start_bound())
            .await
            .expect("bound test server starts");
        let admin = jwt_for(&server, "published-admin", &["admin"]).await;
        let fixture = VerificationFixture::provision(server.state(), server.data_tenant_id())
            .await
            .expect("fixture provisions");
        let (card, _) = fixture.service("published-svc").await.expect("service");
        let verifier = fixture
            .drift_verifier("published-verifier")
            .await
            .expect("verifier");
        let today = Utc::now().date_naive().and_time(chrono::NaiveTime::MIN);
        Self {
            server,
            fixture,
            card,
            verifier,
            binding: BindingId::new_v7(),
            admin,
            midnight: today.and_utc() - Duration::days(2),
        }
    }

    /// A new user named `name` who may read the executions of `cards` and, of
    /// their published records, what `grants` name; with its token.
    ///
    /// # Panics
    /// Panics when the user or a grant is not made.
    async fn reader(
        &self,
        name: &str,
        cards: &[&CardUid],
        grants: &[ExecutionGrant],
    ) -> (Bootstrap, String) {
        let (id, jwt) = user(&self.server, name, &[]).await;
        let account = as_user(id, &jwt);
        for card in cards {
            bind_at(&self.server, &account, "viewer", card).await;
        }
        for grant in grants {
            bind_records(&self.server, &account, *grant).await;
        }
        (account, jwt)
    }

    /// One execution about `card`, admitted `after` midnight, which `ended` or
    /// still runs.
    fn execution<'a>(
        &'a self,
        card: &'a CardUid,
        after: Duration,
        ended: Option<Ended>,
    ) -> PublishedLifecycle<'a> {
        let admission_at = self.midnight + after;
        PublishedLifecycle::new(
            &self.fixture,
            (card, &self.verifier),
            Some(self.binding),
            admission_at,
            ended.map(|(took, verdict, score)| (admission_at + took, verdict, score)),
        )
    }

    /// The JSON answer to one request that must succeed, as `jwt`.
    ///
    /// # Panics
    /// Panics when it is refused.
    async fn read(&self, jwt: &str, path: &str, body: Option<Value>) -> Value {
        let method = body.as_ref().map_or(Method::GET, |_| Method::POST);
        let (status, answer) = send(&self.server, jwt, method, path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {answer}");
        answer
    }

    /// The body of a read over `[from, to)`, in days from midnight, with the
    /// fields of `extra`.
    ///
    /// # Panics
    /// Panics when `extra` is not an object.
    fn window(&self, (from, to): (i64, i64), extra: &Value) -> Value {
        let day = |days| self.midnight + Duration::days(days);
        let mut body = json!({"from": day(from), "to": day(to)});
        let fields = extra.as_object().expect("extra fields").clone();
        body.as_object_mut().expect("a body").extend(fields);
        body
    }

    /// The first answer `path` gives with every table cut in memory, what
    /// PostgreSQL that cost, and its Bifrost statements. A publication is
    /// announced after its flush returns and drops the cut, so the reads
    /// before may look one up.
    ///
    /// # Panics
    /// Panics when a read is refused or the cuts never warm.
    async fn measured(
        &self,
        capture: &StatementCapture,
        path: &str,
        body: Option<Value>,
    ) -> (Value, Spend, usize) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let _ = (capture.take(), capture.take_submissions());
            let answer = self.read(&self.admin, path, body.clone()).await;
            let spend = Spend::of(&capture.take());
            if spend.catalog == 0 {
                return (answer, spend, capture.take_submissions());
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the cuts never warmed: {spend:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    /// The rows of `sql`, run as `caller`.
    ///
    /// # Panics
    /// Panics when it does not run.
    async fn discovered(
        &self,
        caller: &Caller,
        sql: &str,
        params: &[QueryParam],
    ) -> Vec<BTreeMap<String, Value>> {
        let mut caller = caller.clone();
        caller.request_id = RequestId::now_v7();
        BoundedQuery::new(self.server.state().analytics().clone())
            .run_keyed(
                caller,
                sql.to_owned(),
                params.to_vec(),
                16,
                None,
                &CancellationToken::new(),
            )
            .await
            .unwrap_or_else(|error| panic!("the read runs: {error:?}\n{sql}"))
    }

    /// The operators and metrics of `sql`, run to its end as `caller`, even
    /// one production withholds them from.
    ///
    /// # Panics
    /// Panics when it does not run or returns no plan.
    async fn analyzed(&self, caller: &Caller, sql: &str, params: &[QueryParam]) -> String {
        let explained = format!("EXPLAIN ANALYZE {sql}");
        let reveal = |reveal| self.server.reveal_restricted_operators(reveal);
        reveal(true).expect("an Oracle");
        let rows = self.discovered(caller, &explained, params).await;
        reveal(false).expect("an Oracle");
        let plan = rows.iter().filter_map(|row| row.get("plan"));
        let plan: Vec<_> = plan.filter_map(Value::as_str).collect();
        assert!(!plan.is_empty(), "a plan is returned: {rows:?}");
        plan.join("\n")
    }

    /// Record that pull request `number` had `executions` admitted, or refused
    /// when never activated, under the policy of the board's own Card, whose
    /// readers may read the review. Returns the generation each is a member of,
    /// in the order given.
    ///
    /// # Panics
    /// Panics when a row does not build or the outbox refuses it.
    async fn review(&self, executions: &[&PublishedLifecycle<'_>], number: i64) -> Vec<String> {
        let tenant = self.server.data_tenant_id();
        self.server
            .ensure_builtin_table_for_test(tenant, "github", "pull_request_reviews")
            .await
            .expect("the review table exists");
        let card = |kind: &str, name: &str, uid: &CardUid| -> CardRef {
            let card = json!({"kind": kind, "name": name, "version": "1.0.0", "uid": uid});
            serde_json::from_value(card).expect("a Card reference")
        };
        let policy = card("Service", "published-svc", &self.card);
        let verifier = card("Verifier", "published-verifier", &self.verifier);
        let mut generations = Vec::new();
        for published in executions {
            let execution = published.execution();
            let generation = Uuid::now_v7().to_string();
            generations.push(generation.clone());
            let (disposition, refusal) = if published.activated {
                (AdmissionDisposition::Reserved, None)
            } else {
                let refusal = ("WYRD_PERMISSION_403_DENIED_RBAC", "refused");
                (AdmissionDisposition::Refused, Some(refusal))
            };
            let rows = PullRequestReview {
                host: "github.com",
                repository_id: "4242",
                pr_number: number,
                head_sha: "0d7c1aa",
                title: "Change",
                full_name: "acme/api",
                admission_cause: "opened",
                generation,
                observed_at_micros: self.midnight.timestamp_micros(),
                repository: &policy,
                request_key: None,
                delivery_id: Some("delivery"),
                members: vec![FrozenMember {
                    execution_id: execution.to_string(),
                    verifier: &verifier,
                    disposition,
                    refusal,
                }],
            }
            .rows()
            .expect("the review row builds");
            for row in rows {
                let staged = self.server.state().bifrost.scribe_outbox().stage(
                    tenant,
                    ScribeWrite::Fenced {
                        table: ScribeTable::PullRequestReviews,
                        batch: execution.as_uuid(),
                        row,
                        attribution: Attribution::unresolved(),
                        activity: None,
                        acked: Mutex::new(None),
                    },
                );
                assert!(staged, "the outbox accepts the review");
            }
        }
        generations
    }

    /// How many published files of `table` hold admissions of the day `days`
    /// from midnight, and how many rows all of them hold.
    ///
    /// # Panics
    /// Panics when the published files cannot be read.
    async fn stored(&self, table: &str, days: i64) -> (usize, u64) {
        let files = self
            .server
            .published_hot_files_for_test(
                self.server.data_tenant_id(),
                "bifrost.verification",
                table,
            )
            .await
            .expect("published files read");
        let day = (self.midnight + Duration::days(days))
            .format("/partition_start=%Y-%m-%dT")
            .to_string();
        (
            files
                .iter()
                .filter(|file| file.object_key.contains(&day))
                .count(),
            files.iter().map(|file| file.row_count).sum(),
        )
    }
}

/// The execution of every row under `list` in `answer`, in order.
///
/// # Panics
/// Panics when a row names none.
fn listed(answer: &Value, list: &str) -> Vec<String> {
    let rows = answer[list].as_array().expect("a list of rows");
    rows.iter()
        .map(|row| row["execution_id"].as_str().expect("an ID").to_owned())
        .collect()
}

/// The scans of stored files in `plan`, in order.
fn scans(plan: &str) -> Vec<&str> {
    plan.lines()
        .filter(|line| line.contains("DataSourceExec"))
        .collect()
}

/// How many files the scan on this line of a plan could not rule out by the
/// statistics the catalog holds, and so read.
///
/// # Panics
/// Panics when the line does not report it.
fn unpruned(scan: &str) -> usize {
    let pruned = "files_ranges_pruned_statistics=";
    let report = scan.split_once(pruned).expect("a pruning report").1;
    let matched = report.split(" matched").next().expect("a count");
    let count = matched.rsplit(' ').next().expect("a count");
    count.parse().expect("a number of files")
}

/// The identities of `executions`, in the order given.
fn ids(executions: &[&PublishedLifecycle<'_>]) -> Vec<String> {
    let ids = executions.iter();
    ids.map(|published| published.execution().to_string())
        .collect()
}

/// Every Verify and Drift read holds exactly the executions its window and
/// caller cover, once each and in order, however their versions arrive.
///
/// Executions lie on both sides of a UTC midnight: one admitted before it and
/// ended after it, one admitted before the next and ended after that, two
/// inside the day, one of them another Service's, and one still running. The
/// newest version of each arrives first, then repeats and stale ones, and the
/// answers must be the same after both. The private table then holds more than
/// one row for each, and every ended execution has a losing outcome.
///
/// # Panics
/// Panics when a read misses or repeats an execution, orders it elsewhere,
/// shows a stale version or a loser, or shows a caller another Service's.
#[tokio::test(flavor = "multi_thread")]
async fn windows_hold_each_execution_once_across_midnight() {
    use VerificationVerdict::{Failed, Inconclusive, Passed};

    let board = Board::start().await;
    let (other, _) = board.fixture.service("other-svc").await.expect("service");
    let day = Duration::days(1);
    let second = Duration::seconds(1);
    let crossing = board.execution(&board.card, -second, Some((second * 2, Failed, 1.0)));
    let inside = board.execution(&board.card, day / 3, Some((second, Passed, 2.0)));
    let foreign = board.execution(&other, day / 2, Some((second, Passed, 3.0)));
    let running = board.execution(&board.card, day / 3 * 2, None);
    let tail = board.execution(
        &board.card,
        day - second,
        Some((second * 2, Inconclusive, 4.0)),
    );
    let all = [&tail, &running, &foreign, &inside, &crossing];

    let grants = [ExecutionGrant::Summary, ExecutionGrant::Output];
    let (_, reader) = board
        .reader("published-reader", &[&board.card], &grants)
        .await;

    let (ended, unended) = (PublishedLifecycle::ENDED, PublishedLifecycle::RUNNING);
    for execution in all {
        execution.store_history().await;
        let newest = if execution.execution() == running.execution() {
            unended
        } else {
            ended
        };
        execution.publish(newest);
    }
    board.server.flush_bifrost().await.expect("Scribe flushes");

    for arrived in ["newest", "stale and repeated"] {
        if arrived == "stale and repeated" {
            for version in [1, unended] {
                for execution in all.iter().rev() {
                    execution.publish(version);
                }
                board.server.flush_bifrost().await.expect("Scribe flushes");
            }
            for execution in [&crossing, &inside, &foreign, &tail] {
                execution.publish(ended);
            }
            board.server.flush_bifrost().await.expect("Scribe flushes");
            assert_eq!(
                board.stored("executions", 0).await.1,
                19,
                "every version is stored"
            );
        }

        for (jwt, window, expected) in [
            (
                &board.admin,
                (0, 1),
                vec![&tail, &running, &foreign, &inside],
            ),
            (&board.admin, (-1, 0), vec![&crossing]),
            (&board.admin, (-1, 1), all.to_vec()),
            (&board.admin, (1, 2), vec![]),
            (&reader, (-1, 1), vec![&tail, &running, &inside, &crossing]),
        ] {
            let at = format!("{arrived} over {window:?}");
            let search = "/verification/search";
            let page = board
                .read(jwt, search, Some(board.window(window, &json!({}))))
                .await;
            assert_eq!(listed(&page, "items"), ids(&expected), "{at}: {page}");

            // Paged by two, the same rows in the same order.
            let (mut paged, mut cursor) = (Vec::new(), Value::Null);
            for _ in 0..=expected.len() / 2 {
                let request = board.window(window, &json!({"limit": 2, "cursor": cursor}));
                let page = board.read(jwt, search, Some(request)).await;
                paged.extend(listed(&page, "items"));
                cursor = page["next_cursor"].clone();
                if cursor.is_null() {
                    break;
                }
            }
            assert_eq!((paged, cursor), (ids(&expected), Value::Null), "{at}");

            let summary = board
                .read(
                    jwt,
                    "/verification/summary",
                    Some(board.window(window, &json!({}))),
                )
                .await;
            assert_eq!(
                summary["total_executions"],
                expected.len(),
                "{at}: {summary}"
            );
            let bucketed: u64 = summary["buckets"]
                .as_array()
                .expect("buckets")
                .iter()
                .filter_map(|bucket| bucket["total"].as_u64())
                .sum();
            assert_eq!(bucketed, expected.len() as u64, "{at}: {summary}");
        }

        let grouped = board
            .read(
                &board.admin,
                "/verification/search",
                Some(board.window((-1, 1), &json!({"group_by": "subject_name"}))),
            )
            .await;
        assert_eq!(
            listed(&grouped, "items"),
            ids(&[&foreign, &tail, &running, &inside, &crossing]),
            "{arrived}: {grouped}"
        );
        let by_end = json!({"sort": "ended_at", "direction": "asc"});
        let by_end = board
            .read(
                &board.admin,
                "/verification/search",
                Some(board.window((-1, 1), &by_end)),
            )
            .await;
        assert_eq!(
            listed(&by_end, "items"),
            ids(&[&crossing, &inside, &foreign, &tail, &running]),
            "{arrived}: {by_end}"
        );
        let shown = &by_end["items"];
        assert_eq!(
            [
                &shown[0]["verdict"],
                &shown[3]["verdict"],
                &shown[4]["verdict"]
            ],
            [&json!("failed"), &json!("inconclusive"), &Value::Null],
            "{arrived}: {by_end}"
        );
        assert_eq!(shown[4]["status"], "running", "{arrived}: {by_end}");

        let facets = json!({"fields": ["status", "verdict"]});
        let facets = board
            .read(
                &board.admin,
                "/verification/values",
                Some(board.window((-1, 1), &facets)),
            )
            .await;
        let counts = |facet: usize| -> BTreeMap<String, u64> {
            let values = facets["facets"][facet]["values"].as_array();
            let values = values.expect("facet values").iter();
            let count = |value: &Value| value["count"].as_u64().expect("a count");
            values
                .map(|value| {
                    (
                        value["value"].as_str().unwrap_or_default().to_owned(),
                        count(value),
                    )
                })
                .collect()
        };
        let expected = |values: &[(&str, u64)]| -> BTreeMap<String, u64> {
            values
                .iter()
                .map(|(value, count)| ((*value).to_owned(), *count))
                .collect()
        };
        assert_eq!(
            counts(0),
            expected(&[("completed", 4), ("running", 1)]),
            "{facets}"
        );
        assert_eq!(
            counts(1),
            expected(&[
                ("passed", 2),
                ("failed", 1),
                ("inconclusive", 1),
                ("__null__", 1)
            ]),
            "{facets}"
        );

        // The tail's predecessors end before it: the one admitted the day
        // before its history began first, and nothing that lost.
        let drift = format!(
            "/verification/executions/{}/drift?requirement=drift",
            tail.execution()
        );
        for (jwt, before, scores) in [
            (
                &board.admin,
                vec![&crossing, &inside, &foreign],
                vec![1.0, 2.0, 3.0],
            ),
            (&reader, vec![&crossing, &inside], vec![1.0, 2.0]),
        ] {
            let history = board.read(jwt, &drift, None).await;
            assert_eq!(
                listed(&history, "history"),
                ids(&before),
                "{arrived}: {history}"
            );
            let points = history["history"].as_array().expect("points").iter();
            let scored: Vec<_> = points
                .map(|point| point["scores"]["latency"].as_f64().expect("a score"))
                .collect();
            assert!(!scored.contains(&LOSING_SCORE), "{arrived}: {history}");
            assert_eq!(scored, scores, "{arrived}: {history}");
        }
    }
    board.server.shutdown().await.expect("the server stops");
}

/// What Verify and Drift spend does not grow with the executions a window
/// holds: with one, and with fifty on both sides of a midnight, opening with
/// both facets takes three requests and five Bifrost statements, two and three
/// without, each later page, order, grouping or facet one statement, and a
/// Drift read one for the execution and one for its predecessors. PostgreSQL is
/// asked only for one batch of Card labels.
///
/// # Panics
/// Panics when a read costs anything else at either size, does not answer for
/// every execution, or the capture misses a known catalog lookup.
#[tokio::test(flavor = "multi_thread")]
async fn discovery_costs_the_same_at_one_and_at_fifty() {
    let capture = StatementCapture::installed(HANDLERS);
    let board = Board::start().await;
    let nothing = Spend::default();
    // One lookup, and what ends the tenant-bound transaction it ran in.
    let labels = Spend {
        framing: 1,
        metadata: 1,
        ..Spend::default()
    };
    // Grouping by pull request reads a table nothing has read yet, so its
    // catalog lookup must show, or an empty log below would prove nothing.
    let cold = board.window((-1, 1), &json!({"group_by": "pull_request"}));
    let _ = capture.take();
    board
        .read(&board.admin, "/verification/search", Some(cold))
        .await;
    assert!(
        Spend::of(&capture.take()).catalog > 0,
        "the capture sees lookups"
    );

    let mut last = None;
    for size in [1_usize, 50] {
        let first = usize::from(last.is_some());
        for index in first..size {
            let minutes = i64::try_from(index).expect("a small index") - 25;
            let ended = (Duration::seconds(30), VerificationVerdict::Passed, 1.0);
            let execution = board.execution(&board.card, Duration::minutes(minutes), Some(ended));
            execution.store_history().await;
            execution.publish(PublishedLifecycle::ENDED);
            execution.publish(PublishedLifecycle::RUNNING);
            last = Some(execution.execution());
        }
        board.server.flush_bifrost().await.expect("Scribe flushes");
        let last = last.expect("an execution was published");
        let body = |extra: Value| Some(board.window((-1, 1), &extra));
        let limit = if size == 1 { 1 } else { 20 };

        let mut open = Vec::new();
        for (path, extra) in [
            ("search", json!({"include_labels": true})),
            ("summary", json!({})),
            ("values", json!({"fields": ["status", "verdict"]})),
        ] {
            let path = format!("/verification/{path}");
            let (answer, spend, statements) = board.measured(capture, &path, body(extra)).await;
            match path.rsplit('/').next() {
                Some("search") => {
                    assert_eq!(listed(&answer, "items").len(), size, "{answer}");
                    assert_eq!(answer["items"][0]["verifier_name"], "published-verifier");
                    assert_eq!(spend, labels, "at {size}");
                }
                Some("summary") => {
                    assert_eq!(answer["total_executions"], size, "{answer}");
                    assert_eq!(spend, labels, "at {size}");
                }
                _ => {
                    let counted = &answer["facets"][1]["values"][0]["count"];
                    assert_eq!(counted, size, "{answer}");
                    assert_eq!(spend, nothing, "at {size}");
                }
            }
            open.push(statements);
        }
        assert_eq!(open, [1, 2, 2], "both facets open at {size}");

        let search = "/verification/search";
        let page = json!({"limit": limit});
        let (page, _, _) = board.measured(capture, search, body(page)).await;
        assert_eq!(page["next_cursor"].is_null(), size == 1, "{page}");
        for (path, extra) in [
            (
                search,
                json!({"limit": limit, "cursor": page["next_cursor"]}),
            ),
            (
                search,
                json!({"sort": "ended_at", "direction": "asc", "limit": 50}),
            ),
            (search, json!({"group_by": "subject_name", "limit": 50})),
            ("/verification/values", json!({"fields": ["service_name"]})),
        ] {
            let (answer, spend, statements) = board.measured(capture, path, body(extra)).await;
            assert_eq!(
                (spend, statements),
                (Spend::default(), 1),
                "at {size}: {answer}"
            );
        }

        let drift = format!("/verification/executions/{last}/drift?requirement=drift");
        let (history, spend, statements) = board.measured(capture, &drift, None).await;
        let points = listed(&history, "history").len();
        assert_eq!(points, (size - 1).min(30), "{history}");
        assert_eq!((spend, statements), (Spend::default(), 2), "at {size}");
    }
    board.server.shutdown().await.expect("the server stops");
}

/// An execution refused at admission names the review that refused it, though
/// it has no input and Verify never lists it. With one such execution and with
/// fifty the answer is that execution's own generation, for one Bifrost
/// statement and nothing from PostgreSQL, from one scan that rules out every
/// file of reviews but the one holding that execution.
/// A reader of the Repository it was admitted under is answered; a reader of
/// another Card is told no more than for an execution that does not exist.
///
/// # Panics
/// Panics when another review or none is named, the read costs or scans
/// anything else, or a refusal tells a hidden execution from an absent one.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_execution_names_the_review_that_refused_it() {
    let capture = StatementCapture::installed(HANDLERS);
    let board = Board::start().await;
    let review = |execution: &str| format!("/verification/executions/{execution}/review");
    let mut refused: Vec<(String, String)> = Vec::new();
    for size in [1_usize, 50] {
        for index in refused.len()..size {
            let after = Duration::minutes(i64::try_from(index).expect("a small index"));
            let mut execution = board.execution(&board.card, after, None);
            execution.activated = false;
            execution.publish(PublishedLifecycle::ENDED);
            let generation = board.review(&[&execution], 7).await.remove(0);
            refused.push((execution.execution().to_string(), generation));
            // Ten to a file, no two files holding a common range of executions.
            if index % 10 == 0 {
                board.server.flush_bifrost().await.expect("Scribe flushes");
            }
        }
        board.server.flush_bifrost().await.expect("Scribe flushes");
        forget_read_cuts(
            &board
                .server
                .pg_fixture()
                .superuser_pool()
                .expect("superuser pool opens"),
        )
        .await;
        let (execution, generation) = &refused[0];
        let _ = capture.take();
        board.read(&board.admin, &review(execution), None).await;
        assert!(
            Spend::of(&capture.take()).catalog > 0,
            "the capture sees lookups"
        );
        let (answer, spend, statements) = board.measured(capture, &review(execution), None).await;
        assert_eq!(answer["generation"], *generation, "{answer}");
        assert_eq!(answer["execution_id"], *execution, "{answer}");
        assert_eq!(answer["pr_number"], 7, "{answer}");
        assert_eq!((spend, statements), (Spend::default(), 1), "at {size}");
    }
    assert_eq!(
        board.stored("executions", 0).await.1,
        50,
        "each refusal's end is stored"
    );
    let window = board.window((-1, 1), &json!({}));
    let page = board
        .read(&board.admin, "/verification/search", Some(window))
        .await;
    assert_eq!(listed(&page, "items"), ids(&[]), "{page}");

    let (execution, generation) = &refused[49];
    let sought = VerifySql::review_association(execution.parse().expect("an execution"));
    let caller = resolve_caller_from_jwt(&board.server, &board.admin).await;
    let plan = board.analyzed(&caller, &sought.sql, &sought.params).await;
    let [scan] = scans(&plan)[..] else {
        panic!("one scan: {plan}");
    };
    let (_, predicate) = scan.split_once("predicate: ").expect("a predicate");
    assert!(predicate.contains("execution_id@"), "{plan}");
    let files = board
        .server
        .published_hot_files_for_test(
            board.server.data_tenant_id(),
            "bifrost.github",
            "pull_request_reviews",
        )
        .await
        .expect("published files read");
    assert!(files.len() >= 5, "{} files hold the reviews", files.len());
    assert_eq!(unpruned(scan), 1, "of {} files: {plan}", files.len());

    let (_, inside) = board.reader("review-reader", &[&board.card], &[]).await;
    let answer = board.read(&inside, &review(execution), None).await;
    assert_eq!(answer["generation"], *generation, "{answer}");
    let (other, _) = board.fixture.service("other-svc").await.expect("service");
    let (_, outside) = board.reader("review-stranger", &[&other], &[]).await;
    let mut answers = Vec::new();
    for hidden in [execution.clone(), ExecutionId::new_v7().to_string()] {
        let path = review(&hidden);
        let (status, answer) = send(&board.server, &outside, Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
        answers.push((answer["code"].clone(), answer["detail"].clone()));
    }
    assert_eq!(answers[0], answers[1], "a hidden execution reads as absent");
    board.server.shutdown().await.expect("the server stops");
}

/// Each discovery statement takes one bounded scan of the private table per
/// question, and opens files of the admission days its window needs alone.
///
/// A day long past holds executions too. An admission window opens none of its
/// files, nor any of the other side of a midnight it stops at. A finish window
/// opens the day its winners were admitted on, across midnight, and still none
/// of the day long past. A scoped reader's reads open no more than anyone's,
/// and find the same history before an execution.
///
/// # Panics
/// Panics when a read opens a file of another day, scans the table without its
/// bound, or sorts more than its page.
#[tokio::test(flavor = "multi_thread")]
async fn discovery_opens_only_the_days_its_window_needs() {
    let board = Board::start().await;
    let ended = |seconds| {
        let took = Duration::seconds(seconds);
        Some((took, VerificationVerdict::Passed, 1.0))
    };
    // One file for each admission and version round, on three days.
    let long_past = Duration::days(-9);
    let elsewhere = BindingId::new_v7();
    let mut executions = Vec::new();
    for round in 0..3_i32 {
        let apart = Duration::minutes(1) * round;
        for (day, took) in [
            (long_past, 30),
            (Duration::minutes(-5), 600),
            (Duration::hours(6), 30),
        ] {
            let mut execution = board.execution(&board.card, day + apart, ended(took));
            if day == long_past {
                execution.binding = Some(elsewhere);
            }
            execution.store_history().await;
            executions.push(execution);
        }
    }
    for version in [PublishedLifecycle::ENDED, PublishedLifecycle::RUNNING] {
        for execution in &executions {
            execution.publish(version);
        }
        board.server.flush_bifrost().await.expect("Scribe flushes");
    }
    let mut stored = BTreeMap::new();
    for day in [-9, -1, 0] {
        stored.insert(day, board.stored("executions", day).await.0);
    }
    assert!(stored.values().all(|files| *files > 0), "{stored:?}");

    let caller = resolve_caller_from_jwt(&board.server, &board.admin).await;
    let grants = [ExecutionGrant::Summary, ExecutionGrant::Output];
    let (_, reader) = board
        .reader("published-reader", &[&board.card], &grants)
        .await;
    let reader = resolve_caller_from_jwt(&board.server, &reader).await;
    let (other, _) = board.fixture.service("other-svc").await.expect("service");
    let (_, both) = board
        .reader("published-reader-of-two", &[&board.card, &other], &grants)
        .await;
    let both = resolve_caller_from_jwt(&board.server, &both).await;
    let tenant = caller.data_tenant_id.to_string();
    let day = |days| board.midnight + Duration::days(days);
    for (from, to, files) in [
        (-1, 0, stored[&-1]),
        (0, 1, stored[&0]),
        (-1, 1, stored[&-1] + stored[&0]),
    ] {
        let verify =
            VerifySql::new(day(from), day(to), &VerifyFilter::default()).expect("a population");
        let request: VerifySearchRequest =
            serde_json::from_value(board.window((from, to), &json!({"limit": 50})))
                .expect("a request");
        let page = VerifyPage::new(&request).expect("a page");
        let page = verify.page(&tenant, &page).expect("a statement");
        let facet = verify
            .facet(VerifyFacetField::Verdict, None, 10, None)
            .expect("a facet");
        for (label, sql, params) in [
            ("page", page.sql, page.params),
            (
                "page opened in Query",
                page.executed_sql,
                page.executed_params,
            ),
            ("timeline", verify.timeline().sql, verify.timeline().params),
            (
                "verifiers",
                verify.top_verifiers().sql,
                verify.top_verifiers().params,
            ),
            ("facet", facet.sql, facet.params),
        ] {
            for (reads, caller) in [("anyone", &caller), ("a scoped reader", &reader)] {
                let plan = board.analyzed(caller, &sql, &params).await;
                let at = format!("{label} over ({from}, {to}) to {reads}: {plan}");
                let [scan] = scans(&plan)[..] else {
                    panic!("one scan: {at}");
                };
                assert!(scan.contains("predicate: admission_at@"), "{at}");
                assert_eq!(opened(&plan), files, "{at}");
                // What is not cut to its page puts one execution's versions
                // together, once.
                let whole: Vec<_> = plan
                    .lines()
                    .filter(|line| line.contains("SortExec:") && !line.contains("fetch="))
                    .collect();
                assert_eq!(whole.len(), 1, "{at}");
                assert!(whole[0].contains("expr=[execution_id@0 ASC]"), "{at}");
            }
        }
    }

    // Three of the six that finished on the day were admitted before it.
    let finished = ExecutionSelection::completed_range("$1", "$2").cte_sql();
    let sql = format!("{finished} SELECT execution_id FROM selected_results");
    let bounds = [0, 1].map(|days| QueryParam::String(day(days).to_rfc3339()));
    let near = stored[&-1] + stored[&0];
    for caller in [&caller, &reader] {
        let plan = board.analyzed(caller, &sql, &bounds).await;
        assert!(plan.contains("output_rows=6,"), "{plan}");
        let [sought, versions] = scans(&plan)[..] else {
            panic!("the finished, then every version of each: {plan}");
        };
        let (_, bound) = sought.split_once("predicate: ").expect("a predicate");
        assert!(bound.contains("AND ended_at@"), "{plan}");
        assert!((1..=near).contains(&unpruned(sought)), "{near}: {plan}");
        assert_eq!(unpruned(versions), near, "{plan}");
    }

    // Drift reads one execution, then its binding's: neither the day another
    // binding's were admitted on, nor the history of an execution not shown.
    let last = executions.last().expect("the last execution").execution();
    let current = VerifySql::drift_current(last);
    let before = VerifySql::drift_predecessors(&board.binding.to_string(), day(1), last);
    let mut kept = 0;
    for day in [-1, 0] {
        kept += board.stored("execution_history", day).await.0;
    }
    assert!(board.stored("execution_history", -9).await.0 > 0);
    for (label, caller, statement, files) in [
        ("current", &caller, &current, stored[&0]),
        ("current to a scoped reader", &reader, &current, stored[&0]),
        ("before", &caller, &before, near),
        ("before to a scoped reader", &reader, &before, near),
        ("before to a reader of two", &both, &before, near),
    ] {
        let plan = board
            .analyzed(caller, &statement.sql, &statement.params)
            .await;
        // The history alone holds this column; every other scan is of versions.
        let (history, versions): (Vec<_>, Vec<_>) = scans(&plan)
            .into_iter()
            .partition(|scan| scan.contains("predecessor_digest"));
        assert!(
            !history.is_empty() && versions.len() >= 2,
            "{label}: {plan}"
        );
        for (read, most) in [(versions, files), (history, kept)] {
            for scan in read {
                assert!(unpruned(scan) <= most, "{label}: at most {most}: {plan}");
            }
        }
    }

    // All of the binding's that finished before the next day, oldest first.
    let earlier = [1, 4, 7, 2, 5, 8].map(|at| json!(executions[at].execution()));
    let everyones = board.discovered(&caller, &before.sql, &before.params).await;
    let found: Vec<_> = everyones.iter().map(|row| &row["execution_id"]).collect();
    assert_eq!(found, earlier.each_ref());
    assert!(
        everyones.iter().all(|row| !row["requirements"].is_null()),
        "each has its output: {everyones:?}"
    );
    for reader in [&reader, &both] {
        let rows = board.discovered(reader, &before.sql, &before.params).await;
        assert_eq!(rows, everyones);
    }
    board.server.shutdown().await.expect("the server stops");
}

/// Finding what was published of a decided occurrence scans the lifecycle table
/// once, from the occurrence's own window on. Among thousands of executions of
/// other bindings it opens the one file that may hold it: neither one admitted
/// on an earlier day, nor one of its own day without its binding.
///
/// # Panics
/// Panics when another execution or none is named, or the read scans the table
/// twice, sorts it, or opens a file it could rule out.
#[tokio::test(flavor = "multi_thread")]
async fn a_replayed_occurrence_opens_only_files_that_may_hold_it() {
    const PER_FILE: i32 = 1_000;
    let board = Board::start().await;
    let state = board.server.state();
    let (owner, account) = board.fixture.service("replayed").await.expect("service");
    let binding = board
        .fixture
        .bind_schedule(&owner, &owner, &board.verifier, "0 2 * * *", Vec::new())
        .await
        .expect("the binding projects");
    let active = board.fixture.activate(account, &owner).await;
    active.expect("the owner activates");
    let window = DriftWindow {
        start: board.midnight - Duration::hours(1),
        end: board.midnight,
    };
    let conn = board.server.tenant_conn_for(board.server.data_tenant_id());
    let mut conn = conn.await.expect("a tenant");
    let issuer = state.auth.tenant_issuer(state.bifrost.scribe_outbox());
    let authority = BackgroundAuthority::new(issuer)
        .resolve(&mut conn, account, &owner)
        .await
        .expect("the authority reads")
        .expect("the owner is active");
    let next = window.end + Duration::days(1);
    let replayed = VerifierExecutionQueue::default()
        .prepare_scheduled(&mut conn, binding, window, &authority, window.end, next)
        .await
        .expect("the occurrence prepares")
        .expect("the binding is ready");
    drop(conn);

    // One file a day before the window, and four on the day it was admitted.
    let mut original = None;
    let mut bases = Vec::new();
    for day in [-5, -4, -3, -2, 0, 0, 0, 0] {
        let base = BindingId::new_v7();
        bases.push(base);
        for nth in 0..PER_FILE {
            let after = Duration::days(day) + Duration::seconds(1) * nth;
            let mut execution = board.execution(&board.card, after, None);
            execution.binding = Some(base);
            execution.window = Some(window);
            if day == 0 && original.is_none() {
                execution.binding = Some(binding);
                original = Some(execution.execution());
            }
            execution.publish(PublishedLifecycle::ENDED);
        }
        board.server.flush_bifrost().await.expect("Scribe flushes");
    }
    let admitted = board.stored("executions", 0).await;
    let mut earlier = 0;
    for day in [-5, -4, -3, -2] {
        earlier += board.stored("executions", day).await.0;
    }
    assert!(earlier >= 4 && admitted.0 >= 4, "{earlier}, {admitted:?}");
    assert_eq!(admitted.1, 8_000, "every version is stored");

    let tenant = board.server.data_tenant_id();
    let scheduler = scheduler(&board.server);
    scheduler.hand_back_unresolved(tenant, replayed.clone());
    let reported = scheduler.replay_pass(&CancellationToken::new()).await;
    let outcomes: Vec<_> = reported.iter().map(|tick| tick.outcome).collect();
    let named = ScheduleOutcome::Replayed {
        candidate: replayed.job.execution_id,
        original,
    };
    assert!(original.is_some(), "one is the original");
    assert_eq!(outcomes, [named]);
    // Asking for a binding of every file, earlier days included, opens those of
    // the window's own days alone; asking for one binding opens its file.
    let everywhere: Vec<_> = bases
        .into_iter()
        .map(|binding_id| {
            let mut asked = replayed.clone();
            asked.binding_id = binding_id;
            asked
        })
        .collect();
    for (asked, files) in [(&[replayed][..], 1), (&everywhere[..], admitted.0)] {
        board
            .server
            .reveal_restricted_operators(true)
            .expect("an Oracle");
        let plan = scheduler.plan_replays(tenant, asked).await;
        let plan = plan.expect("the read plans");
        assert_eq!(plan.matches("files_opened=").count(), 1, "one scan: {plan}");
        assert_eq!(opened(&plan), files, "{} asked: {plan}", asked.len());
        assert!(!plan.contains("SortExec"), "{plan}");
    }
    board.server.shutdown().await.expect("the server stops");
}

/// One execution as a caller is shown it: its ID, status, verdict and result.
type Shown = [Option<String>; 4];

/// The columns [`Shown`] holds.
const SHOWN: [&str; 4] = ["execution_id", "status", "verdict", "result_id"];

/// `execution` as a caller must be shown it, standing at `status`; its verdict
/// and result once that is an end it won.
fn known(execution: &PublishedLifecycle<'_>, status: &str) -> Shown {
    let result = execution.result().filter(|_| status == "completed");
    [
        Some(execution.execution().to_string()),
        Some(status.to_owned()),
        result.map(|_| "passed".to_owned()),
        result.map(|result| result.to_string()),
    ]
}

/// The executions of a Verify page, in order.
///
/// # Panics
/// Panics when the page lists none.
fn verified(page: &Value) -> Vec<Shown> {
    let items = page["items"].as_array().expect("items").iter();
    items
        .map(|item| SHOWN.map(|field| item[field].as_str().map(str::to_owned)))
        .collect()
}

/// The statement and binds a Verify page opens in Query.
///
/// # Panics
/// Panics when the page returns no statement.
fn in_query(page: &Value) -> (String, Vec<QueryParam>) {
    let sql = page["executed_sql"].as_str().expect("a statement");
    let params = serde_json::from_value(page["executed_params"].clone());
    (sql.to_owned(), params.expect("its binds"))
}

/// The Query page of one caller: the public query API over HTTP.
struct QueryPage(Bifrost);

impl QueryPage {
    /// The page `jwt` opens on `server`.
    ///
    /// # Panics
    /// Panics when the client does not build.
    fn of(server: &WyrdTestServer, jwt: &str) -> Self {
        let client = WyrdClient::from_environment(Environment::from([
            ("WYRD_SERVER_URL", server.base_url().expect("a URL")),
            ("WYRD_ACCESS_TOKEN", jwt),
        ]))
        .expect("a client");
        Self(Bifrost::query_only(&client))
    }

    /// Every row of `sql`, which is what the page shows and exports, and the
    /// profile of the request that ran it.
    ///
    /// # Errors
    /// Returns the code the statement is refused or fails with.
    ///
    /// # Panics
    /// Panics when a row lacks one of `fields` or the run returns no profile.
    async fn run<const N: usize>(
        &self,
        (sql, params): &(String, Vec<QueryParam>),
        fields: [&str; N],
    ) -> Result<(Vec<[Option<String>; N]>, QueryExecutionProfile), &'static str> {
        let result = self.0.sql_profiled(sql, params).await;
        let result = result.map_err(|error| WyrdError::from(error).code())?;
        let mut rows = Vec::new();
        for batch in result.batches() {
            for row in 0..batch.num_rows() {
                rows.push(fields.map(|field| text(batch, field, row).expect("a text column")));
            }
        }
        let profile = result.terminal().profile.as_deref();
        Ok((rows, profile.expect("a profile").clone()))
    }

    /// The code `request`'s profile is refused with, or `None` when it
    /// reopens.
    async fn reopened(&self, request: &RequestId) -> Option<&'static str> {
        let profile = self.0.profile(request).await;
        profile.err().map(|error| WyrdError::from(error).code())
    }
}

/// Opening Verify in Query reruns the caller's own statement: the same rows,
/// in the same order, with the same status, verdict and result, whether the
/// work runs with nothing else to show for it, waits, ended or was cancelled,
/// and joined to the pull request that ran it. Another Service's execution and
/// one refused before it was activated are in neither, although the pull
/// request names both. A later page moves Verify on and leaves what Query
/// opens as it was.
///
/// An ending takes the execution out of both running lists, and an older
/// version arriving after it does not bring it back. It is judged once, and
/// a cancellation never.
///
/// The statement carries no right of its own. Another reader of the same
/// Service without the summary is refused it, though its plan is cached, and
/// a reader of the summary cannot edit it into the history. Revoking the
/// summary refuses the next page, the statement and its reopened profile.
///
/// # Panics
/// Panics when the two differ from each other or from what was published, or
/// a right is gained from the statement or outlives its revocation.
#[tokio::test(flavor = "multi_thread")]
async fn open_in_query_reads_what_verify_shows() {
    /// The refusal of a source the reader holds no grant for.
    const REFUSED: &str = "WYRD_VALA_403_QUERY_FORBIDDEN";
    let board = Board::start().await;
    let (other, _) = board.fixture.service("other-svc").await.expect("service");
    let hour = Duration::hours;
    let passes = || Some((hour(1), VerificationVerdict::Passed, 1.0));
    let mut unactivated = board.execution(&board.card, hour(1), None);
    unactivated.activated = false;
    let cancelled = board.execution(&board.card, hour(2), None);
    let passed = board.execution(&board.card, hour(3), passes());
    let running = board.execution(&board.card, hour(4), passes());
    let mut waiting = board.execution(&board.card, hour(5), None);
    waiting.unended = VerificationExecutionStatus::Waiting;
    let foreign = board.execution(&other, hour(6), passes());
    // The running one stores no history yet, so its summary is all there is.
    for execution in [&cancelled, &passed, &waiting, &foreign] {
        execution.store_history().await;
    }
    for execution in [&unactivated, &cancelled, &passed, &foreign] {
        execution.publish(PublishedLifecycle::ENDED);
    }
    for execution in [&running, &waiting] {
        execution.publish(PublishedLifecycle::RUNNING);
    }
    board.review(&[&unactivated, &passed, &foreign], 7).await;
    board.server.flush_bifrost().await.expect("Scribe flushes");

    let summary = [ExecutionGrant::Summary];
    let (account, jwt) = board.reader("opener", &[&board.card], &summary).await;
    let query = QueryPage::of(&board.server, &jwt);
    let search = |extra: Value| {
        let body = board.window((0, 1), &extra);
        board.read(&jwt, "/verification/search", Some(body))
    };
    let running_only = json!({"filters": {"statuses": ["running"]}});
    let passed_now = known(&passed, "completed");
    for (label, extra, expected) in [
        (
            "everything",
            json!({}),
            vec![
                known(&waiting, "waiting"),
                known(&running, "running"),
                passed_now.clone(),
                known(&cancelled, "cancelled"),
            ],
        ),
        (
            "running",
            running_only.clone(),
            vec![known(&running, "running")],
        ),
        (
            "waiting",
            json!({"filters": {"statuses": ["waiting"]}}),
            vec![known(&waiting, "waiting")],
        ),
        (
            "a pull request's",
            json!({"filters": {"pull_requests": ["published-svc#7"]}}),
            vec![passed_now.clone()],
        ),
    ] {
        let page = search(extra).await;
        assert_eq!(verified(&page), expected, "{label}: {page}");
        let (rows, _) = query.run(&in_query(&page), SHOWN).await.expect("it opens");
        assert_eq!(rows, expected, "{label} in Query");
    }

    let first = search(json!({"limit": 1})).await;
    let next = search(json!({"limit": 1, "cursor": first["next_cursor"]})).await;
    assert_eq!(verified(&first), [known(&waiting, "waiting")], "{first}");
    assert_eq!(verified(&next), [known(&running, "running")], "{next}");
    let opened = in_query(&next);
    assert_eq!(opened, in_query(&first), "a page moves only Verify");
    let (rows, ran) = query.run(&opened, SHOWN).await.expect("it opens");
    let ran = ran.request_id;
    assert_eq!(rows, [known(&waiting, "waiting")]);

    let outputs = [ExecutionGrant::Output];
    let (_, stranger) = board.reader("outputs-only", &[&board.card], &outputs).await;
    let refused = QueryPage::of(&board.server, &stranger);
    assert_eq!(refused.run(&opened, SHOWN).await.err(), Some(REFUSED));
    for edited in [
        "SELECT execution_id FROM bifrost.verification.execution_history",
        "SELECT execution_id FROM bifrost.verification.executions \
         JOIN bifrost.verification.execution_history USING (execution_id)",
    ] {
        let edited = (edited.to_owned(), Vec::new());
        let answer = query.run(&edited, ["execution_id"]).await;
        assert_eq!(answer.err(), Some(REFUSED), "{}", edited.0);
    }

    let judged = ExecutionSelection::completed_range("$1", "$2").cte_sql();
    let judged = (
        format!(
            "{judged} SELECT execution_id, verdict, result_id FROM selected_results \
             ORDER BY ended_at"
        ),
        [0, 1]
            .map(|days| board.midnight + Duration::days(days))
            .map(|at| QueryParam::String(at.to_rfc3339()))
            .to_vec(),
    );
    let judgment = |execution: &PublishedLifecycle<'_>| {
        let [id, _, verdict, result] = known(execution, "completed");
        [id, verdict, result]
    };
    let columns = ["execution_id", "verdict", "result_id"];
    let (rows, _) = query.run(&judged, columns).await.expect("it runs");
    assert_eq!(rows, [judgment(&passed)]);

    let was_running = in_query(&search(running_only.clone()).await);
    running.store_history().await;
    for version in [PublishedLifecycle::ENDED, PublishedLifecycle::RUNNING, 1] {
        running.publish(version);
        board.server.flush_bifrost().await.expect("Scribe flushes");
        let page = search(running_only.clone()).await;
        assert_eq!(
            listed(&page, "items"),
            ids(&[]),
            "after version {version}: {page}"
        );
        let (rows, _) = query.run(&was_running, SHOWN).await.expect("it reruns");
        assert!(rows.is_empty(), "{rows:?} after version {version} in Query");
        let (rows, _) = query.run(&judged, columns).await.expect("it runs");
        assert_eq!(rows, [judgment(&passed), judgment(&running)]);
    }

    let reopens = within_propagation(&None, || query.reopened(&ran));
    assert_eq!(reopens.await, None, "its own profile reopens");
    let role = bind_records(&board.server, &account, ExecutionGrant::Summary).await;
    board
        .server
        .revoke_role(&account, &role)
        .await
        .expect("the summary is revoked");
    let rerun = within_propagation(&Some(REFUSED), || async {
        query.run(&opened, SHOWN).await.err()
    });
    assert_eq!(rerun.await, Some(REFUSED));
    assert_eq!(
        query.reopened(&ran).await,
        Some("WYRD_VALA_403_QUERY_PROFILE_FORBIDDEN")
    );
    let body = json!({"limit": 1, "cursor": first["next_cursor"]});
    let body = board.window((0, 1), &body);
    let page = (Method::POST, "/verification/search");
    let (status, answer) = send(&board.server, &jwt, page.0, page.1, Some(body)).await;
    assert_eq!(
        (status, answer["code"].as_str()),
        (StatusCode::FORBIDDEN, Some(REFUSED)),
        "{answer}"
    );
    board.server.shutdown().await.expect("the server stops");
}

/// What `profile` says of an execution, without what differs between any two
/// runs of one statement: its request and how long each part took.
///
/// # Panics
/// Panics when it is not a document of phases.
fn told(profile: &QueryExecutionProfile) -> Value {
    let mut told = serde_json::to_value(profile).expect("a document");
    let fields = told.as_object_mut().expect("an object");
    fields.remove("request_id");
    fields.remove("wall_time_ns");
    for phase in fields["phases"].as_array_mut().expect("phases") {
        phase.as_object_mut().expect("a phase").remove("elapsed_ns");
    }
    told
}

/// A reader of one Service learns nothing of another's execution from how its
/// statement ran: the plan, the analysis and the profile, at the terminal and
/// reopened, are those of an execution that does not exist, for the summary
/// and the history alike. With the operators revealed the two analyses differ,
/// so what is withheld is what would tell them apart. A reader of every
/// execution is still shown its operators.
///
/// # Panics
/// Panics when the hidden execution can be told from the absent one, or
/// nothing would tell them apart if it were not withheld.
#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_execution_explains_like_an_absent_one() {
    let board = Board::start().await;
    let (other, _) = board.fixture.service("other-svc").await.expect("service");
    let ended = || Some((Duration::hours(1), VerificationVerdict::Passed, 1.0));
    let own = board.execution(&board.card, Duration::hours(1), ended());
    let hidden = board.execution(&other, Duration::hours(2), ended());
    for execution in [&own, &hidden] {
        execution.store_history().await;
        execution.publish(PublishedLifecycle::ENDED);
    }
    board.server.flush_bifrost().await.expect("Scribe flushes");
    let grants = [
        ExecutionGrant::Summary,
        ExecutionGrant::Input,
        ExecutionGrant::Progress,
        ExecutionGrant::Output,
    ];
    let (_, jwt) = board.reader("explainer", &[&board.card], &grants).await;
    let scoped = QueryPage::of(&board.server, &jwt);
    let admin = QueryPage::of(&board.server, &board.admin);
    let reveal = |reveal| {
        let revealed = board.server.reveal_restricted_operators(reveal);
        revealed.expect("an Oracle");
    };
    let plan = ["plan_type", "plan"];

    for table in ["executions", "execution_history"] {
        let of = |mode: &str, id: &str| {
            let sql = format!(
                "{mode}SELECT execution_id FROM bifrost.verification.{table} \
                 WHERE execution_id = '{id}'"
            );
            (sql, Vec::new())
        };
        let hidden = hidden.execution().to_string();
        let absent = ExecutionId::new_v7().to_string();
        let own = own.execution().to_string();
        for (id, reader, found) in [
            (&hidden, &admin, true),
            (&own, &scoped, true),
            (&hidden, &scoped, false),
        ] {
            let (rows, _) = reader
                .run(&of("", id), ["execution_id"])
                .await
                .expect("rows");
            assert_eq!(!rows.is_empty(), found, "{table}: {rows:?}");
        }
        for mode in ["", "EXPLAIN ", "EXPLAIN ANALYZE "] {
            let mut answers = Vec::new();
            for id in [&hidden, &absent] {
                let sql = of(mode, id);
                let (rows, profile) = if mode.is_empty() {
                    let (rows, profile) =
                        scoped.run(&sql, ["execution_id"]).await.expect("it runs");
                    (format!("{rows:?}"), profile)
                } else {
                    let (rows, profile) = scoped.run(&sql, plan).await.expect("it runs");
                    (format!("{rows:?}"), profile)
                };
                let reopens = within_propagation(&None, || scoped.reopened(&profile.request_id));
                assert_eq!(reopens.await, None, "its profile was recorded");
                let recorded = scoped.0.profile(&profile.request_id).await;
                let recorded = recorded.expect("it reopens").profile;
                assert_eq!(told(&recorded), told(&profile), "{table} {mode}");
                assert_eq!(recorded.nodes.len(), 1, "{table} {mode}: {recorded:?}");
                answers.push((rows.replace(id, "<id>"), told(&profile)));
            }
            assert_eq!(answers[0], answers[1], "{table} {mode}");
        }

        let analyze = "EXPLAIN ANALYZE ";
        reveal(true);
        let (seen, _) = scoped
            .run(&of(analyze, &hidden), plan)
            .await
            .expect("it runs");
        let (gone, _) = scoped
            .run(&of(analyze, &absent), plan)
            .await
            .expect("it runs");
        reveal(false);
        // What the scans themselves returned, before the reader's row limit.
        let scanned = |rows: &[[Option<String>; 2]]| -> Vec<String> {
            let plan = rows[0][1].clone().expect("a plan");
            let rows = scans(&plan).into_iter().filter_map(|scan| {
                let (_, rows) = scan.split_once("output_rows=")?;
                Some(rows.split([',', ']']).next()?.to_owned())
            });
            rows.collect()
        };
        assert_ne!(scanned(&seen), scanned(&gone), "{table}: {seen:?} {gone:?}");
        let (shown, profile) = admin
            .run(&of(analyze, &hidden), plan)
            .await
            .expect("it runs");
        let shown = shown[0][1].clone().expect("a plan");
        assert!(!scans(&shown).is_empty(), "{shown}");
        assert!(profile.nodes.len() > 1, "{profile:?}");
    }
    board.server.shutdown().await.expect("the server stops");
}
