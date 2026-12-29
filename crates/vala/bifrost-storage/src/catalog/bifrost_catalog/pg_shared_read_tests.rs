//! Postgres-backed checks that concurrent cut misses share one catalog read,
//! and never one that is too old for the caller.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use futures_util::poll;
use secrecy::ExposeSecret as _;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use vala_sql::queries::oracle_reader_authority::TableCut;
use wyrd_dev_fixtures::pg::PgFixture;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::vala::ids::TableVersion;

use super::production_pin_tests::local_storage_owner;
use super::test_support::TestPause;
use super::{
    BifrostCatalog, CompactionRegistration, TEST_ELECTION_PAUSE, TEST_READ_PAUSE,
    reset_cut_reads_for_test,
};
use crate::catalog::error::BifrostCatalogError;
use crate::catalog::{TableAlteration, TableRef, TenantTableBinding};
use crate::namespaces::BifrostNamespace;

/// What one cut read returns.
type Cuts = Result<Vec<Arc<TableCut>>, BifrostCatalogError>;

/// Two catalogs, as two nodes, over one isolated database and warehouse.
struct Nodes {
    /// The node under test.
    node: BifrostCatalog,
    /// The node committing the edits `node` hears about or misses.
    editor: BifrostCatalog,
    /// Isolated database, dropped with the fixture.
    postgres: PgFixture,
    /// Warehouse root holding every metadata file.
    _warehouse: tempfile::TempDir,
}

impl Nodes {
    /// Starts the database and builds both catalogs over it.
    ///
    /// # Panics
    /// Panics when the database, warehouse, or a catalog cannot be created.
    async fn start() -> Self {
        let postgres = PgFixture::start().await.expect("postgres fixture starts");
        let warehouse = tempfile::tempdir().expect("warehouse directory");
        let build = async || {
            BifrostCatalog::new(
                postgres.catalog_dsn().expose_secret(),
                local_storage_owner(warehouse.path()),
                postgres.vala_postgres().clone(),
            )
            .await
            .expect("catalog builds over the fixture")
        };
        Self {
            node: build().await,
            editor: build().await,
            postgres,
            _warehouse: warehouse,
        }
    }

    /// Registers `name` with one nullable column for `tenant`.
    ///
    /// # Panics
    /// Panics when registration fails.
    async fn register(&self, tenant: DataTenantId, name: &str) -> TableRef {
        let table = TableRef::new(BifrostNamespace::Datasets, name);
        self.editor
            .register_dataset(
                tenant,
                Attribution::unresolved(),
                table.clone(),
                vec![arrow::datatypes::Field::new(
                    "value",
                    arrow::datatypes::DataType::Int64,
                    true,
                )],
                None,
                CompactionRegistration::default(),
            )
            .await
            .expect("dataset registers");
        table
    }

    /// Commits the edit after `version` of `table` from the other node: one
    /// more nullable column, so the new definition has a new field id.
    ///
    /// # Panics
    /// Panics when the edit does not commit.
    async fn edit(&self, table: &TableRef, version: TableVersion) {
        self.editor
            .alter_table(
                self.postgres.data_tenant_id(),
                table,
                TableAlteration {
                    expected_table_version: version,
                    physical_layout: wyrd_spec::vala::api::PhysicalLayoutEdit::default(),
                    add_columns: vec![arrow::datatypes::Field::new(
                        format!("added_after_{version}"),
                        arrow::datatypes::DataType::Int64,
                        true,
                    )],
                    rename_columns: Vec::new(),
                },
            )
            .await
            .expect("the edit commits");
    }

    /// Runs the node's production listener until the token is cancelled,
    /// returning once it is subscribed.
    ///
    /// # Panics
    /// Panics when the listener does not subscribe in time.
    async fn listen(&self) -> (CancellationToken, JoinHandle<()>) {
        let shutdown = CancellationToken::new();
        let (node, stop) = (self.node.clone(), shutdown.clone());
        let task = tokio::spawn(async move { node.watch_cuts(stop).await });
        within(async {
            while self.node.cut_cache.fill_generation().is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        (shutdown, task)
    }

    /// Starts `read` and returns once it has its result from Postgres but has
    /// neither cached nor returned it, with the notify that lets it finish.
    ///
    /// # Panics
    /// Panics when the read does not reach that point in time.
    async fn held<T: Send + 'static>(
        read: impl Future<Output = T> + Send + 'static,
    ) -> (JoinHandle<T>, Arc<Notify>) {
        Self::held_at(&TEST_READ_PAUSE, read).await
    }

    /// Starts `read` and returns once it waits at `pause`, with the notify
    /// that lets it go on.
    ///
    /// # Panics
    /// Panics when the read does not reach the pause in time.
    async fn held_at<T: Send + 'static>(
        pause: &TestPause,
        read: impl Future<Output = T> + Send + 'static,
    ) -> (JoinHandle<T>, Arc<Notify>) {
        let (reached, release) = Self::arm(pause);
        let task = tokio::spawn(read);
        within(reached.notified()).await;
        (task, release)
    }

