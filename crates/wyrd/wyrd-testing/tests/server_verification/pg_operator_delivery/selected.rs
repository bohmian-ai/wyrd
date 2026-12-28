//! One scheduled verdict delivered while discovery still lacks it, on a queue
//! that selects progress.
//!
//! [`FanOut`] is the binding, receivers and expectations this journey shares
//! with the ordinary one, so both stores answer the same assertions.

use wyrd_client::environment::Environment;
use wyrd_client::{Bifrost, WyrdClient, bifrost::rows::text};

use super::*;

/// The table every lifecycle version is published to.
const EXECUTIONS: &str = "bifrost.verification.executions";

/// What SQL shows of one execution: its status, result and verdict.
type Shown = (String, Option<String>, Option<String>);

/// A due binding with one reaction per provider outcome, and its receivers.
pub(super) struct FanOut {
    /// The Service owning the binding.
    owner: CardUid,
    /// A Slack message the provider accepts.
    posted: Attached,
    /// A Slack message to a channel the provider does not know.
    gone: Attached,
    /// A PagerDuty page the provider accepts.
    paged: Attached,
    /// An HTTP request the endpoint accepts.
    hooked: Attached,
    /// An HTTP request the endpoint rate-limits for 90 seconds.
    limited: Attached,
    /// An HTTP request the endpoint redirects to another origin.
    moved: Attached,
}

