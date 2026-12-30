//! Removal of settled jobs by the real worker, and everything that outlives
//! them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;
use uuid::Uuid;
use wiremock::MockServer;
use wyrd_runtime::Permission;
use wyrd_server_verification::fault::PublicationFault;
use wyrd_server_verification::scheduler::GroupHandoff;
use wyrd_server_verification::{CapabilityCrash, RuntimeLimits};
use wyrd_spec::ids::{DataTenantId, ExecutionId};
use wyrd_sql::queries::verifier_executions::VerifierExecutionQueue;
use wyrd_testing::github::{GithubAppMock, PullRequest};
use wyrd_testing::server_journeys::github_pr::{Deployment, REPOSITORY};
use wyrd_testing::verification::{VerificationFixture, failing_script};
use wyrd_testing::{StatementCapture, WyrdTestServer, WyrdTestServerBuilder};

use super::publication::EXECUTIONS;
use super::{GATE, HISTORY, Site, WAIT, agent_turn, held, successor};
use crate::pg_operator_delivery::{Delivery, attempts, endpoints, slack};
use crate::pg_verification_groups::Support;
use crate::pg_verification_routes::{
    answer_is_one, decisions, enqueue, execute, execution_id, run_decision, tallied, user,
    visible_details,
};
use crate::pg_verification_runtime::Harness;

/// As many jobs as the worker reads in one page.
const PAGE: usize = 64;
/// The pull request the journey reviews.
const NUMBER: u64 = 8;

/// The settings every process of the journey's server starts with.
fn installation(github: &GithubAppMock, hooks: &MockServer) -> WyrdTestServerBuilder {
    WyrdTestServer::builder()
        .with_github_app_for_test(github)
        .with_provider_endpoints_for_test(endpoints(hooks))
        // An approval waits no longer than its execution may take.
        .with_verification_runtime_limits_for_test(RuntimeLimits {
            execution_timeout: Duration::from_hours(1),
            ..RuntimeLimits::default()
        })
}

/// Bounds of a worker that sweeps settled jobs every `interval` and delivers
/// nothing.
pub(super) fn sweeping(interval: Duration) -> RuntimeLimits {
    RuntimeLimits {
        retirement_interval: interval,
        operator_global_permits: 0,
        ..Harness::limits()
    }
}

/// Hold the removal of `execution`, once its row is locked, until the returned
/// transaction ends.
///
/// # Panics
/// Panics when the hold cannot be installed.
pub(super) async fn hold_removal(
    pool: &PgPool,
    execution: ExecutionId,
) -> Transaction<'static, Postgres> {
    for statement in [
        format!(
            "CREATE FUNCTION public.hold_removal() RETURNS trigger LANGUAGE plpgsql \
             SECURITY DEFINER AS $$ BEGIN PERFORM pg_advisory_xact_lock({GATE}); \
             RETURN OLD; END $$"
        ),
        format!(
            "CREATE TRIGGER hold_removal BEFORE DELETE ON wyrd.verification_queue \
             FOR EACH ROW WHEN (OLD.execution_id = '{execution}') \
             EXECUTE FUNCTION public.hold_removal()"
        ),
    ] {
        sqlx::query(AssertSqlSafe(statement))
            .execute(pool)
            .await
            .expect("the hold installs");
    }
    let mut gate = pool.begin().await.expect("the gate opens");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(GATE)
        .execute(&mut *gate)
        .await
        .expect("the gate is held");
    gate
}

/// The number the metric `name` last reported for `reason` in `rendered`.
///
/// # Panics
/// Panics when its value is not a number.
fn gauge(rendered: &str, name: &str, reason: &str) -> Option<f64> {
    let series = format!("{name}{{reason=\"{reason}\"}} ");
    rendered
        .lines()
        .find_map(|line| line.strip_prefix(&series))
        .map(|value| value.parse().expect("a number"))
}

/// Where Scribe stands with what it accepted over an hour ago.
#[derive(Debug, Default, PartialEq)]
struct Aged {
    /// Receipts whose WAL segment is handed off, which nothing needs.
    eligible: usize,
    /// Receipts whose WAL segment still guards rows.
    guarding: usize,
}

/// Bytes of one execution's stored history frames.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct HistoryBytes {
    /// In the revisions its newest published version selects, which readers
    /// serve.
    protected: u64,
    /// In every other revision and repeated frame, which nothing reads.
    unused: u64,
}

/// What one producer keeps in PostgreSQL about its work.
#[derive(Debug, Clone, Copy, PartialEq, sqlx::FromRow)]
struct Held {
    /// Rows, across tenants.
    rows: i64,
    /// Bytes of those rows as stored, without index entries or free space.
    bytes: i64,
}

/// What each producer keeps in its own table.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ProducerStorage {
    /// Submission keys, which go with their job.
    keys: Held,
    /// Bindings, with their schedule and latest execution.
    bindings: Held,
    /// Group selections.
    groups: Held,
    /// Pull request review members.
    reviews: Held,
    /// Operator dispatches.
    deliveries: Held,
}

/// The highest segment the shard directory `shard` records as handed off.
///
/// # Panics
/// Panics when its manifest is not JSON.
fn handed_off(shard: &Path) -> Option<u64> {
    let manifest = std::fs::read(shard.join("manifest")).ok()?;
    let manifest: Value = serde_json::from_slice(&manifest).expect("a JSON manifest");
    manifest["safe_segment"].as_u64()
}

/// Every entry of the directory `parent`, none when it is gone.
fn entries(parent: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(parent).into_iter().flatten();
    entries.flatten().map(|entry| entry.path()).collect()
}

impl Site {
    /// The WAL root of the server.
    ///
    /// # Panics
    /// Panics when it has none.
    fn wal(&self) -> &Path {
        let root = self.server.scribe_wal_root_for_test();
        root.expect("the server writes a WAL")
    }

