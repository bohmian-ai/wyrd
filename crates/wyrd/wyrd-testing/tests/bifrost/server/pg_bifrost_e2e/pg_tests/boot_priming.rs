//! A restarted server primes its catalog and footer caches before it is ready.
//!
//! Each journey publishes real Vortex files, restarts or adds a server over the
//! same Postgres and object storage, and queries it through the public client.

use std::time::{Duration, Instant};

use bifrost_oracle::catalog::{
    BifrostCatalog, TableRef, reset_cut_reads_for_test, reset_metadata_reads_for_test,
};
use bifrost_oracle::oracle::{BootPrimingLimits, BootPrimingOutcome};
use secrecy::SecretString;
use wyrd_server_foundation::ServerTarget;
use wyrd_spec::DataTenantId;
use wyrd_testing::bifrost::scribe_helpers::tenant_key;
use wyrd_testing::listener_stall::ListenerStallProxy;
use wyrd_testing::server::{HeldBootRead, WyrdTestServerBuilder};

use super::*;

/// Postgres channel cut invalidations arrive on.
const CUT_CHANNEL: &str = "bifrost_cut";
/// Bound on any awaited cache change; a stalled listener takes the longest.
const WAIT: Duration = Duration::from_secs(60);

/// Production limits with room for an unoptimized boot.
fn unhurried() -> BootPrimingLimits {
    BootPrimingLimits {
        window: WAIT,
        startup_target: Duration::from_secs(600),
        ..BootPrimingLimits::default()
    }
}

/// A server that primes under `limits`.
///
/// It runs no Forge, whose background statements and object reads would be
/// counted against a measured query.
fn primed(limits: BootPrimingLimits) -> WyrdTestServerBuilder {
    WyrdTestServer::builder()
        .with_bifrost_target_for_test(ServerTarget::Direct)
        .with_boot_priming_for_test(limits)
}

/// A query client on `srv` that has already exchanged its key, and whose audit
/// of that is written, so neither counts against the next query.
///
/// # Panics
///
/// Panics when the client cannot authenticate or the outbox does not settle.
async fn reader(srv: &WyrdTestServer, key: &SecretString) -> Bifrost {
    let bifrost = Bifrost::query_only(&client_for(srv, key.clone()));
    bifrost.running().await.expect("the reader authenticates");
    settle(srv).await;
    bifrost
}

/// Writes the audit staged on `srv` so far, whose background statements and
/// object reads are not the next query's.
///
/// # Panics
///
/// Panics when the outbox does not settle.
async fn settle(srv: &WyrdTestServer) {
    let settled = srv.settle_bifrost_outbox().await;
    settled.expect("the outbox settles");
}

/// Registers `fqn` and bulk loads `ids` into it as published Vortex files.
///
/// # Panics
///
/// Panics when registration or the load fails.
async fn publish(srv: &WyrdTestServer, key: &SecretString, fqn: &str, ids: std::ops::Range<i64>) {
    let client = client_for(srv, key.clone());
    let bifrost = Bifrost::connect_with(
        &client,
        BifrostOptions {
            table: Some(table(fqn)),
            ..BifrostOptions::default()
        },
    )
    .await
    .expect("the writer connects");
    bifrost.register().await.expect("register the table");
    let rows: Vec<_> = ids
        .map(|id| IdValueRow::new(id, &format!("value-{id}")))
        .collect();
    bulk_load_rows(&bifrost, fqn, &rows).await;
    bifrost.shutdown().await.expect("shutdown drains and stops");
}

/// `(COUNT(*), MIN(id), MAX(id))` of `fqn`.
///
/// # Panics
///
/// Panics when the query fails.
async fn aggregate(bifrost: &Bifrost, fqn: &str) -> (i64, i64, i64) {
    let batches = collect(
        bifrost,
        format!("SELECT COUNT(*) AS n, MIN(id) AS lo, MAX(id) AS hi FROM {fqn}"),
    )
    .await
    .expect("the aggregate succeeds");
    let one = |name: &str| {
        primitive_col::<arrow::datatypes::Int64Type>(&batches, name)[0].expect("non-null aggregate")
    };
    (one("n"), one("lo"), one("hi"))
}

/// The catalog name of `fqn`.
///
/// # Panics
///
/// Panics when `fqn` is not a table name.
fn table_ref(fqn: &str) -> TableRef {
    TableRef::parse_fqn(fqn).expect("a journey table name")
}

