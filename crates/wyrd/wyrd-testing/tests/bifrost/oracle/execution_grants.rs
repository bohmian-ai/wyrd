//! Oracle journeys — what a grant of published execution records shows when
//! the query runs on peers.
//!
//! Module of the `oracle` binary; see `main.rs` for the capability it proves
//! and `support.rs` for the fixtures it shares.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use sqlx::PgPool;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_sql::queries::olap_catalog::{ExecutionGrant, get_by_fqn};
use wyrd_client::environment::Environment;
use wyrd_client::principals::CreateServicePrincipalRequest;
use wyrd_client::state::{DeclareOptions, WyrdState};
use wyrd_client::verify::Submission;
use wyrd_client::{Bifrost, WyrdClient};
use wyrd_server_foundation::ServerTarget;
use wyrd_server_verification::fault::PublicationFault;
use wyrd_server_verification::{RuntimeLimits, VerificationRuntime};
use wyrd_spec::auth::{
    BifrostPermissionScope, BifrostSchemaScope, BindingSubject, CardPermissionScope,
    CreateRoleBindingRequest, PermissionScope, PrincipalKindTag, RoleBindingView,
};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardName, ExecutionId, VerificationResultId};
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_testing::principal::within_propagation;
use wyrd_testing::verification::{ExecutionGrants, store_losing_outcome};

use crate::distributed::{grouped_counts, peer_counts};
use crate::peer_cluster::PeerCluster;
use crate::support::{JourneyError, public_client};

/// Query-only pod that plans every peer query.
const COORDINATOR: usize = 0;
/// The `direct` pod that judges replies while their caller waits.
const PRODUCER: usize = 2;
/// The `worker` pod that claims queued replies.
const WORKER: usize = 3;
/// Pods other than the coordinator that may run a query's tasks.
const PEERS: [usize; 3] = [1, PRODUCER, WORKER];

/// The parent whose queued executions each keep a losing candidate.
const PARENT: &str = "support-reply";
/// The other parent.
const OTHER: &str = "other-reply";
/// The Verifier both share.
const VERIFIER: &str = "no-refund-promise";
/// The reply every execution judges.
const REPLY: &str = "Your refund request is approved.";

/// The lifecycle table, as Scribe names it.
const EXECUTIONS: &str = "bifrost.verification.executions";
/// The refusal of a source the reader holds no grant for.
const UNGRANTED: &str = "WYRD_VALA_403_QUERY_FORBIDDEN";

/// Every execution and result a reader's history names, with its rows, and no
/// predicate that could stand in for a grant.
const RESULTS: &str = "SELECT execution_id || '/' || COALESCE(result_id, 'none') AS filter_key, \
     COUNT(*) AS matched FROM bifrost.verification.execution_history GROUP BY 1 ORDER BY 1";
/// Every kind of history a reader has, with its rows.
const KINDS: &str = "SELECT kind AS filter_key, COUNT(*) AS matched \
     FROM bifrost.verification.execution_history GROUP BY kind ORDER BY kind";
/// Every execution a reader's summaries name.
const SUMMARIES: &str = "SELECT execution_id AS filter_key, COUNT(*) AS matched \
     FROM bifrost.verification.executions GROUP BY execution_id ORDER BY execution_id";
/// Outputs joined to the summaries that only another grant covers.
const JOINED: &str = "SELECT h.kind AS filter_key, COUNT(*) AS matched \
     FROM bifrost.verification.execution_history h \
     JOIN bifrost.verification.executions e USING (execution_id) GROUP BY h.kind";

/// A caller's own table, of ids that count up from zero in two groups.
const LENGTHS: &str = "lengths";
/// Its rows, persisted as [`LENGTH_FILES`] files.
const LENGTH_ROWS: i64 = 12;
/// Enough files for its scan to take several tasks.
const LENGTH_FILES: i64 = 3;
/// Each id below the length of a row's kind, by group: three in either for
/// every output, but five in all for an input and eight for progress. The
/// condition is no equality, so the planner cannot swap the sides and the
/// history is the one broadcast.
const BROADCAST: &str = "SELECT t.filter_key AS filter_key, COUNT(*) AS matched \
     FROM bifrost.verification.execution_history h \
     JOIN bifrost.bifrost.lengths t ON t.id < CHAR_LENGTH(h.kind) \
     GROUP BY t.filter_key ORDER BY t.filter_key";