    /// Receipts over an hour old, by what their own shard's manifest records.
    ///
    /// # Panics
    /// Panics when the receipts or a manifest cannot be read.
    async fn aged_receipts(&self) -> Aged {
        let receipts: Vec<(Uuid, i64, i16, i64)> = sqlx::query_as(
            "SELECT wal_node_id, wal_writer_epoch, wal_shard_id, wal_segment_sequence \
             FROM vala.scribe_batch_commits \
             WHERE ingested_at < statement_timestamp() - INTERVAL '1 hour'",
        )
        .fetch_all(&self.pool)
        .await
        .expect("receipts read");
        let mut aged = Aged::default();
        for (node, epoch, shard, segment) in receipts {
            let shard = self
                .wal()
                .join(node.simple().to_string())
                .join(epoch.to_string())
                .join(format!("shard-{shard:02}"));
            let segment = u64::try_from(segment).expect("a sequence");
            if handed_off(&shard).is_some_and(|safe| segment <= safe) {
                aged.eligible += 1;
            } else {
                aged.guarding += 1;
            }
        }
        aged
    }

    /// WAL segments at or below what their shard records as handed off.
    fn reclaimable(&self) -> Vec<PathBuf> {
        let nodes = entries(self.wal());
        let epochs = nodes.iter().flat_map(|node| entries(node));
        let shards = epochs.flat_map(|epoch| entries(&epoch));
        shards
            .filter_map(|shard| handed_off(&shard).map(|safe| (shard, safe)))
            .flat_map(|(shard, safe)| {
                entries(&shard).into_iter().filter(move |file| {
                    let sequence = file.file_stem().and_then(|stem| stem.to_str());
                    file.extension().is_some_and(|kind| kind == "wal")
                        && sequence
                            .and_then(|sequence| sequence.parse::<u64>().ok())
                            .is_some_and(|sequence| sequence <= safe)
                })
            })
            .collect()
    }

    /// What each execution of the tenant's stored history holds, by whether
    /// its newest published version selects it.
    ///
    /// # Panics
    /// Panics when either table cannot be read.
    async fn history_bytes(&self) -> BTreeMap<String, HistoryBytes> {
        self.server.flush_bifrost().await.expect("Scribe flushes");
        let read = async |sql: String| {
            let tenant = self.server.data_tenant_id();
            let rows = self.server.retained_system_records(tenant, sql).await;
            rows.expect("the table reads")
        };
        let ends = read(format!(
            "SELECT execution_id, accepted_digest FROM {EXECUTIONS} ORDER BY lifecycle_version"
        ))
        .await;
        let frames = read(format!(
            "SELECT execution_id, digest, predecessor_digest, CAST(ordinal AS VARCHAR) AS ordinal, \
             CAST(octet_length(data) AS VARCHAR) AS bytes \
             FROM {HISTORY} WHERE kind IN ('input', 'progress')"
        ))
        .await;
        // The newest version comes last.
        let selected: HashMap<_, _> = ends.iter().map(|end| (&end[0], &end[1])).collect();
        let parents: HashMap<_, _> = frames
            .iter()
            .map(|frame| ((&frame[0], &frame[1]), &frame[2]))
            .collect();
        let mut served = HashSet::new();
        for (execution, mut digest) in selected {
            while let Some(parent) = parents.get(&(execution, digest)) {
                served.insert((execution, digest));
                digest = parent;
            }
        }
        let mut seen = HashSet::new();
        let mut held = BTreeMap::<_, HistoryBytes>::new();
        for frame in &frames {
            let [execution, digest, _, ordinal, bytes] = &frame[..] else {
                panic!("five columns: {frame:?}");
            };
            let bytes = bytes.as_deref().map(str::parse::<u64>);
            let bytes = bytes.expect("a size").expect("a number");
            let name = execution.clone().expect("an execution");
            let held = held.entry(name).or_default();
            if served.contains(&(execution, digest)) && seen.insert((execution, digest, ordinal)) {
                held.protected += bytes;
            } else {
                held.unused += bytes;
            }
        }
        held
    }

    /// Provision `tenant` and queue the one job it has.
    ///
    /// # Panics
    /// Panics when it cannot be provisioned or its job is refused.
    async fn job_of(&self, tenant: DataTenantId) -> ExecutionId {
        self.server
            .pg_fixture()
            .seed_additional_tenant_with_uuid(tenant, "retired-quiet")
            .await
            .expect("another tenant seeds");
        let tables = self.server.ensure_builtin_tables_for_test(tenant).await;
        tables.expect("its tables exist");
        let seed = VerificationFixture::provision(self.server.state(), tenant)
            .await
            .expect("it provisions");
        let (subject, _) = seed.service("quiet-subject").await.expect("a Service");
        let check = seed.verifier("quiet-check", &answer_is_one()).await;
        let answer = serde_json::from_value(json!({"answer": {"kind": "json", "value": 1}}));
        seed.submit(
            &check.expect("a Verifier"),
            &subject,
            answer.expect("an input"),
        )
        .await
        .expect("its job is accepted")
    }

    /// Everything producers and delivery hold about their work, which removing
    /// a job must leave as it is.
    ///
    /// # Panics
    /// Panics when a table cannot be read.
    async fn decided(&self) -> Value {
        sqlx::query_scalar(
            "SELECT jsonb_build_object( \
               'bindings', (SELECT jsonb_agg(to_jsonb(b) ORDER BY b.binding_id) \
                              FROM wyrd.verification_bindings b), \
               'groups', (SELECT jsonb_agg(to_jsonb(g) ORDER BY g.execution_id) \
                            FROM wyrd.verification_group_selections g), \
               'reviews', (SELECT jsonb_agg(to_jsonb(m) ORDER BY m.execution_id) \
                             FROM wyrd.verification_pr_members m), \
               'deliveries', (SELECT jsonb_agg(to_jsonb(d) ORDER BY d.dispatch_id) \
                                FROM wyrd.operator_dispatches d))",
        )
        .fetch_one(&self.pool)
        .await
        .expect("decisions read")
    }