/// Where `fqn`'s current metadata document is stored.
///
/// # Panics
///
/// Panics when the cut cannot be read.
async fn metadata_location(srv: &WyrdTestServer, tenant: DataTenantId, fqn: &str) -> String {
    srv.bifrost_catalog()
        .read_cut(tenant, &[table_ref(fqn)])
        .await
        .expect("read the cut")
        .remove(0)
        .metadata_location
}

/// Waits until `catalog` no longer caches `fqn`'s cut.
///
/// # Panics
///
/// Panics when the cut is still cached after [`WAIT`].
async fn dropped_cut(catalog: &BifrostCatalog, tenant: DataTenantId, fqn: &str) {
    let deadline = Instant::now() + WAIT;
    while catalog.cut_is_cached_for_test(tenant, &table_ref(fqn)) {
        assert!(Instant::now() < deadline, "{fqn}: the cut stayed cached");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Reads of Postgres cuts and of metadata documents since the last call.
fn metadata_loads() -> (usize, usize) {
    (reset_cut_reads_for_test(), reset_metadata_reads_for_test())
}

/// A server start that has not finished.
type PendingStart<'a> = std::pin::Pin<
    Box<
        dyn Future<Output = Result<WyrdTestServer, wyrd_testing::server::WyrdTestServerError>> + 'a,
    >,
>;

/// Drives `start` until its boot is held at `held`, returning it with the
/// starting server's catalog.
///
/// # Panics
///
/// Panics when the start finishes first.
async fn held_start<'a>(
    start: impl Future<Output = <PendingStart<'a> as Future>::Output> + 'a,
    held: &HeldBootRead,
) -> (PendingStart<'a>, Arc<BifrostCatalog>) {
    let mut start: PendingStart<'a> = Box::pin(start);
    let catalog = tokio::select! {
        catalog = held.reached() => catalog,
        _ = &mut start => panic!("the server started before it was primed"),
    };
    (start, catalog)
}

/// Readiness of every Oracle in cluster membership, oldest start first.
///
/// # Panics
///
/// Panics when membership cannot be read.
async fn oracle_readiness(srv: &WyrdTestServer) -> Vec<bool> {
    let pool = srv.pg_fixture().superuser_pool().expect("superuser pool");
    sqlx::query_scalar(
        "SELECT ready FROM vala.cluster_nodes WHERE role='oracle' ORDER BY started_at",
    )
    .fetch_all(&pool)
    .await
    .expect("read cluster membership")
}

/// What answering the first aggregate on a freshly started server cost.
struct FirstQuery {
    /// Statements the process issued, other than authentication.
    statements: Vec<String>,
    /// Cuts and metadata documents loaded.
    loads: (usize, usize),
    /// Object gets of every form, and heads.
    object_reads: usize,
    /// Time to the validated terminal.
    elapsed: Duration,
}

/// Runs the first aggregate over `fqn` on `srv` and measures it.
///
/// # Panics
///
/// Panics when the query fails or returns other than `expected`.
async fn first_query(
    srv: &WyrdTestServer,
    logs: &wyrd_testing::logs::LogCapture,
    key: &SecretString,
    fqn: &str,
    expected: (i64, i64, i64),
) -> FirstQuery {
    let bifrost = reader(srv, key).await;
    metadata_loads();
    let logged = logs.text().len();
    let reads = srv.object_reads_for_test().reads();
    let started = Instant::now();
    assert_eq!(aggregate(&bifrost, fqn).await, expected);
    FirstQuery {
        elapsed: started.elapsed(),
        statements: non_auth_sql_statements(&logs.text()[logged..])
            .into_iter()
            .map(str::to_owned)
            .collect(),
        loads: metadata_loads(),
        object_reads: srv.object_reads_for_test().reads() - reads,
    }
}

/// After a primed start the first metadata aggregate issues no statement and
/// reads no metadata document or object; after an unprimed one it does all
/// three.
///
/// The unprimed start is what makes the zeros meaningful: it drives the same
/// query over the same files through the same probes. Each server starts beside
/// its predecessor, so its startup time holds no shutdown.
///
/// # Panics
///
/// Panics when either first query costs otherwise or returns other rows, or
/// priming finished after the server was ready.
#[tokio::test]
async fn the_first_query_after_a_primed_restart_reads_no_metadata() {
    /// Rows loaded: more than two statistics zones.
    const LOADED: i64 = 20_000;
    let logs = wyrd_testing::logs::LogCapture::install_global()
        .expect("this test owns its process's subscriber");
    let srv = WyrdTestServer::start_bound().await.expect("server start");
    let key = tenant_key(&srv, srv.data_tenant_id()).await;
    let fqn = owned_fqn("primed");
    publish(&srv, &key, &fqn, 0..LOADED).await;
    let expected = (LOADED, 0, LOADED - 1);

    let unprimed = srv
        .start_bound_replica(
            WyrdTestServer::builder().with_bifrost_target_for_test(ServerTarget::Direct),
        )
        .await
        .expect("unprimed start");
    srv.shutdown().await.expect("server shutdown");
    let report = unprimed.boot_priming().expect("an Oracle reports priming");
    assert_eq!(report.outcome, BootPrimingOutcome::DeadlineReached);
    let cold = first_query(&unprimed, &logs, &key, &fqn, expected).await;
    assert!(!cold.statements.is_empty(), "a cold query reads its cut");
    assert_eq!(cold.loads, (1, 1));
    assert!(cold.object_reads > 0, "a cold query reads objects");

    let started = Instant::now();
    let srv = unprimed
        .start_bound_replica(primed(unhurried()))
        .await
        .expect("primed start");
    let startup = started.elapsed();
    unprimed.shutdown().await.expect("server shutdown");
    let report = srv.boot_priming().expect("priming ran").clone();
    assert_eq!(report.outcome, BootPrimingOutcome::Completed);
    assert!(report.files > 0 && report.retained_bytes > 0, "{report:?}");
    assert_eq!((report.discarded, report.skipped), (0, 0), "{report:?}");
    assert!(report.finished_at <= started + startup);

    let warm = first_query(&srv, &logs, &key, &fqn, expected).await;
    assert_eq!(warm.statements, Vec::<String>::new());
    assert_eq!(warm.loads, (0, 0));
    assert_eq!(warm.object_reads, 0, "a primed query reads no object");
    println!(
        "startup {startup:?} (priming {:?}); first query {:?} primed, {:?} cold",
        report.elapsed, warm.elapsed, cold.elapsed
    );
    srv.shutdown().await.expect("server shutdown");
}

/// Two tenants' identically named tables are both primed, and each tenant
/// reads only its own.
///
/// # Panics
///
/// Panics when a tenant reads the other's rows or its table was not primed.
#[tokio::test]
async fn priming_keeps_same_named_tables_of_two_tenants_apart() {
    let srv = WyrdTestServer::start_bound().await.expect("server start");
    let first = srv.data_tenant_id();
    let second = srv.seed_tenant("prime-other").await.expect("second tenant");
    let first_key = tenant_key(&srv, first).await;
    let second_key = tenant_key(&srv, second).await;
    let fqn = owned_fqn("shared_name");
    publish(&srv, &first_key, &fqn, 0..10).await;
    publish(&srv, &second_key, &fqn, 100..105).await;

    let srv = srv
        .restart_bound(primed(unhurried()))
        .await
        .expect("primed restart");
    let catalog = srv.bifrost_catalog();
    for tenant in [first, second] {
        assert!(catalog.cut_is_cached_for_test(tenant, &table_ref(&fqn)));
    }
    let (one, two) = (
        reader(&srv, &first_key).await,
        reader(&srv, &second_key).await,
    );
    metadata_loads();
    assert_eq!(aggregate(&one, &fqn).await, (10, 0, 9));
    assert_eq!(aggregate(&two, &fqn).await, (5, 100, 104));
    assert_eq!(metadata_loads(), (0, 0), "both tables were primed");
    srv.shutdown().await.expect("server shutdown");
}

/// A publication and a definition change that land while another server is
/// loading a metadata document, a manifest, or a footer, discard what it built
/// from the older cuts and spare the table neither touched.
///
/// What was still loading never enters a cache under its old immutable
/// location either: neither document nor snapshot when the document was held,
/// and no snapshot when its manifest was.
///
/// The server stays unready in the cluster while it is held and is ready only
/// once released.
///
/// # Panics
///
/// Panics when a superseded entry survives, the untouched table is not primed,
/// readiness precedes priming, or a later read misses either change.
#[tokio::test]
async fn changes_during_priming_discard_the_superseded_entries() {
    let srv = WyrdTestServer::start_bound().await.expect("server start");
    let tenant = srv.data_tenant_id();
    let key = tenant_key(&srv, tenant).await;
    let editor = reader(&srv, &key).await;
    for (object, bloom, holds_altered) in [
        (".metadata.json", "value", false),
        ("-m0.avro", "value", true),
        (".vortex", "id", false),
    ] {
        let [published, altered, untouched] =
            ["race_published", "race_altered", "race_untouched"].map(owned_fqn);
        for fqn in [&published, &altered, &untouched] {
            publish(&srv, &key, fqn, 0..10).await;
        }
        let loading = if holds_altered { &altered } else { &published };
        let superseded = metadata_location(&srv, tenant, loading).await;
        let kept = metadata_location(&srv, tenant, &untouched).await;
        let ready_before = oracle_readiness(&srv).await;
        let held = HeldBootRead::on(&[&table_ref(loading).name, object]);
        let builder = primed(unhurried()).with_held_boot_read_for_test(&held);
        let start = srv.start_bound_replica(builder);
        let (mut start, catalog) = held_start(start, &held).await;
        for fqn in [&published, &altered, &untouched] {
            assert!(catalog.cut_is_cached_for_test(tenant, &table_ref(fqn)));
        }

        publish(&srv, &key, &published, 10..25).await;
        let name = table_ref(&altered).name;
        let version = alter(&editor, &name, bloom).await;
        dropped_cut(&catalog, tenant, &published).await;
        dropped_cut(&catalog, tenant, &altered).await;
        assert!(
            futures_util::FutureExt::now_or_never(&mut start).is_none(),
            "a server is not ready while it primes"
        );
        let mut readiness = ready_before;
        readiness.push(false);
        assert_eq!(oracle_readiness(&srv).await, readiness, "{object}");
        held.release();
        let replica = start.await.expect("the replica becomes ready");
        *readiness.last_mut().expect("the replica's row") = true;
        assert_eq!(oracle_readiness(&srv).await, readiness, "{object}");

        let report = replica.boot_priming().expect("priming ran");
        assert_eq!(report.outcome, BootPrimingOutcome::Completed);
        assert!(report.discarded > 0, "{object}: {report:?}");
        assert_eq!(report.skipped, 0, "{object}: {report:?}");
        for (fqn, primed) in [(&published, false), (&altered, false), (&untouched, true)] {
            assert_eq!(
                catalog.cut_is_cached_for_test(tenant, &table_ref(fqn)),
                primed,
                "{object}: {fqn}"
            );
        }
        let (document, snapshot) = catalog.location_is_cached_for_test(tenant, &superseded);
        match object {
            ".metadata.json" => assert!(!document && !snapshot, "{document} {snapshot}"),
            "-m0.avro" => assert!(!snapshot, "a superseded snapshot was kept"),
            // Both were complete, and current, before the footer was read.
            _ => {}
        }
        assert_eq!(
            catalog.location_is_cached_for_test(tenant, &kept),
            (true, true),
            "{object}: the untouched table is primed"
        );
        let bifrost = reader(&replica, &key).await;
        let probe = replica.object_reads_for_test();
        let reads = probe.reads();
        metadata_loads();
        assert_eq!(aggregate(&bifrost, &untouched).await, (10, 0, 9));
        assert_eq!((metadata_loads(), probe.reads()), ((0, 0), reads));
        assert_eq!(aggregate(&bifrost, &published).await, (25, 0, 24));
        assert_eq!(metadata_loads(), (1, 1), "{object}: read anew");
        assert_eq!(aggregate(&bifrost, &altered).await, (10, 0, 9));
        assert_eq!(metadata_loads().0, 1, "{object}: read anew");
        let described = bifrost.describe_table("bifrost.datasets", &name).await;
        let described = described.expect("describe on the replica");
        assert_eq!(described.table_version, version);
        replica.shutdown().await.expect("replica shutdown");
    }
    srv.shutdown().await.expect("server shutdown");
}

/// Declares a bloom filter on `column` of `name`, returning the new version.
///
/// # Panics
///
/// Panics when the table cannot be described or edited.
async fn alter(editor: &Bifrost, name: &str, column: &str) -> wyrd_spec::vala::ids::TableVersion {
    let before = editor
        .describe_table("bifrost.datasets", name)
        .await
        .expect("describe the table");
    let edit = wyrd_spec::vala::api::AlterTableRequest {
        expected_table_version: before.table_version,
        physical_layout: Some(wyrd_spec::vala::api::PhysicalLayoutEdit {
            bloom_columns: Some(vec![column.to_owned()]),
            ..Default::default()
        }),
        add_columns: None,
        rename_columns: None,
    };
    editor
        .alter_table("bifrost.datasets", name, &edit)
        .await
        .expect("the definition edit commits")
        .table_version
}

/// A listener lost while priming drops every cut, the footer still loading is
/// discarded, and the server still becomes ready. No read is stale during the outage, and once a
/// listener subscribes again the caches serve and hear the next publication.
///
/// # Panics
///
/// Panics when a cut or footer outlives the lost listener, a read is stale, or caching does not resume.
#[tokio::test]
async fn a_lost_listener_discards_priming_and_recovers() {
    let srv = WyrdTestServer::start_bound().await.expect("server start");
    let tenant = srv.data_tenant_id();
    let key = tenant_key(&srv, tenant).await;
    let fqn = owned_fqn("listener");
    publish(&srv, &key, &fqn, 0..10).await;

    let dsns = wyrd_sql::dsn::ResolvedDsns::from_env().expect("test DSNs");
    let proxy = Arc::new(ListenerStallProxy::start(&dsns).await.expect("proxy"));
    let held = HeldBootRead::on(&[&table_ref(&fqn).name, ".vortex"]);
    let builder = primed(unhurried())
        .with_held_boot_read_for_test(&held)
        .with_postgres_proxy_for_test(Arc::clone(&proxy));
    let (start, catalog) = held_start(srv.start_bound_replica(builder), &held).await;
    assert!(catalog.cut_is_cached_for_test(tenant, &table_ref(&fqn)));
    assert_eq!(proxy.stall(CUT_CHANNEL), 1, "the listener was subscribed");
    dropped_cut(&catalog, tenant, &fqn).await;
    publish(&srv, &key, &fqn, 10..15).await;
    held.release();
    let replica = start.await.expect("the replica becomes ready");
    let report = replica.boot_priming().expect("priming ran");
    assert_eq!(report.files, 0, "{report:?}");
    assert!(report.discarded > 0, "{report:?}");
    assert!(!catalog.cut_is_cached_for_test(tenant, &table_ref(&fqn)));

    let bifrost = reader(&replica, &key).await;
    assert_eq!(aggregate(&bifrost, &fqn).await, (15, 0, 14));
    assert!(!catalog.cut_is_cached_for_test(tenant, &table_ref(&fqn)));
    proxy.restore(CUT_CHANNEL);
    tokio::time::timeout(WAIT, catalog.cut_listener_ready())
        .await
        .expect("a listener subscribes again");
    aggregate(&bifrost, &fqn).await;
    metadata_loads();
    assert_eq!(aggregate(&bifrost, &fqn).await, (15, 0, 14));
    assert_eq!(metadata_loads(), (0, 0), "caching resumed");
    publish(&srv, &key, &fqn, 15..20).await;
    dropped_cut(&catalog, tenant, &fqn).await;
    assert_eq!(aggregate(&bifrost, &fqn).await, (20, 0, 19));
    replica.shutdown().await.expect("replica shutdown");
    srv.shutdown().await.expect("server shutdown");
}

/// Bytes `srv`'s node ledger charges to Oracle, bytes its file cache and its
/// range cache retain, and how many footers its footer cache does.
///
/// # Panics
///
/// Panics when the server composed no Oracle resources or its ledger cannot be
/// read.
fn retained_by_oracle(srv: &WyrdTestServer) -> [usize; 4] {
    let bifrost = &srv.state().bifrost;
    let oracle = bifrost
        .resources()
        .and_then(bifrost_oracle::resources::BifrostRoleResources::oracle);
    let ledger = oracle.expect("Oracle resources").snapshot();
    let storage = bifrost.bifrost_storage().expect("Bifrost storage");
    [
        ledger.expect("read the ledger").oracle_memory_used_bytes,
        storage
            .immutable_file_cache()
            .map_or(0, |files| files.accounted_bytes().0),
        storage
            .data_cache()
            .map_or(0, |ranges| ranges.total_bytes()),
        storage.metadata_cache().map_or(0, |footers| footers.len()),
    ]
}

/// A server that may keep nothing, may keep one byte, or runs out of time
/// retains nothing, still becomes ready, and answers from the store. A server
/// that may keep more shows the same ledger and caches fill.
///
/// # Panics
///
/// Panics when a restart fails, priming reports another end or leaves an entry
/// or a task behind, or a query fails.
#[tokio::test]
async fn a_server_that_cannot_prime_still_serves() {
    let mut srv = WyrdTestServer::start_bound().await.expect("server start");
    let tenant = srv.data_tenant_id();
    let key = tenant_key(&srv, tenant).await;
    let fqn = owned_fqn("limits");
    publish(&srv, &key, &fqn, 0..10).await;

    let uncached = primed(unhurried()).with_bifrost_storage_io_for_test(
        wyrd_server_bifrost::config::BifrostStorageIoConfig {
            metadata_cache_bytes: Some(0),
            ..Default::default()
        },
    );
    let tight = primed(BootPrimingLimits {
        max_bytes: 1,
        ..unhurried()
    });
    for (builder, outcome, budget) in [
        (uncached, BootPrimingOutcome::Disabled, 0),
        (tight, BootPrimingOutcome::BudgetSpent, 1),
    ] {
        srv = srv.restart_bound(builder).await.expect("restart");
        let report = srv.boot_priming().expect("priming ran");
        assert_eq!(report.outcome, outcome, "{report:?}");
        assert_eq!(report.budget_bytes, budget, "{report:?}");
        assert_eq!((report.tables, report.files), (0, 0), "{report:?}");
        assert_eq!(report.retained_bytes, 0, "{report:?}");
        let catalog = srv.bifrost_catalog();
        assert!(!catalog.cut_is_cached_for_test(tenant, &table_ref(&fqn)));
        assert_eq!(catalog.metadata_documents_for_test(), 0, "{outcome:?}");
        assert_eq!(retained_by_oracle(&srv), [0; 4], "{outcome:?}");
        let bifrost = reader(&srv, &key).await;
        assert_eq!(aggregate(&bifrost, &fqn).await, (10, 0, 9), "{outcome:?}");
        assert_eq!(select_id_values(&bifrost, &fqn).await.len(), 10);
    }

    srv = srv
        .restart_bound(primed(unhurried()))
        .await
        .expect("restart");
    let report = srv.boot_priming().expect("priming ran");
    let [charged, files, ..] = retained_by_oracle(&srv);
    assert!(report.files > 0 && files > 0, "{report:?}");
    assert_eq!(charged, report.retained_bytes, "{report:?}");

    // Never released, so only the deadline can end it.
    let held = HeldBootRead::on(&[&table_ref(&fqn).name, ".vortex"]);
    let brief = primed(BootPrimingLimits {
        window: Duration::from_secs(3),
        ..unhurried()
    })
    .with_held_boot_read_for_test(&held);
    let (start, _) = held_start(srv.start_bound_replica(brief), &held).await;
    let late = start.await.expect("the replica becomes ready");
    assert!(!held.is_held(), "the deadline drops the read in flight");
    let report = late.boot_priming().expect("priming ran");
    assert_eq!(report.outcome, BootPrimingOutcome::DeadlineReached);
    assert_eq!(report.files, 0, "{report:?}");
    let bifrost = reader(&late, &key).await;
    assert_eq!(aggregate(&bifrost, &fqn).await, (10, 0, 9));
    late.shutdown().await.expect("replica shutdown");
    srv.shutdown().await.expect("server shutdown");
}

/// Dropping a priming run aborts the read it was waiting for.
///
/// # Panics
///
/// Panics when the read is never reached or outlives the dropped run.
#[tokio::test]
async fn dropping_a_priming_run_aborts_its_reads() {
    let srv = WyrdTestServer::start_bound().await.expect("server start");
    let key = tenant_key(&srv, srv.data_tenant_id()).await;
    let fqn = owned_fqn("dropped");
    publish(&srv, &key, &fqn, 0..10).await;

    let stall = Arc::new(wyrd_testing::bifrost::object_reads::ReadStall::default());
    let on = vec![table_ref(&fqn).name, ".vortex".to_owned()];
    srv.object_reads_for_test()
        .arm_stall_on(on, Arc::clone(&stall));
    let oracle = srv.state().bifrost.oracle().expect("the server's Oracle");
    let directory = srv.operator_pool();
    let never = tokio_util::sync::CancellationToken::new();
    let limits = unhurried();
    let mut run = Box::pin(oracle.engine().prime_boot_metadata(
        &limits,
        Instant::now(),
        &directory,
        &never,
    ));
    tokio::select! {
        () = stall.wait_until_reached() => {}
        report = &mut run => panic!("priming ended before the held read: {report:?}"),
    }
    drop(run);
    // An aborted task is dropped when its worker next runs it.
    tokio::time::timeout(Duration::from_secs(5), async {
        while Arc::strong_count(&stall) > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the read ends with its run");
    srv.shutdown().await.expect("server shutdown");
}

/// SIGTERM during priming ends it with the read in flight, leaves the server
/// unready in the cluster, and lets the process finish its shutdown.
///
/// The signal reaches every server in this process, as it would the one server
/// of a real one.
///
/// # Panics
///
/// Panics when priming ends otherwise, its read survives, Oracle is activated,
/// or a server does not stop.
#[tokio::test]
async fn sigterm_during_priming_cancels_it() {
    let srv = WyrdTestServer::start_bound().await.expect("server start");
    let key = tenant_key(&srv, srv.data_tenant_id()).await;
    let fqn = owned_fqn("signalled");
    publish(&srv, &key, &fqn, 0..10).await;

    let held = HeldBootRead::on(&[&table_ref(&fqn).name, ".vortex"]);
    let builder = primed(unhurried()).with_held_boot_read_for_test(&held);
    let (start, _) = held_start(srv.start_replica(builder), &held).await;
    let sent = std::process::Command::new("kill")
        .args(["-TERM", &std::process::id().to_string()])
        .status()
        .expect("send the signal");
    assert!(sent.success());
    let cancelled = tokio::time::timeout(WAIT, start)
        .await
        .expect("the signal ends startup")
        .expect("composition returns for its supervised shutdown");
    assert!(!held.is_held(), "no priming read is left running");
    let report = cancelled.boot_priming().expect("priming ran");
    assert_eq!(report.outcome, BootPrimingOutcome::Cancelled);
    assert_eq!(report.files, 0, "{report:?}");
    assert_eq!(oracle_readiness(&srv).await.last(), Some(&false));
    cancelled.shutdown().await.expect("the replica finishes");
    srv.shutdown().await.expect("the server finishes");
}

/// The path of `fqn`'s one published file on this host.
///
/// # Panics
///
/// Panics when the table cannot be pinned or its file is not local.
async fn published_file(
    srv: &WyrdTestServer,
    tenant: DataTenantId,
    fqn: &str,
) -> std::path::PathBuf {
    let catalog = srv.bifrost_catalog();
    let table = table_ref(fqn);
    let cut = catalog
        .read_cut(tenant, std::slice::from_ref(&table))
        .await
        .expect("read the cut")
        .remove(0);
    let pinned = catalog
        .materialize_cut(tenant, &table, cut)
        .await
        .expect("pin the table");
    let [file] = pinned.cached_snapshot.data_files.as_slice() else {
        panic!("one bulk load publishes one file");
    };
    let path = file.data_file_path.strip_prefix("file://");
    path.expect("local object storage").into()
}

/// A deleted object and one with a malformed seal are skipped: the server is
/// ready, their neighbours are primed, and a query of either bad table is
/// refused. So is a query of a table whose object disappears after its footer
/// was primed. None of them affects the good table, and each reads again on the
/// same server once its object is repaired.
///
/// # Panics
///
/// Panics when startup fails, a bad file is served or refused otherwise, the
/// good table is not primed or not readable afterwards, or a repaired table is
/// still refused.
#[tokio::test]
async fn bad_objects_are_skipped_and_spare_other_tables() {
    let logs = wyrd_testing::logs::LogCapture::install_global()
        .expect("this test owns its process's subscriber");
    let srv = WyrdTestServer::start_bound().await.expect("server start");
    let tenant = srv.data_tenant_id();
    let key = tenant_key(&srv, tenant).await;
    let [missing, malformed, vanishing, good] =
        ["missing", "malformed", "vanishing", "good"].map(owned_fqn);
    for fqn in [&missing, &malformed, &vanishing, &good] {
        publish(&srv, &key, fqn, 0..10).await;
    }
    let mut originals = Vec::new();
    for fqn in [&missing, &malformed, &vanishing] {
        let path = published_file(&srv, tenant, fqn).await;
        let bytes = std::fs::read(&path).expect("read the object");
        originals.push((fqn, path, bytes));
    }
    std::fs::remove_file(&originals[0].1).expect("delete the object");
    let (_, path, bytes) = &originals[1];
    let mut bytes = bytes.clone();
    let sealed = tenant.as_uuid().to_string();
    let at = bytes
        .windows(sealed.len())
        .rposition(|window| window == sealed.as_bytes())
        .expect("the file is sealed for its tenant");
    bytes[at..at + sealed.len()].fill(b'x');
    std::fs::write(path, bytes).expect("rewrite the object");

    let srv = srv
        .restart_bound(primed(unhurried()))
        .await
        .expect("the server is ready despite bad objects");
    let report = srv.boot_priming().expect("priming ran");
    assert_eq!(report.outcome, BootPrimingOutcome::Completed);
    assert_eq!(report.skipped, 2, "{report:?}");
    let log = logs.text();
    for (fqn, reason) in [
        (&missing, "disappeared after cut selection"),
        (&malformed, "query_tenant_invariant"),
    ] {
        let table = format!("table={}", table_ref(fqn).name);
        let skipped = log
            .lines()
            .find(|line| line.contains("boot priming skipped a file") && line.contains(&table));
        assert!(
            skipped.is_some_and(|line| line.contains(reason)),
            "{fqn}: {skipped:?}"
        );
    }
    let catalog = srv.bifrost_catalog();
    assert!(catalog.cut_is_cached_for_test(tenant, &table_ref(&vanishing)));
    let bifrost = reader(&srv, &key).await;
    // Only the primed footer can answer this without a read.
    let reads = srv.object_reads_for_test().reads();
    metadata_loads();
    assert_eq!(aggregate(&bifrost, &vanishing).await, (10, 0, 9));
    assert_eq!(metadata_loads(), (0, 0), "its catalog entries were primed");
    assert_eq!(srv.object_reads_for_test().reads(), reads, "so its footer");
    std::fs::remove_file(&originals[2].1).expect("delete the primed object");

    for (fqn, code) in [
        (&missing, "WYRD_VALA_500_QUERY_EXECUTION_FAILED"),
        (&malformed, "WYRD_VALA_500_QUERY_TENANT_INVARIANT"),
        (&vanishing, "WYRD_VALA_500_QUERY_EXECUTION_FAILED"),
    ] {
        let error = collect(&bifrost, format!("SELECT id, value FROM {fqn}"))
            .await
            .expect_err("a bad file is never served");
        assert_eq!(sdk_code(&error), code, "{fqn}: {error:?}");
    }
    settle(&srv).await;
    let reads = srv.object_reads_for_test().reads();
    metadata_loads();
    assert_eq!(aggregate(&bifrost, &good).await, (10, 0, 9));
    assert_eq!(metadata_loads(), (0, 0), "the good table was primed");
    assert_eq!(srv.object_reads_for_test().reads(), reads);
    assert_eq!(select_id_values(&bifrost, &good).await.len(), 10);

    for (fqn, path, bytes) in originals {
        std::fs::write(&path, bytes).expect("repair the object");
        let rows = select_id_values(&bifrost, fqn).await;
        assert_eq!(rows.len(), 10, "{fqn} reads again");
        assert_eq!(aggregate(&bifrost, fqn).await, (10, 0, 9), "{fqn}");
    }
    srv.shutdown().await.expect("server shutdown");
}

/// A process that serves no Oracle does not prime.
///
/// # Panics
///
/// Panics when an ingest or maintenance server primes or caches a cut.
#[tokio::test]
async fn a_server_without_oracle_does_not_prime() {
    let mut srv = WyrdTestServer::start_bound().await.expect("server start");
    let tenant = srv.data_tenant_id();
    let key = tenant_key(&srv, tenant).await;
    let fqn = owned_fqn("role");
    publish(&srv, &key, &fqn, 0..10).await;
    for target in [
        ServerTarget::BifrostIngest,
        ServerTarget::BifrostMaintenance,
    ] {
        srv = srv
            .restart_bound(primed(unhurried()).with_bifrost_target_for_test(target))
            .await
            .expect("restart without Oracle");
        assert!(srv.boot_priming().is_none(), "{target:?} primed");
        let catalog = srv.bifrost_catalog();
        assert!(!catalog.cut_is_cached_for_test(tenant, &table_ref(&fqn)));
    }
    srv.shutdown().await.expect("server shutdown");
}