    /// Arms `pause` for the next read to reach it, returning the notify it
    /// signals there and the one that lets it go on.
    ///
    /// # Panics
    /// Panics only if a thread panicked while holding the pause lock.
    fn arm(pause: &TestPause) -> (Arc<Notify>, Arc<Notify>) {
        let (reached, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        *pause.lock().expect("pause lock") = Some((Arc::clone(&reached), Arc::clone(&release)));
        (reached, release)
    }
}

/// Reads the cut of `tables` as an Oracle query does.
///
/// # Errors
/// Returns the catalog's own read failure.
///
/// # Panics
/// Panics when a table does not bind to `tenant`.
async fn cut(
    node: BifrostCatalog,
    tenant: DataTenantId,
    tables: Vec<TableRef>,
    not_before: Option<Instant>,
) -> Cuts {
    let bindings: Vec<_> = tables
        .iter()
        .map(|table| TenantTableBinding::resolve((tenant, table.clone())).expect("binds"))
        .collect();
    node.read_cut_cached_for_bindings(tenant, &tables, &bindings, not_before)
        .await
}

/// Awaits `future`, failing rather than hanging when it waits on a held read.
///
/// # Panics
/// Panics when `future` is not ready within thirty seconds.
async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("finishes without waiting on a held read")
}

/// The metadata document each cut points at.
fn locations(cuts: &[Arc<TableCut>]) -> Vec<&str> {
    cuts.iter()
        .map(|cut| cut.metadata_location.as_str())
        .collect()
}

/// Any number of concurrent identical cut misses cost one read, every caller
/// gets the tables in the order it asked for, repeats read nothing, and
/// another tenant's same-named table is read on its own.
///
/// # Panics
/// Panics when a read fails or a count, order, or tenant differs.
#[test]
fn concurrent_cut_misses_share_one_read() {
    wyrd_runtime::runtime().block_on(async {
        let nodes = Nodes::start().await;
        let tenant = nodes.postgres.data_tenant_id();
        let neighbour = nodes
            .postgres
            .seed_additional_tenant("shared-read-neighbour")
            .await
            .expect("second tenant");
        // Requested against name order, so a sorted result is caught.
        let tables = vec![
            nodes.register(tenant, "shared_b").await,
            nodes.register(tenant, "shared_a").await,
        ];
        nodes.register(neighbour, "shared_b").await;
        nodes.register(neighbour, "shared_a").await;
        let _listener = nodes.listen().await;
        let read = |tenant| cut(nodes.node.clone(), tenant, tables.clone(), None);

        for waiters in [1, 49] {
            nodes.node.evict_cut(tenant, &tables[0]);
            nodes.node.evict_cut(neighbour, &tables[0]);
            reset_cut_reads_for_test();
            let (leader, release) = Nodes::held(read(tenant)).await;
            let mut waiting = Box::pin(join_all((0..waiters).map(|_| read(tenant))));
            assert!(poll!(&mut waiting).is_pending());
            assert_eq!(reset_cut_reads_for_test(), 1, "{waiters} waiters joined");

            let foreign = within(read(neighbour)).await.expect("neighbour reads");
            assert!(foreign.iter().all(|cut| cut.identity.tenant == neighbour));
            assert_eq!(reset_cut_reads_for_test(), 1, "tenants never share");

            release.notify_one();
            let led = leader.await.expect("leader").expect("leader reads");
            for shared in within(waiting).await {
                let shared = shared.expect("waiter reads");
                assert_eq!(locations(&shared), locations(&led));
                let order: Vec<_> = shared
                    .iter()
                    .map(|cut| (cut.identity.tenant, cut.identity.table_name.as_str()))
                    .collect();
                assert_eq!(order, [(tenant, "shared_b"), (tenant, "shared_a")]);
            }
            read(tenant).await.expect("a repeat answers");
            assert_eq!(reset_cut_reads_for_test(), 0, "repeats read nothing");
        }
    });
}