/// One published winner, as [`RESULTS`] names it.
fn winner(execution: impl std::fmt::Display, result: impl std::fmt::Display) -> String {
    format!("{execution}/{result}")
}

/// The answer to [`RESULTS`] of a reader shown the outputs of exactly `won`.
fn outputs<'a>(won: impl IntoIterator<Item = &'a BTreeSet<String>>) -> Vec<(String, i64)> {
    let named: BTreeSet<_> = won.into_iter().flatten().cloned().collect();
    named.into_iter().map(|name| (name, 1)).collect()
}

/// Requires `seen` to equal `expected`.
///
/// # Errors
///
/// Returns both, naming `case`.
fn expect<T: PartialEq + std::fmt::Debug>(
    case: &str,
    seen: &T,
    expected: &T,
) -> Result<(), JourneyError> {
    if seen == expected {
        return Ok(());
    }
    Err(format!("{case}: expected {expected:?}, saw {seen:?}").into())
}

/// The code `client` is refused `sql` with, or `None` when it is answered
/// with no row.
///
/// # Errors
///
/// Returns an error on the first batch that holds a row, without reading on,
/// and when the stream ends without a terminal or with a failed one.
async fn refusal(client: &WyrdClient, sql: &str) -> Result<Option<&'static str>, JourneyError> {
    let request = BifrostQueryRequest {
        params: Vec::new(),
        sql: sql.to_owned(),
        deadline_ms: Some(30_000),
        profile: false,
        row_limit: None,
    };
    let code = |error| Ok(Some(WyrdError::from(error).code()));
    let mut stream = match Bifrost::query_only(client).query(&request).await {
        Ok(stream) => stream,
        Err(error) => return code(error),
    };
    loop {
        match stream.next_batch().await {
            Ok(Some(batch)) if batch.num_rows() > 0 => {
                return Err(format!("{sql} yielded {} rows", batch.num_rows()).into());
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(error) => return code(error),
        }
    }
    let terminal = stream.terminal().ok_or("query terminal missing")?;
    match &terminal.error {
        Some(error) => Err(format!("{sql} failed after its schema: {error:?}").into()),
        None => Ok(None),
    }
}

/// One account's clients of the two pods queries enter.
struct Reader {
    /// Its client of [`COORDINATOR`].
    peer: WyrdClient,
    /// Its client of [`WORKER`].
    local: WyrdClient,
}

/// Both parents' producers, the queue's worker, and what each parent won.
struct Published {
    /// The pods.
    cluster: PeerCluster,
    /// Superuser access to the queue every pod shares.
    pool: PgPool,
    /// The parents, declared through [`PRODUCER`].
    direct: [WyrdState; 2],
    /// [`PARENT`], through [`WORKER`].
    queued: WyrdState,
    /// Withholds what the worker publishes.
    fault: PublicationFault,
    /// Stops the worker.
    stop: CancellationToken,
    /// The worker's task.
    worker: JoinHandle<()>,
    /// Winners about [`PARENT`].
    won: BTreeSet<String>,
    /// Winners about [`OTHER`].
    others: BTreeSet<String>,
}

/// Declare the two parents through `client`, [`PARENT`] first.
///
/// # Errors
///
/// Returns the declaration failure.
async fn declare(client: &WyrdClient) -> Result<[WyrdState; 2], JourneyError> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let state = async |path: &str| {
        let options = DeclareOptions {
            client: Some(client.clone()),
            ..DeclareOptions::default()
        };
        WyrdState::declare_with(&root.join(path), options).await
    };
    Ok([
        state("examples/setup-check/support-reply.yaml").await?,
        state("fixtures/cards/scoped_peer_reads/other-reply.yaml").await?,
    ])
}