    /// The rows and bytes each producer keeps, counted table by table.
    ///
    /// # Panics
    /// Panics when a table cannot be read.
    async fn producer_storage(&self) -> ProducerStorage {
        let held = async |table: &str| {
            sqlx::query_as::<_, Held>(AssertSqlSafe(format!(
                "SELECT count(*) AS rows, \
                        COALESCE(sum(pg_column_size(kept.*)), 0)::bigint AS bytes \
                   FROM wyrd.{table} kept"
            )))
            .fetch_one(&self.pool)
            .await
            .expect("the producer's table reads")
        };
        ProducerStorage {
            keys: held("verification_submission_keys").await,
            bindings: held("verification_bindings").await,
            groups: held("verification_group_selections").await,
            reviews: held("verification_pr_members").await,
            deliveries: held("operator_dispatches").await,
        }
    }

    /// Every job that has not ended, with what it selected and since when.
    ///
    /// # Panics
    /// Panics when the read fails.
    async fn active(
        &self,
    ) -> Vec<(
        Uuid,
        Option<i64>,
        Option<Vec<u8>>,
        chrono::DateTime<chrono::Utc>,
    )> {
        sqlx::query_as(
            "SELECT execution_id, accepted_revision, accepted_digest, created_at \
             FROM wyrd.verification_queue WHERE settled_at IS NULL ORDER BY execution_id",
        )
        .fetch_all(&self.pool)
        .await
        .expect("active jobs read")
    }

    /// The IDs of every queued job, in order.
    ///
    /// # Panics
    /// Panics when the read fails.
    async fn jobs(&self) -> Vec<Uuid> {
        sqlx::query_scalar("SELECT execution_id FROM wyrd.verification_queue ORDER BY execution_id")
            .fetch_all(&self.pool)
            .await
            .expect("the queue reads")
    }

    /// Wait until the worker removed the job of `execution`.
    ///
    /// # Panics
    /// Panics when it is still there after [`WAIT`].
    pub(super) async fn removed(&self, execution: ExecutionId) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while let Some(row) = self.find(execution).await {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{execution} is never removed: {row:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Cancel `execution` as `jwt` and require the answer that it completed.
    ///
    /// # Panics
    /// Panics when the answer is anything else.
    async fn cancel_completed(&self, jwt: &str, execution: ExecutionId) {
        let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}/cancel");
        let (status, answer) = self.send(jwt, (Method::POST, uri), &json!({})).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["status"], "completed", "{answer}");
    }