/// A caller arriving after an edit's notification reads the edited table
/// itself instead of joining a read that began before it, and that older read
/// finishing last does not replace what the caller cached.
///
/// # Panics
/// Panics when a read fails or either caller sees the wrong version.
#[test]
fn a_read_in_flight_is_not_shared_past_a_notification() {
    wyrd_runtime::runtime().block_on(async {
        let nodes = Nodes::start().await;
        let tenant = nodes.postgres.data_tenant_id();
        let table = nodes.register(tenant, "edited_mid_read").await;
        let _listener = nodes.listen().await;
        let read_cut = || cut(nodes.node.clone(), tenant, vec![table.clone()], None);

        let (old_cut, release_cut) = Nodes::held(read_cut()).await;
        let before = nodes.node.cut_cache.fill_generation();
        nodes.edit(&table, TableVersion::INITIAL).await;
        within(async {
            while nodes.node.cut_cache.fill_generation() == before {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;

        let new_cut = within(read_cut()).await.expect("post-edit cut");

        release_cut.notify_one();
        let old_cut = old_cut.await.expect("older read").expect("older cut");
        assert_ne!(locations(&old_cut), locations(&new_cut));

        reset_cut_reads_for_test();
        let cached = read_cut().await.expect("cached cut");
        assert_eq!(locations(&cached), locations(&new_cut));
        assert_eq!(reset_cut_reads_for_test(), 0);
    });
}

/// Once the listener is lost, every caller reads Postgres itself rather than
/// joining a read begun before the loss, and neither that read nor theirs is
/// cached for the next subscription.
///
/// # Panics
/// Panics when a read fails, waits on the held one, or a count differs.
#[test]
fn a_read_in_flight_is_not_shared_past_listener_loss() {
    wyrd_runtime::runtime().block_on(async {
        let nodes = Nodes::start().await;
        let tenant = nodes.postgres.data_tenant_id();
        let table = nodes.register(tenant, "deaf_mid_read").await;
        let (stop, listener) = nodes.listen().await;
        let read_cut = || cut(nodes.node.clone(), tenant, vec![table.clone()], None);

        let (old_cut, release_cut) = Nodes::held(read_cut()).await;
        stop.cancel();
        within(listener).await.expect("the listener stops");
        nodes.edit(&table, TableVersion::INITIAL).await;

        reset_cut_reads_for_test();
        for _ in 0..2 {
            within(read_cut()).await.expect("uncached cut");
        }
        assert_eq!(reset_cut_reads_for_test(), 2);

        let _listener = nodes.listen().await;
        release_cut.notify_one();
        old_cut.await.expect("older read").expect("older cut");
        read_cut().await.expect("first cut after resubscribing");
        assert_eq!(reset_cut_reads_for_test(), 1);
    });
}

/// A caller whose bound is later than the read in flight reads for itself and
/// sees a commit that read missed, and the older read finishing last leaves
/// the newer cut cached.
///
/// The node is marked listening without a subscription, so it never hears the
/// edit and only the bound can keep the caller fresh.
///
/// # Panics
/// Panics when a read fails, waits on the held one, or returns the wrong cut.
#[test]
fn a_cut_read_begun_before_the_bound_is_not_shared() {
    wyrd_runtime::runtime().block_on(async {
        let nodes = Nodes::start().await;
        let tenant = nodes.postgres.data_tenant_id();
        let table = nodes.register(tenant, "bounded_read").await;
        nodes.node.cut_cache.reset(true);
        let read = |bound| cut(nodes.node.clone(), tenant, vec![table.clone()], bound);

        let (older, release) = Nodes::held(read(None)).await;
        nodes.edit(&table, TableVersion::INITIAL).await;
        reset_cut_reads_for_test();
        let bound = Some(Instant::now());
        let fresh = within(read(bound)).await.expect("bounded cut");
        assert_eq!(reset_cut_reads_for_test(), 1);

        release.notify_one();
        let older = older.await.expect("older read").expect("older cut");
        assert_ne!(locations(&older), locations(&fresh));
        let cached = read(bound).await.expect("cached cut");
        assert_eq!(locations(&cached), locations(&fresh));
        assert_eq!(reset_cut_reads_for_test(), 0, "the newer cut stays cached");

        // A cut is only as fresh as the instant its read began: one that
        // began before the bound and ended after it does not satisfy it.
        nodes.node.evict_cut(tenant, &table);
        let (straddling, release) = Nodes::held(read(None)).await;
        let bound = Some(Instant::now());
        release.notify_one();
        straddling.await.expect("read").expect("cut");
        reset_cut_reads_for_test();
        read(bound).await.expect("bounded cut");
        assert_eq!(reset_cut_reads_for_test(), 1, "the cached cut is too old");
    });
}

/// A caller that missed the cache but was delayed until another caller's read
/// filled it and ended answers from the cache without a second read.
///
/// # Panics
/// Panics when the delayed caller reads Postgres or gets another answer.
#[test]
fn a_miss_delayed_past_anothers_read_reuses_it() {
    wyrd_runtime::runtime().block_on(async {
        let nodes = Nodes::start().await;
        let tenant = nodes.postgres.data_tenant_id();
        let table = nodes.register(tenant, "delayed_miss").await;
        let _listener = nodes.listen().await;
        let bound = Some(Instant::now());
        let read_cut = || cut(nodes.node.clone(), tenant, vec![table.clone()], bound);
        reset_cut_reads_for_test();

        let (late_cut, release_cut) = Nodes::held_at(&TEST_ELECTION_PAUSE, read_cut()).await;
        let first_cut = within(read_cut()).await.expect("first cut");
        assert_eq!(reset_cut_reads_for_test(), 1);

        release_cut.notify_one();
        let late_cut = within(late_cut).await.expect("task").expect("late cut");
        assert_eq!(
            reset_cut_reads_for_test(),
            0,
            "the delayed caller reads nothing"
        );
        assert!(Arc::ptr_eq(&late_cut[0], &first_cut[0]));
    });
}

/// A caller that joins a read answered from the cache under an earlier bound
/// than its own reads again instead of taking a cut older than its bound.
///
/// # Panics
/// Panics when the stricter caller accepts the cached cut.
#[test]
fn a_cached_answer_is_not_shared_past_a_later_bound() {
    wyrd_runtime::runtime().block_on(async {
        let nodes = Nodes::start().await;
        let tenant = nodes.postgres.data_tenant_id();
        let table = nodes.register(tenant, "rebound_answer").await;
        nodes.node.cut_cache.reset(true);
        let read = |bound| cut(nodes.node.clone(), tenant, vec![table.clone()], bound);

        let (lax, elect) = Nodes::held_at(&TEST_ELECTION_PAUSE, read(None)).await;
        let cached = within(read(None)).await.expect("fills the cache");
        nodes.edit(&table, TableVersion::INITIAL).await;
        let bound = Some(Instant::now());
        let (answering, answer) = Nodes::arm(&TEST_READ_PAUSE);
        elect.notify_one();
        within(answering.notified()).await;
        let mut strict = Box::pin(read(bound));
        assert!(poll!(&mut strict).is_pending(), "joins the lax read");

        reset_cut_reads_for_test();
        answer.notify_one();
        let lax = lax.await.expect("task").expect("lax cut");
        assert_eq!(locations(&lax), locations(&cached));
        let strict = within(strict).await.expect("strict cut");
        assert_ne!(locations(&strict), locations(&cached), "sees the edit");
        assert_eq!(reset_cut_reads_for_test(), 1);
    });
}

/// Dropping a waiter or the caller running the read leaves the others served,
/// a failed read fails its waiters once, and the next call succeeds.
///
/// # Panics
/// Panics when a caller is stranded, a failure is kept, or a count differs.
#[test]
fn a_dropped_or_failed_read_strands_no_caller() {
    wyrd_runtime::runtime().block_on(async {
        let nodes = Nodes::start().await;
        let tenant = nodes.postgres.data_tenant_id();
        let table = nodes.register(tenant, "dropped_reader").await;
        let _listener = nodes.listen().await;
        let read_cut =
            |table: &TableRef| Box::pin(cut(nodes.node.clone(), tenant, vec![table.clone()], None));
        reset_cut_reads_for_test();

        let (leading_cut, _held) = Nodes::held(read_cut(&table)).await;
        let (mut dropped, mut waiting) = (read_cut(&table), read_cut(&table));
        assert!(poll!(&mut dropped).is_pending() && poll!(&mut waiting).is_pending());
        drop(dropped);
        leading_cut.abort();
        within(waiting)
            .await
            .expect("the waiter takes the read over");
        assert_eq!(reset_cut_reads_for_test(), 2);
        read_cut(&table).await.expect("cached cut");
        assert_eq!(reset_cut_reads_for_test(), 0);

        let late = TableRef::new(BifrostNamespace::Datasets, "registered_late");
        let (failing_cut, release_cut) = Nodes::held(read_cut(&late)).await;
        let mut waiting = read_cut(&late);
        assert!(poll!(&mut waiting).is_pending());
        release_cut.notify_one();
        for failed in [failing_cut.await.expect("leader"), within(waiting).await] {
            assert!(matches!(failed, Err(BifrostCatalogError::TableNotFound(_))));
        }
        assert_eq!(reset_cut_reads_for_test(), 1);

        nodes.register(tenant, "registered_late").await;
        within(read_cut(&late)).await.expect("the retry reads");
    });
}