impl Delivery {
    /// Mount every receiver and declare the Service `owner`, whose due binding
    /// reacts to a failure once per receiver.
    ///
    /// # Panics
    /// Panics when a destination or the binding cannot be stored.
    pub(super) async fn fan_out(&self) -> FanOut {
        let origin = self.mock.uri();
        Mock::given(method("POST"))
            .and(path("/slack"))
            .and(body_partial_json(json!({ "channel": "CGONE" })))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "ok": false, "error": "channel_not_found" })),
            )
            .with_priority(1)
            .mount(&self.mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/slack"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
            .mount(&self.mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/pagerduty"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({ "status": "success" })))
            .mount(&self.mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/hook/limited"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "90"))
            .mount(&self.mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/hook/moved"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("Location", "https://elsewhere.example.com/x"),
            )
            .mount(&self.mock)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&self.mock)
            .await;

        let posted = self.reaction("posted", slack("C0123456789")).await;
        let gone = self.reaction("gone", slack("CGONE")).await;
        let paged = self
            .reaction(
                "paged",
                json!({ "kind": "notify", "channel": { "kind": "pager_duty",
                        "connection": "ops-pagerduty", "route": "retention",
                        "severity": "warning", "summary": "{{verifier_ref}} failed" } }),
            )
            .await;
        let hooked = self
            .reaction("hooked", hook(&origin, "/hook/{{subject_uid}}"))
            .await;
        let limited = self
            .reaction("limited", hook(&origin, "/hook/limited"))
            .await;
        let moved = self.reaction("moved", hook(&origin, "/hook/moved")).await;
        let owner = self
            .fail_binding(
                "owner",
                &[&posted, &gone, &paged, &hooked, &limited, &moved],
            )
            .await;
        FanOut {
            owner,
            posted,
            gone,
            paged,
            hooked,
            limited,
            moved,
        }
    }

    /// The dispatches of the [`FanOut`] execution `run`, once each was
    /// attempted.
    ///
    /// # Panics
    /// Panics when one never is.
    pub(super) async fn attempted(&self, run: ExecutionId) -> BTreeMap<String, DispatchRow> {
        self.wait_dispatches(run, 6, |row| {
            matches!(row.status.as_str(), "delivered" | "failed" | "retrying")
        })
        .await
    }

    /// Start a server on a queue that selects progress, with the providers
    /// connected and what its runtimes publish under the returned fault.
    ///
    /// # Panics
    /// Panics when the server does not serve that queue or a fixture fails.
    async fn start_selecting() -> (Self, PublicationFault) {
        let builder = WyrdTestServer::builder().with_selected_progress_for_test();
        let mut delivery = Box::pin(Self::boot_from(builder)).await.connected().await;
        assert!(
            delivery.server.state().postgres.wyrd().selects_progress(),
            "the isolated queue is installed"
        );
        for table in ["execution_history", "executions"] {
            delivery
                .server
                .ensure_builtin_table_for_test(delivery.seed.tenant(), "verification", table)
                .await
                .expect("the isolated table exists");
        }
        let fault = PublicationFault::default();
        delivery.publication = Some(fault.clone());
        (delivery, fault)
    }

    /// Age the due occurrence of `owner` past the scheduler's 30-second claim
    /// delay, so its next pass claims it.
    ///
    /// # Panics
    /// Panics when `owner` does not have exactly one binding.
    async fn elapse(&self, owner: &CardUid) {
        let aged = sqlx::query(
            "UPDATE wyrd.verification_bindings \
                SET next_run_at = next_run_at - INTERVAL '30 seconds' WHERE owner_card_uid = $1",
        )
        .bind(owner.as_uuid())
        .execute(&self.assertion)
        .await
        .expect("the occurrence ages");
        assert_eq!(aged.rows_affected(), 1);
    }

    /// The whole queue row of `run`, once the publisher was acknowledged for
    /// its last lifecycle version as `status`.
    ///
    /// # Panics
    /// Panics when that never happens within [`WAIT`].
    async fn acknowledged(&self, run: ExecutionId, status: &str) -> Value {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let row: Value = sqlx::query_scalar(
                "SELECT to_jsonb(q) FROM wyrd.verification_queue q WHERE execution_id = $1",
            )
            .bind(run.as_uuid())
            .fetch_one(&self.assertion)
            .await
            .expect("the queue row reads");
            if row["status"] == status && row["publication_pending"] == false {
                return row;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{run} is never acknowledged as {status}: {row}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Every row of `sql`, each its `fields` as text, as the administrator
    /// queries it once everything Scribe accepted is readable.
    ///
    /// # Panics
    /// Panics when the query is refused or a field is not text.
    async fn sql<const N: usize>(&self, sql: &str, fields: [&str; N]) -> Vec<[Option<String>; N]> {
        self.server.flush_bifrost().await.expect("Scribe flushes");
        let client = WyrdClient::from_environment(Environment::from([
            ("WYRD_SERVER_URL", self.server.base_url().expect("a URL")),
            ("WYRD_ACCESS_TOKEN", self.jwt.as_str()),
        ]))
        .expect("a client");
        let result = Bifrost::query_only(&client)
            .sql(sql, &[])
            .await
            .expect("the query runs");
        let mut rows = Vec::new();
        for batch in result.batches() {
            for row in 0..batch.num_rows() {
                rows.push(fields.map(|field| text(batch, field, row).expect("a text column")));
            }
        }
        rows
    }

    /// Every execution public SQL shows.
    ///
    /// # Panics
    /// Panics when the query fails or shows an execution twice.
    async fn shown(&self) -> BTreeMap<String, Shown> {
        let rows = self
            .sql(
                &format!("SELECT execution_id, status, result_id, verdict FROM {EXECUTIONS}"),
                ["execution_id", "status", "result_id", "verdict"],
            )
            .await;
        let count = rows.len();
        let shown: BTreeMap<_, _> = rows
            .into_iter()
            .map(|[execution, status, result, verdict]| {
                let status = status.expect("a status");
                (execution.expect("an execution"), (status, result, verdict))
            })
            .collect();
        assert_eq!(shown.len(), count, "one row per execution");
        shown
    }

    /// The executions whose output public SQL shows in their history, sorted.
    ///
    /// # Panics
    /// Panics when the query fails.
    async fn outputs(&self) -> Vec<String> {
        let sql = "SELECT execution_id FROM bifrost.verification.execution_history \
                   WHERE kind = 'output' ORDER BY execution_id";
        self.sql(sql, ["execution_id"])
            .await
            .into_iter()
            .map(|[execution]| execution.expect("an execution"))
            .collect()
    }

    /// What inspection serves of `run`: its status and its details.
    ///
    /// # Panics
    /// Panics when either read is refused.
    async fn live(&self, run: ExecutionId) -> [Value; 2] {
        let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{run}");
        let mut served = [Value::Null, Value::Null];
        for (served, uri) in served
            .iter_mut()
            .zip([uri.clone(), format!("{uri}/details")])
        {
            let (status, body) = self.call(Method::GET, &uri, None).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            *served = body;
        }
        served
    }
}

impl FanOut {
    /// Check that every dispatch in `rows` of the execution `run` settled on
    /// its own and each receiver got exactly its request, with its tenant
    /// credential, authored target and stable identity.
    ///
    /// # Panics
    /// Panics when a dispatch settled differently or a request differs.
    pub(super) async fn check(
        &self,
        delivery: &Delivery,
        run: ExecutionId,
        rows: &BTreeMap<String, DispatchRow>,
    ) {
        let Self {
            owner,
            posted,
            gone,
            paged,
            hooked,
            limited,
            moved,
        } = self;
        let settled = |uid: &Attached| {
            let row = &rows[&uid.digest];
            (row.status.as_str(), row.attempts, row.error_code.as_deref())
        };
        assert_eq!(settled(posted), ("delivered", 1, None));
        assert_eq!(settled(gone), ("failed", 1, Some("provider_rejected")));
        assert_eq!(settled(paged), ("delivered", 1, None));
        assert_eq!(settled(hooked), ("delivered", 1, None));
        assert_eq!(
            settled(limited),
            ("retrying", 1, Some("provider_transient"))
        );
        assert_eq!(settled(moved), ("failed", 1, Some("destination_rejected")));
        let wait = rows[&limited.digest].delay.expect("retry is scheduled");
        assert!(
            (89.0..=91.0).contains(&wait),
            "Retry-After 90s over the 30s backoff: {wait}"
        );

        let slack_posts = delivery.requests("/slack").await;
        assert_eq!(slack_posts.len(), 2);
        for post in &slack_posts {
            assert_eq!(
                post.headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok()),
                Some(format!("Bearer {SLACK_TOKEN}").as_str())
            );
        }
        let channels: Vec<Value> = slack_posts
            .iter()
            .map(|post| post.body_json::<Value>().expect("slack JSON")["channel"].clone())
            .collect();
        assert!(channels.contains(&json!("C0123456789")) && channels.contains(&json!("CGONE")));

        let pages = delivery.requests("/pagerduty").await;
        assert_eq!(pages.len(), 1);
        let page: Value = pages[0].body_json().expect("pagerduty JSON");
        assert_eq!(page["routing_key"], PAGER_KEY);
        assert_eq!(page["event_action"], "trigger");
        assert_eq!(
            page["dedup_key"],
            rows[&paged.digest].dispatch_id.to_string(),
            "an unauthored dedup key is the stable dispatch ID"
        );
        assert_eq!(page["payload"]["custom_details"]["wyrd_route"], "retention");
        assert_eq!(page["payload"]["severity"], "warning");

        let hooks = delivery
            .requests(&format!("/hook/{}", owner.as_uuid()))
            .await;
        assert_eq!(hooks.len(), 1, "the effective URL renders the subject UID");
        let hook_request = &hooks[0];
        assert_eq!(
            hook_request
                .headers
                .get("x-api-key")
                .and_then(|v| v.to_str().ok()),
            Some(HOOK_KEY)
        );
        assert_eq!(
            hook_request
                .headers
                .get("idempotency-key")
                .and_then(|v| v.to_str().ok()),
            Some(rows[&hooked.digest].dispatch_id.to_string().as_str())
        );
        let hook_body: Value = hook_request.body_json().expect("hook JSON");
        assert_eq!(hook_body["verdict"], "failed");
        assert_eq!(hook_body["execution"], run.as_uuid().to_string());
    }
}

/// A scheduled failure is judged once and delivered to every receiver while
/// discovery has not been told that it ended. Inspection already serves the
/// completed result; public SQL still shows the execution running, although
/// it shows an earlier failure of the same Verifier in full. The refused
/// receivers settle beside the successful ones before anything is published.
/// Once the end is published, SQL shows that same result and verdict. A later
/// occurrence of another Service then runs, is judged and is delivered by the
/// same runtime, and nothing of the first execution moves or is sent again.
///
/// # Panics
/// Panics when delivery waits for publication, SQL shows the end early or
/// another result, or a later pass repeats the occurrence, the judgment, a
/// dispatch or a request.
#[tokio::test]
async fn failed_verdict_reaches_every_provider_before_it_is_published() {
    let (delivery, fault) = Delivery::start_selecting().await;
    // One outcome more than there are occurrences, so a repeated judgment
    // takes it and is counted.
    let script = failing_script(4);
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &script,
        &CapabilityCrash::default(),
    );

    let owner = delivery.fail_binding("prior", &[]).await;
    delivery.elapse(&owner).await;
    let prior = delivery.new_run(&[]).await;
    delivery.acknowledged(prior, "completed").await;
    let [ended, _] = delivery.live(prior).await;
    let failed = |served: &Value| -> Shown {
        assert_eq!(served["status"], "completed", "{served}");
        assert_eq!(served["result"]["outcome"]["verdict"], "failed", "{served}");
        let result = served["result_id"].as_str().expect("a result");
        (
            "completed".to_owned(),
            Some(result.to_owned()),
            Some("failed".to_owned()),
        )
    };
    let earlier = (prior.to_string(), failed(&ended));
    assert_eq!(delivery.shown().await, BTreeMap::from([earlier.clone()]));

    // The start is published before the verdict exists, so only the end is
    // kept from storage.
    script.hold();
    let fan_out = delivery.fan_out().await;
    delivery.elapse(&fan_out.owner).await;
    let run = delivery.new_run(&[prior]).await;
    delivery.acknowledged(run, "running").await;
    fault.withhold_after(EXECUTIONS, 0);
    script.release();

    let rows = delivery.attempted(run).await;
    fan_out.check(&delivery, run, &rows).await;
    let settled = delivery.acknowledged(run, "completed").await;
    let live = delivery.live(run).await;
    let ended = failed(&live[0]);
    assert_ne!(ended.1, earlier.1.1, "each execution has its own result");
    let unfinished = ("running".to_owned(), None, None);
    assert_eq!(
        delivery.shown().await,
        BTreeMap::from([earlier.clone(), (run.to_string(), unfinished)]),
        "SQL lacks the end that was already delivered"
    );
    assert_eq!(delivery.outputs().await, [prior.to_string()]);

    let scribe = delivery.server.state().bifrost.scribe().expect("a Scribe");
    let released = fault.restore(scribe.scribe().as_ref(), 0).await;
    assert!(released.expect("Scribe accepts the end") > 0);
    let published = BTreeMap::from([earlier, (run.to_string(), ended)]);
    assert_eq!(delivery.shown().await, published);
    assert_eq!(
        delivery.outputs().await,
        [prior.to_string(), run.to_string()]
    );

    let sent = delivery.ledger().await;
    let next = delivery
        .reaction("next", hook(&delivery.mock.uri(), "/hook/next"))
        .await;
    let owner = delivery.fail_binding("next", &[&next]).await;
    delivery.elapse(&owner).await;
    let later = delivery.new_run(&[prior, run]).await;
    delivery
        .wait_dispatches(later, 1, |row| row.status == "delivered")
        .await;
    delivery.acknowledged(later, "completed").await;
    running.stop().await;

    assert_eq!(
        delivery.seed.executions().await.expect("executions read"),
        [prior, run, later],
        "each occurrence ran once"
    );
    assert_eq!(script.entered(), 3, "each execution was judged once");
    assert_eq!(delivery.acknowledged(run, "completed").await, settled);
    assert_eq!(delivery.live(run).await, live);
    assert_eq!(delivery.dispatches(run).await, rows);
    let resent = delivery.ledger().await;
    assert_eq!(resent[..sent.len()], sent[..]);
    let added: Vec<_> = resent[sent.len()..]
        .iter()
        .map(|(_, url, _)| url.as_str())
        .collect();
    assert_eq!(added.len(), 1, "only the later occurrence sent: {added:?}");
    assert!(added[0].ends_with("/hook/next"), "{added:?}");
    let shown = delivery.shown().await;
    assert_eq!(shown[&run.to_string()], published[&run.to_string()]);
    delivery.server.shutdown().await.expect("the server stops");
}