    /// Wait until the last sweep reported `jobs` jobs held for each reason,
    /// and require the age of the oldest to be what the queue says.
    ///
    /// # Panics
    /// Panics when another count stands after [`WAIT`] or an age is off.
    async fn retained(
        &self,
        metrics: &metrics_exporter_prometheus::PrometheusHandle,
        expected: [(&str, &[ExecutionId]); 5],
    ) {
        let deadline = tokio::time::Instant::now() + WAIT;
        let counted = |rendered: &str| {
            expected.map(|(reason, _)| gauge(rendered, "wyrd_verification_retained_jobs", reason))
        };
        #[expect(clippy::cast_precision_loss, reason = "a test holds few jobs")]
        let jobs = expected.map(|(_, jobs)| Some(jobs.len() as f64));
        while counted(&metrics.render()) != jobs {
            assert!(
                tokio::time::Instant::now() < deadline,
                "reported {:?}, not {jobs:?}",
                counted(&metrics.render())
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for (reason, jobs) in expected {
            let ids: Vec<_> = jobs.iter().map(ExecutionId::as_uuid).collect();
            let oldest: f64 = sqlx::query_scalar(
                "SELECT COALESCE(EXTRACT(EPOCH FROM statement_timestamp() - min(settled_at)), 0)::float8 \
                 FROM wyrd.verification_queue WHERE execution_id = ANY($1)",
            )
            .bind(ids)
            .fetch_one(&self.pool)
            .await
            .expect("the ages read");
            let name = "wyrd_verification_retained_oldest_seconds";
            let reported = gauge(&metrics.render(), name, reason).expect("an age is reported");
            assert!(
                (reported - oldest).abs() < 15.0,
                "{reason}: reported {reported} s, the queue says {oldest} s"
            );
        }
    }
}

/// Settled jobs leave the queue through the real worker while everything that
/// was decided about them stays, across restarts.
///
/// One cohort can go: a scheduled failure whose delivery is held, a group and
/// its source, two reviews and the two they superseded, an approved release and
/// a quiet tenant's job. The other cannot: a page of jobs whose published end
/// was lost, one whose end is held before it is published, one that just ended,
/// and work still waiting for a person. The worker removes exactly the first
/// and reports why it keeps the rest. The held end is then released while
/// its removal races cancellations, a delivery passes its deadline without its
/// job, and the waiting release resumes in a new process. Last, every hold is
/// released and jobs, retry receipts and WAL segments drain to nothing.
///
/// # Panics
/// Panics when a job leaves early or stays for good, any retained result,
/// decision, delivery or waiting job changes with a removal, a reader's SQL
/// disagrees with status or shows a revision nothing selected, work is repeated
/// or recreated, or anything is left once nothing holds it.
#[tokio::test(flavor = "multi_thread")]
async fn settled_jobs_drain_and_what_was_decided_stays() {
    let metrics = wyrd_server::app::metrics::install_recorder().expect("the recorder installs");
    let (github, hooks) = (Deployment::installed_app(), MockServer::start().await);
    let builder = installation(&github, &hooks);
    let mut site = Box::pin(Site::start_from(builder, agent_turn)).await;
    let sweep = sweeping(Duration::from_millis(200));
    let idle = sweeping(Duration::from_hours(1));

    // The oldest jobs fill a page, and Scribe lost sight of how they ended.
    let mut lost = Vec::new();
    for _ in 0..PAGE {
        lost.push(site.submit_to(&site.assertion).await);
    }
    let withheld = PublicationFault::default();
    withheld.withhold_after(EXECUTIONS, 0);
    let worker = site.worker_through(withheld.clone(), idle);
    for &execution in &lost {
        site.until(execution, |row| row.status == "completed").await;
        site.cleared(execution).await;
    }
    worker.stop().await;

    // A scheduled failure whose delivery waits.
    let mut delivery = Box::pin(Delivery::on(site.server, hooks)).await;
    delivery = delivery.connected().await;
    let reaction = delivery.reaction("posted", slack("C0123456789")).await;
    delivery.fail_binding("retired-owner", &[&reaction]).await;
    let running = delivery.spawn(
        delivery.server.state(),
        &RuntimeLimits {
            retirement_interval: Duration::from_hours(1),
            operator_global_permits: 0,
            ..Delivery::limits()
        },
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let failed = delivery.scheduled(&lost).await;
    let pending = delivery
        .wait_dispatches(failed, 1, |row| row.status == "pending")
        .await;
    let dispatch = pending[&reaction.digest].dispatch_id;
    site.server = delivery.server;
    site.cleared(failed).await;
    running.stop().await;

    // A pull request reviewed twice, and a group whose source is published.
    let deployment = Box::pin(Deployment::on(site.server, github)).await;
    let opened = PullRequest::open(REPOSITORY, "b1", "s1");
    deployment.mock.set_pull_request(REPOSITORY, NUMBER, opened);
    let (status, opening) = deployment.send(NUMBER, "opened").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let first: Vec<_> = deployment.rows(NUMBER).await;
    assert_eq!(first.len(), 2, "{first:?}");
    let reviewed = deployment.review_once(NUMBER, "retired-review").await;
    assert_eq!(reviewed.0, StatusCode::ACCEPTED, "{}", reviewed.1);
    let reviews: Vec<_> = deployment.rows(NUMBER).await;
    let reviews: Vec<_> = reviews
        .iter()
        .map(|row| ExecutionId::new(row.execution_id).expect("an execution ID"))
        .collect();
    assert_eq!(reviews.len(), 4, "the second review is another two jobs");
    site.server = deployment.server;
    let worker = site.worker_within(idle);
    let mut support = Box::pin(Support::install(site.server)).await;
    let source = support.turn("retired-group", "yes", None).await;
    site.server = support.server;
    for &execution in &reviews {
        let superseded = first
            .iter()
            .any(|row| row.execution_id == execution.as_uuid());
        let end = if superseded { "cancelled" } else { "completed" };
        site.until(execution, |row| row.status == end).await;
        site.cleared(execution).await;
    }
    site.until(source, |row| row.status == "completed").await;
    site.cleared(source).await;
    site.server
        .flush_bifrost()
        .await
        .expect("the source publishes");
    support.server = site.server;
    support.make_due().await;
    site.server = support.server;
    let deadline = tokio::time::Instant::now() + WAIT;
    let grouped = loop {
        let found: Option<Uuid> = sqlx::query_scalar(
            "SELECT execution_id FROM wyrd.verification_queue WHERE origin = 'group'",
        )
        .fetch_optional(&site.pool)
        .await
        .expect("the queue reads");
        if let Some(found) = found {
            break ExecutionId::new(found).expect("an execution ID");
        }
        assert!(tokio::time::Instant::now() < deadline, "no group is judged");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    site.until(grouped, |row| row.status == "completed").await;
    site.cleared(grouped).await;

    // A quiet tenant's one job.
    let quiet = site.job_of(DataTenantId::new_v7()).await;

    // Direct and queued work, one release approved and one waiting.
    let seed = site.server.verification_fixture().await.expect("a fixture");
    let tally = seed.verifier("retired-tally", &tallied()).await;
    let request = json!({
        "verifier_card_uid": tally.expect("the tally registers"),
        "card_uid": site.service,
        "inputs": {"answer": {"kind": "json", "value": 1}},
    });
    let (status, direct) = execute(&site.server, &site.editor, request.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{direct}");
    let direct = direct["execution_id"].as_str().expect("an ID").to_owned();
    let direct_details = visible_details(&site.server, &site.editor, &direct).await;
    let (approved, waiting) = (site.submit().await, site.submit().await);
    // A writer that lost its place left a revision nothing selected.
    let selected = site.parked(approved, 0).await.selected();
    let sibling = successor(&site.folded(approved, selected).await.chain);
    let sibling: Vec<_> = sibling.frames().collect();
    site.store(&sibling).await;
    let unused: usize = sibling.iter().map(|frame| frame.bytes.len()).sum();
    let parked = site.parked(waiting, 0).await;
    let receipt = site.approve(approved).await;
    let released = [approved, quiet, site.submit_to(&site.assertion).await];
    for execution in released {
        site.until(execution, |row| row.status == "completed").await;
        site.cleared(execution).await;
    }
    let recent = released[2];

    // The tally ends, but the worker dies before anything of it is published.
    // Its end is held only once its history is accepted, which one writer sends.
    let settling = site.hold().await;
    let (status, accepted) =
        enqueue(&site.server, &site.editor, &request, Some("retired-key")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let tally = execution_id(&accepted);
    site.held().await;
    let held_end = worker.fault.hold_next(EXECUTIONS);
    settling.rollback().await.expect("the tally settles");
    site.until(tally, |row| row.status == "completed").await;
    held_end.arrived().await;
    worker.kill().await;
    assert!(site.lifecycle(tally).await.1, "its end is not published");
    // Nothing that waits is looked at again until something happens to it.
    sqlx::query(
        "UPDATE wyrd.verification_queue \
         SET next_attempt_at = statement_timestamp() + INTERVAL '1 hour' \
         WHERE settled_at IS NULL AND next_attempt_at < 'infinity'",
    )
    .execute(&site.pool)
    .await
    .expect("waiting work waits longer");

    let gone = [
        failed, source, grouped, reviews[0], reviews[1], reviews[2], reviews[3], approved, quiet,
    ];
    let (active, decided) = (site.active().await, site.decided().await);
    assert_eq!(active.len(), 1, "a release waits");
    let produced = site.producer_storage().await;
    // The tally's key, every binding the fixtures declared, one group, two
    // reviews of two members each, and the held delivery.
    let stores = [
        ("submission keys", produced.keys, 1),
        ("bindings", produced.bindings, 6),
        ("group selections", produced.groups, 1),
        ("review members", produced.reviews, 4),
        ("dispatches", produced.deliveries, 1),
    ];
    for (store, held, rows) in stores {
        assert_eq!(held.rows, rows, "{store}: {held:?}");
        assert!(held.bytes > 0, "{store}: {held:?}");
    }
    let calls = site.calls().await;
    let before = site.inspect(approved).await;
    assert_eq!(before.0, StatusCode::OK, "{}", before.1);
    let before_grouped = site.inspect(grouped).await;
    let before_failed = site.inspect(failed).await;
    let mut settled = Vec::from(gone.map(|execution| execution.as_uuid()));
    settled.extend(
        lost.iter()
            .chain([&recent, &tally])
            .map(ExecutionId::as_uuid),
    );
    settled.extend(active.iter().map(|job| job.0));
    settled.sort_unstable();
    assert_eq!(site.jobs().await, settled, "every job is accounted for");

    // A restart alone changes nothing.
    let (github, hooks) = (deployment.mock, delivery.mock);
    let restarted = async |server: WyrdTestServer| {
        let root = site.model.uri().parse().expect("model URL");
        let builder = installation(&github, &hooks).with_gateway_provider_root_for_test(root);
        let server = Box::pin(server.restart_bound(builder)).await;
        server.expect("the server restarts")
    };
    site.server = restarted(site.server).await;
    assert_eq!(site.active().await, active);
    assert_eq!(site.decided().await, decided);
    assert_eq!(site.jobs().await, settled);

    let stored = site.history_bytes().await;

    // Each cohort settled long enough ago, but for the last job.
    for (jobs, minutes) in [
        (&gone[..], 6),
        (&lost[..], 60),
        (&[tally][..], 20),
        (&[recent][..], 1),
    ] {
        sqlx::query(
            "UPDATE wyrd.verification_queue \
             SET settled_at = statement_timestamp() - make_interval(mins => $2) \
             WHERE execution_id = ANY($1)",
        )
        .bind(jobs.iter().map(ExecutionId::as_uuid).collect::<Vec<_>>())
        .bind(minutes)
        .execute(&site.pool)
        .await
        .expect("the jobs age");
    }
    // Another writer holds one that may go.
    let mut writer = site.pool.begin().await.expect("a writer begins");
    sqlx::query("SELECT 1 FROM wyrd.verification_queue WHERE execution_id = $1 FOR UPDATE")
        .bind(source.as_uuid())
        .execute(&mut *writer)
        .await
        .expect("the row locks");
    let fault = PublicationFault::default();
    let hold = fault.hold_next(EXECUTIONS);
    let sweeper = site.worker_through(fault, sweep);
    for execution in gone.into_iter().filter(|gone| *gone != source) {
        site.removed(execution).await;
    }
    hold.arrived().await;
    let (kept, locked) = ([recent, tally], [source]);
    let retained = |deferred| {
        [
            ("recent", &kept[..1]),
            ("unpublished", &kept[1..]),
            ("unproven", &lost[..]),
            ("unavailable", &[]),
            ("deferred", deferred),
        ]
    };
    site.retained(&metrics, retained(&locked)).await;
    writer.rollback().await.expect("the writer ends");
    site.removed(source).await;
    site.retained(&metrics, retained(&[])).await;
    settled.retain(|job| !gone.iter().any(|gone| gone.as_uuid() == *job));
    assert_eq!(site.jobs().await, settled, "exactly the held jobs stay");
    assert_eq!(site.active().await, active);
    assert_eq!(
        site.decided().await,
        decided,
        "no decision goes with its job"
    );
    assert_eq!(
        site.producer_storage().await,
        produced,
        "no producer's storage changes while the keyed job stays"
    );
    let (status, live) = site.inspect(tally).await;
    assert_eq!(
        (status, &live["status"]),
        (StatusCode::OK, &json!("completed"))
    );

    // Once its end is published the tally may go, and its removal races
    // cancellations that all learn how it ended.
    let (canceller, cancelling) = user(&site.server, "retired-canceller", &["editor"]).await;
    let gate = hold_removal(&site.pool, tally).await;
    hold.release();
    held(&site.pool).await;
    site.cancel_completed(&cancelling, tally).await;
    tokio::join!(
        site.cancel_completed(&cancelling, tally),
        site.cancel_completed(&cancelling, tally),
        site.cancel_completed(&cancelling, tally),
        async { gate.rollback().await.expect("the removal proceeds") },
    );
    site.removed(tally).await;
    sweeper.stop().await;
    // Its key was the only thing any producer kept for as long as the job.
    let unkeyed = ProducerStorage {
        keys: Held { rows: 0, bytes: 0 },
        ..produced
    };
    assert_eq!(site.producer_storage().await, unkeyed);
    let id = tally.to_string();
    let details = visible_details(&site.server, &site.editor, &id).await;
    assert_eq!(details["outcome"]["verdict"], "passed", "{details}");
    assert_eq!(
        details["outcome"]["steps"][0]["output"],
        json!({"words": 1})
    );
    assert_eq!(details["outcome"]["steps"][0]["provenance"]["kind"], "code");
    assert_eq!(details["outcome"]["evidence"], request["inputs"]);

    site.server = restarted(site.server).await;
    assert_eq!(
        visible_details(&site.server, &site.editor, &id).await,
        details
    );
    assert_eq!(
        visible_details(&site.server, &site.editor, &direct).await,
        direct_details
    );
    site.cancel_completed(&cancelling, tally).await;
    // One that lost the job after it was authorized is authorized again over
    // what was published.
    let audited = decisions(&site.server, "verification.execution.cancel", canceller).await;
    assert!(
        (5..=8).contains(&audited.len())
            && audited.iter().all(|one| *one == run_decision("allowed")),
        "every cancellation is authorized and audited: {audited:?}"
    );
    let versions = site.published(tally).await;
    let ends = versions.iter().filter(|row| row["disposition"].is_some());
    let ends: Vec<_> = ends.map(|row| row["result_id"].clone()).collect();
    let (status, served) = site.inspect(tally).await;
    assert_eq!(status, StatusCode::OK, "{served}");
    let result = served["result_id"].as_str().expect("a result ID");
    assert_eq!(ends, [Some(result.to_owned())], "it ended once");
    settled.retain(|job| *job != tally.as_uuid());
    assert_eq!(site.jobs().await, settled, "no cancellation queues work");

    // Whoever produced a removed job still answers with it, and queues nothing,
    // and what SQL shows a reader is that same result.
    for (role, permissions) in [
        (
            "retired_reader",
            &[
                Permission::executions_read_any(),
                Permission::bifrost_query_read(),
            ][..],
        ),
        ("retired_denied", &[Permission::bifrost_query_read()][..]),
    ] {
        let seeded = site.server.seed_role(role, permissions).await;
        seeded.expect("the role seeds");
    }
    let (_, reader) = user(&site.server, "retired-reader", &["retired_reader"]).await;
    let (_, denied) = user(&site.server, "retired-denied", &["retired_denied"]).await;
    for (execution, before) in [
        (approved, &before),
        (grouped, &before_grouped),
        (failed, &before_failed),
    ] {
        assert_eq!(&site.inspect(execution).await, before, "{execution}");
        site.read_alike([&reader, &denied], execution, &before.1)
            .await;
    }
    let approval = &before.1["approvals"][0];
    assert_eq!(approval["approval_id"], receipt.approval_id.to_string());
    assert_eq!(approval["status"], "approved", "{approval}");
    support.server = site.server;
    let mut conn = support.conn().await;
    VerifierExecutionQueue::default()
        .record_group_activity(&mut conn, &[support.activity("retired-group")])
        .await
        .expect("the group is active again");
    conn.commit().await.expect("the activity commits");
    support.make_due().await;
    let scheduler = support.scheduler(&Arc::new(Semaphore::new(1)));
    let handed = scheduler.group_pass(&CancellationToken::new()).await;
    assert_eq!(
        handed.expect("the group pass runs"),
        [GroupHandoff::AlreadyEnqueued(grouped)]
    );
    let base = support
        .server
        .base_url()
        .expect("a bound server")
        .to_owned();
    github.set_public_url(&base);
    let redelivered = github.redeliver(&opening).await.expect("redelivers");
    assert_eq!(redelivered, StatusCode::ACCEPTED);
    let deployment = Deployment {
        mock: github.clone(),
        server: support.server,
        jwt: deployment.jwt,
    };
    let again = deployment.review_once(NUMBER, "retired-review").await;
    assert_eq!(again, reviewed, "the same review answers");
    site.server = deployment.server;
    assert_eq!(site.decided().await, decided);
    assert_eq!(site.jobs().await, settled, "no replay queues work");
    assert_eq!(site.active().await, active);

    // The delivery's deadline passes without its job: it is given up, still
    // attributed, and never sent.
    sqlx::query(
        "UPDATE wyrd.operator_dispatches SET created_at = created_at - INTERVAL '6 minutes', \
         next_attempt_at = statement_timestamp()",
    )
    .execute(&site.pool)
    .await
    .expect("the delivery expires");
    let worker = site.worker_within(RuntimeLimits {
        retirement_interval: Duration::from_millis(200),
        ..Harness::limits()
    });
    (delivery.server, delivery.mock) = (site.server, hooks);
    let rows = delivery
        .wait_dispatches(failed, 1, |row| row.status == "failed")
        .await;
    let row = &rows[&reaction.digest];
    assert_eq!(
        (row.dispatch_id, row.attempts, row.error_code.as_deref()),
        (dispatch, 0, Some("deadline_exceeded"))
    );
    let detail = delivery.delivery(dispatch).await;
    let given_up = &detail["attempts"][0];
    assert_eq!(given_up["execution_id"], failed.to_string(), "{detail}");
    assert_eq!(given_up["subject_ref"], "Service/retired-owner@1.0.0");
    assert!(
        attempts(&detail)
            .iter()
            .all(|attempt| attempt.1 != "delivered"),
        "{detail}"
    );
    assert_eq!(delivery.ledger().await, [], "nothing is ever sent");
    site.server = delivery.server;
    let given_up = site.producer_storage().await;
    assert_eq!(given_up.deliveries.rows, 1, "the delivery keeps its record");
    assert_eq!(
        ProducerStorage {
            deliveries: produced.deliveries,
            ..given_up
        },
        unkeyed,
        "only the delivery records how it ended"
    );

    // The waiting release resumes from what it selected two processes ago, and
    // its job goes too.
    assert_eq!(site.row(waiting).await.selected(), parked.selected());
    let receipt = site.approve(waiting).await;
    site.until(waiting, |row| row.status == "completed").await;
    assert_eq!(site.calls().await, calls + 2, "only `publish` ran");
    site.change(
        waiting,
        "settled_at = statement_timestamp() - INTERVAL '5 minutes'",
    )
    .await;
    site.removed(waiting).await;
    let (status, served) = site.inspect(waiting).await;
    assert_eq!(status, StatusCode::OK, "{served}");
    assert_eq!(served["result"]["outcome"]["verdict"], "passed", "{served}");
    let approval = &served["approvals"][0];
    assert_eq!(approval["approval_id"], receipt.approval_id.to_string());
    worker.stop().await;

    // A new process holds everything it accepts in its WAL while the last jobs
    // are released.
    let root = site.model.uri().parse().expect("model URL");
    let builder = installation(&github, &delivery.mock).with_gateway_provider_root_for_test(root);
    let server = Box::pin(site.server.restart_bound(builder)).await;
    site.server = server.expect("the server restarts");
    assert!(
        site.restore(&withheld, 0).await > 0,
        "the lost ends are stored"
    );
    let sweeper = site.worker_within(sweep);
    let deadline = tokio::time::Instant::now() + WAIT;
    while site.queued().await > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "jobs stay for good: {:?}",
            site.jobs().await
        );
        sqlx::query(
            "UPDATE wyrd.verification_queue \
             SET settled_at = statement_timestamp() - INTERVAL '6 minutes' \
             WHERE settled_at > statement_timestamp() - INTERVAL '5 minutes'",
        )
        .execute(&site.pool)
        .await
        .expect("what just ended ages");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let none: &[ExecutionId] = &[];
    let reasons = [
        "recent",
        "unpublished",
        "unproven",
        "unavailable",
        "deferred",
    ];
    site.retained(&metrics, reasons.map(|reason| (reason, none)))
        .await;

    // Receipts leave once their rows are handed off, however old they are.
    sqlx::query(
        "UPDATE vala.scribe_batch_commits SET ingested_at = ingested_at - INTERVAL '2 hours'",
    )
    .execute(&site.pool)
    .await
    .expect("the receipts age");
    let guarded = site.aged_receipts().await;
    assert!(
        guarded.eligible > 0 && guarded.guarding > 0,
        "both kinds are held: {guarded:?}"
    );
    let drained = async |guarding: usize| {
        // The cleaner sweeps every thirty seconds.
        let deadline = tokio::time::Instant::now() + WAIT * 2;
        loop {
            let (aged, files) = (site.aged_receipts().await, site.reclaimable());
            if aged.eligible == 0 && aged.guarding == guarding && files.is_empty() {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "left over: {aged:?} {files:?}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    drained(guarded.guarding).await;
    site.server
        .flush_bifrost()
        .await
        .expect("the WAL is handed off");
    drained(0).await;

    assert_eq!(site.queued().await, 0, "no receipt brings work back");
    let last = site.decided().await;
    for producer in ["bindings", "groups", "reviews", "deliveries"] {
        assert_eq!(
            last[producer].as_array().map(Vec::len),
            decided[producer].as_array().map(Vec::len),
            "{producer} keeps its own rows"
        );
    }
    let kept = site.producer_storage().await;
    assert_eq!(kept, given_up, "draining costs no producer anything");
    // What served each removed job still does, and the one unselected revision
    // is all that nothing reads.
    let left = site.history_bytes().await;
    for execution in gone.into_iter().filter(|gone| *gone != quiet) {
        let execution = execution.to_string();
        assert!(left[&execution].protected > 0, "{execution}: {left:?}");
        assert_eq!(left[&execution], stored[&execution], "{execution}");
    }
    let wasted: Vec<_> = left.iter().filter(|(_, held)| held.unused > 0).collect();
    let [(owner, held)] = wasted[..] else {
        panic!("one history has unused bytes: {wasted:?}");
    };
    assert_eq!(
        (owner, held.unused),
        (&approved.to_string(), unused as u64),
        "{left:?}"
    );
    assert_eq!(
        visible_details(&site.server, &site.editor, &id).await,
        details
    );
    sweeper.stop().await;
    site.server.shutdown().await.expect("the server stops");
}

/// Proving and removing a page costs two PostgreSQL statements and one Bifrost
/// statement, one after another, for one job as for fifty, and finding which
/// tenants have any costs one more.
///
/// The next sweep is an hour away, so what is counted is one sweep, once this
/// server's Bifrost has the two tables cached as it does for any reader. A lookup
/// made where a page runs is counted first, so one a page made would be too.
///
/// # Panics
/// Panics when the added lookup is not counted, a page costs any other number
/// of statements, or it reads anything else from PostgreSQL.
#[tokio::test(flavor = "multi_thread")]
async fn a_retired_page_costs_three_statements_at_any_size() {
    /// Whether `sql` only opens, binds or ends a transaction.
    fn framing(sql: &str) -> bool {
        ["set_config", "BEGIN", "COMMIT", "ROLLBACK"]
            .iter()
            .any(|framing| sql.contains(framing))
    }
    let capture = StatementCapture::installed(&["verification.retirement", "settled_tenants"]);
    let site = Site::start(agent_turn).await;
    let _ = capture.take();
    async {
        let postgres = &site.server.state().postgres;
        let tenant = site.server.data_tenant_id();
        let mut conn = postgres.tenant_conn(tenant).await.expect("a connection");
        sqlx::query("SELECT id FROM wyrd.auth_service_accounts LIMIT 1")
            .fetch_optional(&mut **conn.transaction())
            .await
            .expect("the lookup runs");
        conn.commit().await.expect("the lookup commits");
    }
    .instrument(tracing::info_span!("verification.retirement"))
    .await;
    let mut lookups = capture.take();
    lookups.retain(|(_, sql)| !framing(sql));
    assert!(
        matches!(&lookups[..], [(_, sql)] if sql.contains("auth_service_accounts")),
        "a lookup inside a page is counted: {lookups:?}"
    );

    let mut executions = Vec::new();
    for _ in 0..52 {
        executions.push(site.submit_to(&site.assertion).await);
    }
    let limits = RuntimeLimits {
        poll_interval: Duration::from_hours(1),
        ..sweeping(Duration::from_hours(1))
    };
    let worker = site.worker_within(sweeping(Duration::from_hours(1)));
    for &execution in &executions {
        site.until(execution, |row| row.status == "completed").await;
        site.cleared(execution).await;
    }
    worker.stop().await;
    // The first sweep fills the caches every reader of a table shares.
    for (count, warm) in [(1, false), (1, true), (50, true)] {
        let page = executions.split_off(executions.len() - count);
        for &execution in &page {
            site.change(
                execution,
                "settled_at = statement_timestamp() - INTERVAL '5 minutes'",
            )
            .await;
        }
        let _ = (
            capture.take(),
            capture.take_submissions(),
            capture.take_tenant_bindings(),
        );
        let worker = site.worker_within(limits);
        for execution in page {
            site.removed(execution).await;
        }
        worker.stop().await;
        if !warm {
            continue;
        }
        let (statements, others): (Vec<_>, Vec<_>) = capture
            .take()
            .into_iter()
            .partition(|(_, sql)| sql.contains("verification_queue"));
        assert!(
            others.iter().all(|(_, sql)| framing(sql)),
            "a page looks nothing else up: {others:?}"
        );
        let kinds: Vec<_> = statements
            .iter()
            .map(|(_, sql)| {
                if sql.contains("WITH RECURSIVE listed") {
                    "tenants"
                } else if sql.contains("DELETE") {
                    "remove"
                } else {
                    "read"
                }
            })
            .collect();
        assert_eq!(kinds, ["tenants", "read", "remove"], "{count} jobs");
        assert_eq!(capture.take_submissions(), 1, "{count} jobs");
        assert_eq!(capture.take_tenant_bindings(), 2, "{count} jobs");
    }
    site.server.shutdown().await.expect("the server stops");
}

/// A tenant whose jobs keep ending faster than a sweep can look at them keeps
/// it neither from a quiet tenant listed after a whole page of others, nor
/// from ending and reporting what it kept.
///
/// # Panics
/// Panics when the tenants do not sort as placed, the quiet tenant's job
/// stays, or no sweep ends while jobs arrive.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_tenant_never_holds_up_a_sweep() {
    /// Jobs that arrive at once: several pages, committed sooner than a sweep
    /// asks Bifrost about one.
    const ARRIVALS: usize = 16 * PAGE;

    let metrics = wyrd_server::app::metrics::install_recorder().expect("the recorder installs");
    let site = Site::start(agent_turn).await;
    // Tenants are listed last first, 64 at a time: the busy one ends the first
    // page and the quiet one is alone on the second.
    let busy = site.server.data_tenant_id().as_uuid();
    let earlier = Uuid::from_u128(busy.as_u128() - (1 << 80));
    let quiet = DataTenantId::new(earlier).expect("a tenant one millisecond older");
    let mut others: Vec<_> = (1..64).map(|_| DataTenantId::new_v7().as_uuid()).collect();
    assert!(others.iter().all(|other| *other > busy));

    let model = site.submit_to(&site.assertion).await;
    let quiet = site.job_of(quiet).await;
    let worker = site.worker_within(sweeping(Duration::from_hours(1)));
    for execution in [model, quiet] {
        site.until(execution, |row| row.status == "completed").await;
        site.cleared(execution).await;
        site.change(
            execution,
            "settled_at = statement_timestamp() - INTERVAL '5 minutes'",
        )
        .await;
    }
    worker.stop().await;

    // Copies of an ended job, of which nothing is published, so a sweep asks
    // about each and keeps it. Returns one, to copy once the original is gone.
    let arrive = async |source: Uuid, tenants: &[Uuid]| {
        let copies: Vec<_> = tenants.iter().map(|_| Uuid::now_v7()).collect();
        let mut seed = site.pool.begin().await.expect("a seed begins");
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips foreign keys and triggers");
        let seeded = sqlx::query(
            "INSERT INTO wyrd.verification_queue \
             SELECT copy.* \
               FROM wyrd.verification_queue q, \
                    unnest($2::uuid[], $3::uuid[]) AS new(execution, tenant), \
                    jsonb_populate_record(NULL::wyrd.verification_queue, to_jsonb(q) || \
                        jsonb_build_object('execution_id', new.execution, \
                                           'data_tenant_id', new.tenant)) AS copy \
              WHERE q.execution_id = $1",
        )
        .bind(source)
        .bind(&copies)
        .bind(tenants)
        .execute(&mut *seed)
        .await
        .expect("the jobs seed");
        assert_eq!(seeded.rows_affected(), tenants.len() as u64);
        seed.commit().await.expect("the seed commits");
        copies[0]
    };
    others.resize(others.len() + ARRIVALS, busy);
    let copy = arrive(model.as_uuid(), &others).await;
    let arriving = [busy; ARRIVALS];

    let worker = site.worker_within(sweeping(Duration::from_millis(200)));
    let swept = async {
        site.removed(quiet).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while gauge(
            &metrics.render(),
            "wyrd_verification_retained_jobs",
            "unproven",
        )
        .is_none_or(|jobs| jobs < 1.0)
        {
            assert!(tokio::time::Instant::now() < deadline, "no sweep ends");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let arrivals = async {
        loop {
            arrive(copy, &arriving).await;
        }
    };
    tokio::select! {
        () = swept => {}
        () = arrivals => {}
    }
    worker.stop().await;
    site.server.shutdown().await.expect("the server stops");
}