impl Published {
    /// Start the pods and one queued worker on [`WORKER`], and declare both
    /// parents as `admin_name`, a Service administrator. Returns its reader.
    ///
    /// # Errors
    ///
    /// Returns the first boot, provisioning, or declaration failure.
    async fn start(admin_name: &str) -> Result<(Self, Reader), JourneyError> {
        let cluster = PeerCluster::start_selecting_progress(&[
            ServerTarget::BifrostQuery,
            ServerTarget::BifrostQuery,
            ServerTarget::Direct,
            ServerTarget::Worker,
        ])
        .await?;
        // The worker publishes as the tenant's SYSTEM principal.
        cluster.server(WORKER)?.verification_fixture().await?;
        let key = cluster.provision_public_api_key(admin_name).await?;
        let direct = declare(&public_client(cluster.server(PRODUCER)?, &key)?).await?;
        let local = public_client(cluster.server(WORKER)?, &key)?;
        let [queued, _] = declare(&local).await?;

        let fault = PublicationFault::default();
        let runtime =
            VerificationRuntime::builder(cluster.server(WORKER)?.state().verification_state())
                .limits(RuntimeLimits {
                    poll_interval: Duration::from_millis(50),
                    ..RuntimeLimits::default()
                })
                .publication_fault(fault.clone())
                .build()
                .ok_or("the worker pod composes no queued runtime")?;
        let stop = CancellationToken::new();
        let stopping = stop.clone();
        let worker = tokio::spawn(async move { runtime.run(stopping).await });
        let admin = Reader {
            peer: public_client(cluster.server(COORDINATOR)?, &key)?,
            local,
        };
        let pool = cluster.server(WORKER)?.pg_fixture().superuser_pool()?;
        let published = Self {
            cluster,
            pool,
            direct,
            queued,
            fault,
            stop,
            worker,
            won: BTreeSet::new(),
            others: BTreeSet::new(),
        };
        Ok((published, admin))
    }

    /// The first column of each row SYSTEM reads for `sql` from the tables as
    /// they are stored.
    ///
    /// # Errors
    ///
    /// Returns the read failure, or a null.
    async fn stored(&self, sql: String) -> Result<Vec<String>, JourneyError> {
        let server = self.cluster.server(WORKER)?;
        let rows = server
            .retained_system_records(self.cluster.tenant(), sql)
            .await?;
        rows.into_iter()
            .map(|row| {
                let value = row.into_iter().next().flatten();
                value.ok_or_else(|| "a stored value is null".into())
            })
            .collect()
    }

    /// Judge one reply for each parent while its caller waits, and record what
    /// each execution stored as its result.
    ///
    /// # Errors
    ///
    /// Returns the verification failure, or an execution that stored other
    /// than one result.
    async fn verify_both(&mut self) -> Result<(), JourneyError> {
        for index in 0..self.direct.len() {
            let run = self.direct[index].run();
            let judged = run
                .observe()
                .verify(VERIFIER, serde_json::json!(REPLY))
                .await?;
            self.cluster
                .server(PRODUCER)?
                .settle_bifrost_outbox()
                .await?;
            let execution = judged.execution_id;
            let results = self
                .stored(format!(
                    "SELECT result_id FROM {EXECUTIONS} WHERE execution_id = '{execution}'"
                ))
                .await?;
            let [result] = &results[..] else {
                return Err(format!("{execution} stored results {results:?}").into());
            };
            let won = [&mut self.won, &mut self.others][index].insert(winner(execution, result));
            if !won {
                return Err(format!("{execution} ran twice").into());
            }
        }
        Ok(())
    }

    /// Queue one reply about [`PARENT`], let the worker complete it with
    /// nothing of its lifecycle published, and store a complete outcome that
    /// lost beside the one its row selected. Returns the winner, still
    /// private, and the loser's result.
    ///
    /// # Errors
    ///
    /// Returns the submission failure, a worker that never completes it, or a
    /// store that does not hold both candidates and no lifecycle.
    async fn complete_privately(&self) -> Result<(String, VerificationResultId), JourneyError> {
        self.fault.withhold_after(EXECUTIONS, 0);
        let run = self.queued.run();
        let submitted = run
            .observe()
            .submit(VERIFIER, serde_json::json!(REPLY))
            .await?;
        let Submission::Queued(queued) = submitted else {
            return Err("an assertion is queued, not recorded".into());
        };
        let execution = *queued.id();
        let (result, selected) = self.completed(execution).await?;
        self.fault.sent().await;
        let of = |column: &str, table: &str| {
            format!(
                "SELECT DISTINCT {column} FROM bifrost.verification.{table} \
                 WHERE execution_id = '{execution}'"
            )
        };
        // A worker may also store progress that came before its outcome.
        let revisions = of("digest", "execution_history");
        let recorded = self.stored(revisions.clone()).await?;
        if !recorded.contains(&selected) {
            return Err(format!("selected {selected} is not among {recorded:?}").into());
        }

        let server = self.cluster.server(WORKER)?;
        let parent = self.queued.root_ref().uid.clone();
        let parent = parent.ok_or("the declared Service carries no UID")?;
        let lost = store_losing_outcome(server, &parent, execution).await;
        server.settle_bifrost_outbox().await?;
        let beside = self.stored(revisions).await?.len();
        expect("the losing candidate", &beside, &(recorded.len() + 1))?;
        let published = self.stored(of("execution_id", "executions")).await?;
        expect("the withheld lifecycle", &published, &vec![])?;
        Ok((winner(execution, result), lost))
    }

    /// The result `execution` settles on in the queue and the digest of the
    /// revision holding it, once its lifecycle was acknowledged.
    ///
    /// # Errors
    ///
    /// Returns the last row seen when it does not complete within a minute.
    async fn completed(&self, execution: ExecutionId) -> Result<(Uuid, String), JourneyError> {
        let deadline = tokio::time::Instant::now() + Duration::from_mins(1);
        loop {
            let row: Option<(String, bool, Option<Uuid>, String)> = sqlx::query_as(
                "SELECT status, publication_pending, result_id, encode(accepted_digest, 'hex') \
                 FROM wyrd.verification_queue WHERE execution_id = $1",
            )
            .bind(execution.as_uuid())
            .fetch_optional(&self.pool)
            .await?;
            if let Some((status, false, Some(result), selected)) = &row
                && status == "completed"
            {
                return Ok((*result, selected.clone()));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("{execution} never completed: {row:?}").into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Publish the lifecycles withheld since [`Self::complete_privately`].
    ///
    /// # Errors
    ///
    /// Returns the Scribe refusal, or nothing having been withheld.
    async fn release(&self) -> Result<(), JourneyError> {
        let bifrost = &self.cluster.server(WORKER)?.state().bifrost;
        let scribe = bifrost
            .scribe()
            .ok_or("the worker pod composes no Scribe")?;
        if self.fault.restore(scribe.scribe().as_ref(), 0).await? == 0 {
            return Err("no lifecycle was withheld".into());
        }
        Ok(())
    }

    /// Persist everything either producing pod still holds in memory.
    ///
    /// # Errors
    ///
    /// Returns the first flush or snapshot failure.
    async fn persist(&self) -> Result<(), JourneyError> {
        self.cluster.flush(PRODUCER).await?;
        self.cluster.flush(WORKER).await?;
        self.cluster.refresh_snapshots().await
    }

    /// Require `reader` to be shown the outputs of exactly `won`, planned on
    /// the coordinator and run on peers, and again planned on the worker,
    /// which holds rows of its own. While `live`, a producing pod's memory must
    /// answer the first and the worker's own memory the second.
    ///
    /// # Errors
    ///
    /// Returns either differing answer, or a query that ran elsewhere.
    async fn shows(
        &self,
        case: &str,
        reader: &Reader,
        live: bool,
        won: &[&BTreeSet<String>],
    ) -> Result<(), JourneyError> {
        let fragments = || -> Result<u64, JourneyError> {
            Ok(self.cluster.scribe_fragments(PRODUCER)? + self.cluster.scribe_fragments(WORKER)?)
        };
        let expected = outputs(won.iter().copied());
        let before = fragments()?;
        let seen = peer_counts(&self.cluster, &PEERS, &reader.peer, RESULTS).await?;
        expect(&format!("{case}, on peers"), &seen, &expected)?;
        if live && fragments()? == before {
            return Err(format!("{case}: no producing pod read its memory").into());
        }
        wyrd_server_bifrost::oracle::reset_local_tail_captures_for_test();
        let (seen, _) = grouped_counts(&reader.local, RESULTS.to_owned()).await?;
        expect(&format!("{case}, on the worker"), &seen, &expected)?;
        if live && wyrd_server_bifrost::oracle::reset_local_tail_captures_for_test() == 0 {
            return Err(format!("{case}: the worker did not read its own memory").into());
        }
        Ok(())
    }
}

/// A Service granted outputs alone of one parent, by a User administrator
/// through the access API, reads across Oracle peers exactly the winning
/// outputs of that parent, and loses each half of the grant when it is
/// unbound.
///
/// Four pods share one store that selects progress: two that only query, a
/// `direct` one that judges replies about two parents as their callers wait,
/// and a `worker` that claims queued ones. Twice, with its rows in memory and
/// then with all of them persisted, a queued execution completes with a
/// second complete outcome stored beside the one its row selected and its
/// lifecycle withheld. Neither is shown to anyone until that lifecycle is
/// published, and then only the selected one is. Every expected identity
/// comes from what was written, and the worker alone answers as the peers do.
///
/// Counting, dividing by and paging over the outputs tell the reader nothing
/// of the other parent, which each is shown to disclose to an administrator.
/// Joined to a table of the reader's own that several tasks scan, the outputs
/// are still exactly its parent's.
/// Summaries, alone or joined, are refused, and each other right shows its own
/// records only. Another tenant's identity for the right cannot be bound, and
/// those of the stored tables show nothing.
///
/// # Errors
///
/// Returns an error when the pods, a verification, or a grant fails, when a
/// query does not run where it must, or when any answer differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn output_grants_show_only_winners_across_pods() -> Result<(), JourneyError> {
    let (mut published, admin) = Published::start("execution-admin").await?;
    let (foreign, foreign_key) = published
        .cluster
        .provision_foreign_execution_tenant("foreign-executions")
        .await?;
    let producer = public_client(published.cluster.server(PRODUCER)?, &foreign_key)?;
    let [elsewhere, _] = declare(&producer).await?;
    let elsewhere = elsewhere
        .run()
        .observe()
        .verify(VERIFIER, serde_json::json!(REPLY))
        .await?;
    // Two publications, each holding both parents' records, give the scans
    // more than one task to place on the query pods.
    for _ in 0..2 {
        published.verify_both().await?;
        published.persist().await?;
    }
    let pods = &published.cluster;
    pods.register_table(PRODUCER, LENGTHS).await?;
    let rows = LENGTH_ROWS / LENGTH_FILES;
    for file in 0..LENGTH_FILES {
        pods.ingest_rows(PRODUCER, LENGTHS, file * rows, rows, 2)
            .await?;
    }

    let server = published.cluster.server(PRODUCER)?;
    let user = server.bootstrap_user("access-admin", &["admin"]).await?;
    let signed_in = WyrdClient::from_environment(Environment::from([
        ("WYRD_SERVER_URL", server.base_url().ok_or("no public URL")?),
        ("WYRD_ACCESS_TOKEN", user.jwt().ok_or("no access token")?),
    ]))?;
    let grants = ExecutionGrants::connect_with(&signed_in).await?;
    let parent = CardPermissionScope::family(CardKind::Service, CardName::new(PARENT)?);
    let other = CardPermissionScope::family(CardKind::Service, CardName::new(OTHER)?);
    let pods = &published.cluster;
    let reader = async |name: &str| -> Result<(BindingSubject, Reader), JourneyError> {
        let created = grants
            .principals()
            .create_service_principal(&CreateServicePrincipalRequest {
                name: name.to_owned(),
                assignments: Vec::new(),
                description: None,
                workload_restriction: None,
            })
            .await?;
        let key = created.credential.into_secret_string();
        let subject = BindingSubject::Principal {
            id: created.principal_id,
            kind: PrincipalKindTag::Service,
        };
        let reader = Reader {
            peer: public_client(pods.server(COORDINATOR)?, &key)?,
            local: public_client(pods.server(WORKER)?, &key)?,
        };
        Ok((subject, reader))
    };
    let (narrow_account, narrow) = reader("one-parent-outputs").await?;
    grants
        .bind(
            &narrow_account,
            std::slice::from_ref(&parent),
            &[ExecutionGrant::Output],
        )
        .await?;
    grants
        .principals()
        .bind(&CreateRoleBindingRequest {
            subject: narrow_account,
            role: "viewer".to_owned(),
            scope: PermissionScope::Bifrost(BifrostPermissionScope::Schema(BifrostSchemaScope {
                catalog: "bifrost".to_owned(),
                schema: "bifrost".to_owned(),
            })),
        })
        .await?;
    let (wide_account, wide) = reader("both-parents-outputs").await?;
    let wide_bindings = grants
        .bind(
            &wide_account,
            &[parent.clone(), other.clone()],
            &[ExecutionGrant::Output],
        )
        .await?;
    let mut rights = Vec::new();
    for (name, right) in [
        ("summary-reader", ExecutionGrant::Summary),
        ("input-reader", ExecutionGrant::Input),
        ("progress-reader", ExecutionGrant::Progress),
    ] {
        let (account, reader) = reader(name).await?;
        grants
            .bind(&account, std::slice::from_ref(&parent), &[right])
            .await?;
        rights.push((right, reader));
    }

    let (misled_account, misled) = reader("misled-reader").await?;
    grants
        .bind(&misled_account, &[parent.clone(), other.clone()], &[])
        .await?;
    for grant in ExecutionGrant::ALL {
        let bound = grants
            .bind_table(&misled_account, grant.table_uid(foreign))
            .await;
        let refused = bound.err().map(|error| error.code());
        expect(
            &format!("binding a foreign {grant:?}"),
            &refused,
            &Some("WYRD_SPEC_400_VALIDATION"),
        )?;
    }
    let mut conn = server.pg_fixture().tenant_conn().await?;
    for table in [ExecutionGrant::Summary.fqn(), ExecutionGrant::Output.fqn()] {
        let stored = get_by_fqn(&mut conn, table).await?;
        let stored = stored.ok_or("the stored table is registered")?.table_uid;
        grants
            .bind_table(&misled_account, Uuid::from_slice(&stored)?)
            .await?;
    }
    drop(conn);

    for live in [true, false] {
        let rows = if live { "live" } else { "persisted" };
        published.verify_both().await?;
        let (won, lost) = published.complete_privately().await?;
        if !live {
            published.persist().await?;
        }
        let Published {
            won: ours, others, ..
        } = &published;
        let case = format!("{rows}, unpublished");
        published.shows(&case, &narrow, live, &[ours]).await?;
        published.shows(&case, &wide, live, &[ours, others]).await?;

        published.release().await?;
        published.won.insert(won);
        if !live {
            published.persist().await?;
        }
        let Published {
            won: ours, others, ..
        } = &published;
        if ours.iter().any(|name| name.ends_with(&lost.to_string())) {
            return Err("the losing result is among the winners".into());
        }
        let case = format!("{rows}, published");
        published.shows(&case, &narrow, live, &[ours]).await?;
        published.shows(&case, &wide, live, &[ours, others]).await?;
    }

    let Published {
        cluster,
        won: ours,
        others,
        ..
    } = &published;
    let count = |names: &BTreeSet<String>| i64::try_from(names.len());
    let peers =
        async |reader: &Reader, sql: &str| peer_counts(cluster, &PEERS, &reader.peer, sql).await;
    let everything = peers(&admin, KINDS).await?;
    let kinds: Vec<_> = everything.iter().map(|(kind, _)| kind.as_str()).collect();
    expect(
        "an administrator's kinds",
        &kinds,
        &vec!["input", "output", "progress"],
    )?;
    expect(
        "an output reader's kinds",
        &peers(&narrow, KINDS).await?,
        &vec![("output".to_owned(), count(ours)?)],
    )?;
    let matched = 3 * count(ours)?;
    expect(
        "outputs joined to the reader's own table",
        &peers(&narrow, BROADCAST).await?,
        &vec![
            ("group_0".to_owned(), matched),
            ("group_1".to_owned(), matched),
        ],
    )?;
    let foreigner = public_client(cluster.server(COORDINATOR)?, &foreign_key)?;
    // One file holds everything the other tenant stored.
    let theirs = peer_counts(cluster, &PEERS, &foreigner, SUMMARIES).await?;
    let elsewhere = vec![(elsewhere.execution_id.to_string(), 1)];
    expect("the other tenant's own summaries", &theirs, &elsewhere)?;

    for (right, reader) in &rights {
        let case = format!("a {right:?} reader");
        if *right == ExecutionGrant::Summary {
            let summaries = peers(reader, SUMMARIES).await?;
            let named: BTreeSet<_> = summaries.into_iter().collect();
            let ids = ours.iter().filter_map(|name| name.split_once('/'));
            let expected = ids.map(|(id, _)| (id.to_owned(), 1)).collect();
            expect(&case, &named, &expected)?;
            expect(
                &case,
                &refusal(&reader.peer, KINDS).await?,
                &Some(UNGRANTED),
            )?;
            continue;
        }
        let kind = if *right == ExecutionGrant::Input {
            "input"
        } else {
            "progress"
        };
        let seen: Vec<_> = peers(reader, KINDS)
            .await?
            .into_iter()
            .map(|row| row.0)
            .collect();
        expect(&case, &seen, &vec![kind.to_owned()])?;
        expect(
            &case,
            &refusal(&reader.peer, SUMMARIES).await?,
            &Some(UNGRANTED),
        )?;
    }
    for (reader, sql) in [
        (&narrow, SUMMARIES),
        (&narrow, JOINED),
        (&misled, SUMMARIES),
        (&misled, RESULTS),
    ] {
        for client in [&reader.peer, &reader.local] {
            expect(sql, &refusal(client, sql).await?, &Some(UNGRANTED))?;
        }
    }

    let hidden = format!(
        "SELECT 'hidden' AS filter_key, COUNT(*) AS matched \
         FROM bifrost.verification.execution_history \
         WHERE subject_name = '{OTHER}' AND kind = 'output'"
    );
    for (case, reader, matched) in [
        ("an administrator", &admin, count(others)?),
        ("the output reader", &narrow, 0),
    ] {
        let seen = peers(reader, &hidden).await?;
        expect(case, &seen, &vec![("hidden".to_owned(), matched)])?;
    }
    let divided = format!(
        "SELECT 'divided' AS filter_key, \
         SUM(1 / CASE WHEN subject_name = '{OTHER}' THEN 0 ELSE 1 END) AS matched \
         FROM bifrost.verification.execution_history"
    );
    if grouped_counts(&wide.peer, divided.clone()).await.is_ok() {
        return Err("dividing by the other parent's rows must fail who sees them".into());
    }
    let seen = peers(&narrow, &divided).await?;
    expect(
        "a division",
        &seen,
        &vec![("divided".to_owned(), count(ours)?)],
    )?;
    let mut paged = Vec::new();
    for offset in 0..=ours.len() + others.len() {
        paged.extend(peers(&narrow, &format!("{RESULTS} LIMIT 1 OFFSET {offset}")).await?);
    }
    expect("every page", &paged, &outputs([ours]))?;

    let revoke = async |binding: &RoleBindingView| grants.principals().unbind(&binding.id).await;
    let [_, other_parent, output] = &wide_bindings[..] else {
        return Err(format!("two parents and one right bind {wide_bindings:?}").into());
    };
    revoke(other_parent).await?;
    for (pod, client) in [("peers", &wide.peer), ("the worker", &wide.local)] {
        let expected = Some(outputs([ours]));
        let seen = within_propagation(&expected, async || {
            let seen = grouped_counts(client, RESULTS.to_owned()).await;
            seen.ok().map(|(rows, _)| rows)
        })
        .await;
        expect(&format!("one parent revoked, on {pod}"), &seen, &expected)?;
    }
    published
        .shows("one parent revoked", &wide, false, &[ours])
        .await?;
    revoke(output).await?;
    for (pod, client) in [("peers", &wide.peer), ("the worker", &wide.local)] {
        let expected = Some(UNGRANTED);
        let seen = within_propagation(&expected, async || {
            refusal(client, RESULTS).await.ok().flatten()
        })
        .await;
        expect(&format!("outputs revoked, on {pod}"), &seen, &expected)?;
    }
    published
        .shows("another reader's grant", &narrow, false, &[ours])
        .await?;

    published.stop.cancel();
    (&mut published.worker).await?;
    for pod in [COORDINATOR, 1, PRODUCER] {
        published.cluster.stop(pod).await?;
    }
    let alone = published.cluster.node_id(WORKER).as_uuid();
    published
        .cluster
        .await_membership(WORKER, "every other pod leaving", |entries| {
            entries.iter().all(|entry| entry.node_id == alone)
        })
        .await?;
    let polls = published.cluster.peer_body_polls();
    let (seen, _) = grouped_counts(&narrow.local, RESULTS.to_owned()).await?;
    expect("the worker alone", &seen, &outputs([&published.won]))?;
    expect("peer traffic", &published.cluster.peer_body_polls(), &polls)?;
    published.cluster.shutdown().await
}
