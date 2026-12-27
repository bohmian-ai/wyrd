//! Tier-2 coverage for the periodic never-published orphan cleanup route.
//!
//! Orphan collection is the one Forge protocol that deletes objects no catalog
//! snapshot and no operation row names. Its safety therefore comes entirely
//! from the canonical writer grammar deciding what is addressable at all and
//! from the complete protection proof deciding what is deletable. These scenarios drive the real scheduler, worker, catalog, and
//! warehouse so that both halves are exercised by production code rather than
//! asserted about it.

use std::sync::Arc;

use bifrost_oracle::forge::{
    ForgeObjectStore, ForgeUnsettledOutput, ForgeWorker, ForgeWorkerConfig,
};
use chrono::Duration as ChronoDuration;
use iceberg::Catalog;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::rewrite_support::PromotedRewriteFixture;
use super::snapshot_expiration::object_exists;
use super::support::{
    CountingObjectStore, PromotionCatalogSeam, PromotionIntegrationFixture, SupervisedPromotion,
    manual_clock,
};

/// Returns this fixture table's Forge data root, the orphan cleanup plan prefix.
fn forge_root(fixture: &PromotionIntegrationFixture) -> String {
    format!("{}/data/forge", fixture.binding.object_prefix)
}

/// Writes one object directly into staging and returns its key.
///
/// # Panics
///
/// Panics when the object store rejects the write.
async fn seed_object(fixture: &PromotionIntegrationFixture, path: String) -> String {
    fixture.write_object(&path, b"lookalike".to_vec()).await;
    path
}

/// Asserts nothing durable names the objects the refused rewrite produced.
///
/// This is what makes the scenario a genuine rowless case: with no operation
/// row and no Reset generation, the collector has no durable evidence to
/// consult and must reach the object through the writer's own grammar and the
/// age floor alone.
///
/// # Panics
///
/// Panics when any durable owner turns out to name the produced objects.
async fn assert_no_durable_owner_names(
    fixture: &PromotionIntegrationFixture,
    forge: &Arc<bifrost_oracle::forge::Forge>,
) {
    assert_eq!(
        fixture.rewrite_phases().await,
        Vec::<String>::new(),
        "the refusal arrived before any Prepared operation row"
    );
    assert_eq!(
        forge
            .reset_generation_paths_for_test(&fixture.binding)
            .await
            .expect("reset generations read"),
        Vec::<String>::new(),
        "a rowless output needs no Reset row to be reclaimable"
    );
}

/// Seeds every object that merely resembles a rewrite output.
///
/// Listing discovers all of these under the same table prefix, so they are the
/// direct evidence that path grammar decides reach and never safety.
///
/// # Panics
///
/// Panics when the staging operator rejects a write.
pub(super) async fn seed_lookalikes(fixture: &PromotionIntegrationFixture) -> Vec<String> {
    let root = format!("{}/1", forge_root(fixture));
    let prefix = &fixture.binding.object_prefix;
    let mut lookalikes = Vec::new();
    for path in [
        format!("{prefix}/data/forge/{}-00001.parquet", Uuid::now_v7()),
        format!(
            "{prefix}/data/forge/v1/{}-00000-{}.parquet",
            Uuid::now_v7(),
            Uuid::now_v7()
        ),
        format!("{root}/{}-00000.parquet", Uuid::now_v7()),
        format!("{root}/{}-0000x-{}.parquet", Uuid::now_v7(), Uuid::now_v7()),
        format!("{prefix}/data/pod-a-01JABCDEF.parquet"),
        format!("{prefix}/metadata/orphan-lookalike.json"),
    ] {
        lookalikes.push(seed_object(fixture, path).await);
    }
    lookalikes
}

/// Asserts one classification for every path in `paths`.
///
/// # Panics
///
/// Panics when the production classifier fails or returns another verdict.
async fn assert_eligibility(
    forge: &Arc<bifrost_oracle::forge::Forge>,
    fixture: &PromotionIntegrationFixture,
    paths: &[String],
    expected: &str,
    why: &str,
) {
    for path in paths {
        assert_eq!(
            forge
                .gc_eligibility_for_test(&fixture.binding, path)
                .await
                .expect("eligibility classification"),
            expected,
            "{why}: {path}"
        );
    }
}

/// A rowless Forge output is reclaimed only through canonical identity and a
/// complete protection proof.
///
/// A managed rewrite that dies after producing objects but before its `Prepared`
/// operation row commits leaves physical output that no durable state names.
/// That is precisely the object this protocol exists for, and precisely the
/// object nothing else can prove is safe to delete — there is no Reset row, no
/// operation row to consult. So the proof runs the real failure, confirms the
/// durable absence it produces, and then requires the collector to reach that
/// object through the writer's own path grammar plus the age floor and nothing
/// else.
///
/// The lookalikes are the other half of the same claim. Listing discovers
/// everything under the table prefix, so an object that merely resembles a
/// rewrite output — a pre-version name, another version root, a Scribe pod object,
/// catalog metadata — must survive a real collection pass untouched. Path
/// grammar decides reach; it never decides safety.
///
/// # Panics
///
/// Panics when the fixture cannot start, the held attempt settles, or any
/// assertion about durable state, eligibility, or deletion fails.
#[tokio::test]
async fn rowless_output_uses_canonical_identity_and_full_protection() {
    let promoted = PromotedRewriteFixture::start_unpromoted("orphan_rowless").await;
    let object_store = CountingObjectStore::new(&promoted.fixture.storage);
    let catalog = PromotionCatalogSeam::new(
        promoted.fixture.catalog.iceberg_catalog(),
        object_store.read_counter(),
    );
    let (clock, control) = manual_clock();
    let mut supervisor = SupervisedPromotion::start(
        &promoted.fixture,
        Arc::clone(&catalog) as Arc<dyn Catalog>,
        Arc::clone(&object_store) as Arc<dyn ForgeObjectStore>,
        clock,
    );
    supervisor.run_one_success().await;

    // One real managed rewrite produces its outputs and is then refused by its
    // own cancellation token, which is the last authority checked before the
    // Prepared operation row would commit.
    supervisor.restart_worker();
    let worker_stop = supervisor.worker_stop();
    let error = supervisor
        .run_one_failure_holding_handoff(async {
            worker_stop.cancel();
        })
        .await;
    let outputs: Vec<ForgeUnsettledOutput> = supervisor
        .last_possible_rewrite_outputs()
        .expect("the refused rewrite reported its possible outputs");
    let forge = supervisor.forge();
    supervisor.shutdown().await;

    // Produced paths are reported as catalog locations; every durable owner
    // downstream addresses them as object keys relative to the warehouse root.
    let rowless: Vec<String> = outputs
        .iter()
        .filter(|output| output.settled)
        .map(|output| {
            let prefix = &promoted.fixture.binding.object_prefix;
            let at = output
                .path
                .find(prefix.as_str())
                .expect("a produced output is inside its own table binding");
            output.path[at..].to_owned()
        })
        .collect();
    assert!(
        !rowless.is_empty(),
        "the refused rewrite closed at least one real output: {error}"
    );
    for path in &rowless {
        assert!(
            object_exists(&promoted.fixture, path).await,
            "a refused publication leaves its produced object physically present"
        );
    }

    assert_no_durable_owner_names(&promoted.fixture, &forge).await;
    let lookalikes = seed_lookalikes(&promoted.fixture).await;

    // Before the age floor elapses, even a genuinely rowless output is retained.
    assert_eligibility(
        &forge,
        &promoted.fixture,
        &rowless,
        "TooYoung",
        "an output younger than the configured floor is never collectable",
    )
    .await;
    control
        .advance(ChronoDuration::hours(25))
        .expect("manual clock advance");
    assert_eligibility(
        &forge,
        &promoted.fixture,
        &rowless,
        "Eligible",
        "an aged rowless output is exactly what this protocol collects",
    )
    .await;
    assert_eligibility(
        &forge,
        &promoted.fixture,
        &lookalikes,
        "InvalidPath",
        "only the canonical output grammar is addressable by orphan collection",
    )
    .await;

    assert_collection_deletes_only_rowless(&forge, &promoted.fixture, &rowless, &lookalikes).await;
}

/// Runs one real collection pass and asserts what it did and did not delete.
///
/// # Panics
///
/// Panics when the pass fails, deletes the wrong count, or touches a lookalike
/// or the promoted live set.
async fn assert_collection_deletes_only_rowless(
    forge: &Arc<bifrost_oracle::forge::Forge>,
    fixture: &PromotionIntegrationFixture,
    rowless: &[String],
    lookalikes: &[String],
) {
    let deleted = forge
        .run_orphan_gc_for_test(&fixture.binding)
        .await
        .expect("the retained orphan owner runs");
    assert_eq!(
        deleted,
        rowless.len(),
        "the collector deletes exactly the rowless outputs it classified"
    );
    for path in rowless {
        assert!(
            !object_exists(fixture, path).await,
            "the collector did not delete the object it reported"
        );
    }
    for path in lookalikes {
        assert!(
            object_exists(fixture, path).await,
            "a lookalike path survives a real collection pass: {path}"
        );
    }
    assert!(
        !fixture.live_data_paths().await.is_empty(),
        "the promoted live set is untouched by orphan collection"
    );
}

/// Seeds one ready orphan-cleanup task carrying the exact closed plan.
///
/// The periodic planner writes this shape: one normalized Forge data root as
/// the plan's only input and one immutable object-age cutoff as its only
/// parameter. Seeding it directly keeps this scenario about the bounded scan
/// rather than about planning.
///
/// # Panics
///
/// Panics when the insert fails.
async fn seed_ready_orphan_task(fixture: &PromotionIntegrationFixture, cutoff_ms: i64) -> Uuid {
    seed_ready_orphan_task_at(fixture, cutoff_ms, forge_root(fixture)).await
}

/// Seeds one ready orphan-cleanup task whose scan prefix is `prefix`.
///
/// Identical to [`seed_ready_orphan_task`] except that the caller chooses the
/// plan's single input, which is what lets a scenario file a well-shaped prefix
/// that belongs to a different table under this table's task row.
///
/// # Panics
///
/// Panics when the insert fails.
async fn seed_ready_orphan_task_at(
    fixture: &PromotionIntegrationFixture,
    cutoff_ms: i64,
    prefix: String,
) -> Uuid {
    let task_id = Uuid::now_v7();
    let plan = serde_json::json!({
        "version": 1,
        "inputs": [prefix],
        "parameters": {"version": 1, "kind": "orphan_cleanup", "age_cutoff_ms": cutoff_ms},
    });
    let plan_hash = {
        use sha2::{Digest as _, Sha256};
        Sha256::digest(plan.to_string().as_bytes()).to_vec()
    };
    sqlx::query(
        "INSERT INTO vala.forge_tasks (task_id,data_tenant_id,catalog_name,namespace_name,table_name,strategy,base_snapshot_id,plan,plan_hash,estimated_files,estimated_bytes,state,ready_at) \
         VALUES ($1,$2,'wyrd-redux',$3,$4,'orphan_cleanup',$5,$6,$7,1,1,'ready',now())",
    )
    .bind(task_id)
    .bind(fixture.tenant.as_uuid())
    .bind(fixture.binding.table_ref.namespace.as_str())
    .bind(&fixture.binding.table_ref.name)
    .bind(0_i64)
    .bind(plan)
    .bind(plan_hash)
    .execute(fixture.operator_pool.pool())
    .await
    .expect("ready orphan-cleanup task seeds");
    task_id
}

/// Reads one orphan task's durable state and raw evidence.
///
/// # Panics
///
/// Panics when the diagnostic read fails.
pub(super) async fn orphan_task_row(
    fixture: &PromotionIntegrationFixture,
    task_id: Uuid,
) -> (String, Option<serde_json::Value>) {
    sqlx::query_as("SELECT state,evidence FROM vala.forge_tasks WHERE task_id=$1")
        .bind(task_id)
        .fetch_one(fixture.operator_pool.pool())
        .await
        .expect("the orphan task is readable")
}

/// Extracts the durable resume key from one task's evidence.
///
/// # Panics
///
/// Panics when the evidence is absent or carries no cursor.
pub(super) fn cursor_of(evidence: Option<&serde_json::Value>) -> String {
    let evidence = evidence.expect("a bounded pass leaves a durable cursor");
    let mut keys: Vec<&str> = evidence
        .as_object()
        .expect("task evidence is an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["start_after", "version"],
        "orphan task evidence records traversal only, never candidate ownership"
    );
    evidence
        .get("start_after")
        .and_then(serde_json::Value::as_str)
        .expect("the cursor names one object key")
        .to_owned()
}

/// Returns every catalog-reachable object under the Forge data root.
///
/// These are the leading, undeletable entries a bounded scan must walk past
/// before it can ever reach an orphan behind them.
///
/// # Panics
///
/// Panics when the live set cannot be read.
pub(super) async fn protected_forge_outputs(fixture: &PromotionIntegrationFixture) -> Vec<String> {
    let root = format!("{}/", forge_root(fixture));
    fixture
        .live_data_paths()
        .await
        .into_iter()
        .filter(|path| path.starts_with(&root))
        .collect()
}

/// Runs bounded passes until the one whose delete is left ambiguous.
///
/// Every pass before that must be pure traversal: it selects nothing, deletes
/// nothing, checkpoints the single key it completely classified, and returns
/// the same task to the pool without consuming retry budget.
///
/// # Panics
///
/// Panics when a pass is not claimable, a traversal pass deletes or fails, or
/// the scan never reaches the seeded orphan.
async fn traverse_until_ambiguous_delete(
    fixture: &PromotionIntegrationFixture,
    worker: &ForgeWorker,
    store: &CountingObjectStore,
    task_id: Uuid,
) -> Vec<String> {
    let stop = CancellationToken::new();
    let mut checkpoints = Vec::new();
    for _ in 0..16 {
        fixture.clear_task_backoff().await;
        let claim = worker
            .claim_for_test()
            .await
            .expect("claim transaction runs")
            .expect("the orphan task is claimable");
        assert_eq!(claim.task_id, task_id, "no other task is claimable");
        let outcome = worker
            .execute_orphan_cleanup_claim_for_test(claim, &stop)
            .await;
        let (state, evidence) = orphan_task_row(fixture, task_id).await;
        if let Err(error) = &outcome {
            assert!(
                matches!(error, bifrost_oracle::forge::ForgeError::ShutdownRetained),
                "only an unresolved prepared batch may end a bounded pass: {error}"
            );
            // Settlement belongs to the production worker loop, which this
            // phase-bypassing entrypoint deliberately does not run, so the
            // failed attempt is still the row's owner here.
            assert_eq!(
                state, "running",
                "a failed pass leaves settlement to the production loop"
            );
            return checkpoints;
        }
        assert_eq!(
            state, "retryable",
            "a bounded traversal pass returns the same task to the pool"
        );
        assert_eq!(
            store.deletes(),
            0,
            "a pass over protected entries deletes nothing"
        );
        checkpoints.push(cursor_of(evidence.as_ref()));
    }
    panic!("the bounded scan never reached the seeded orphan");
}

/// A bounded scan resumes exactly after its durable cursor and never starves.
///
/// The failure this exists to prevent is silent and permanent. When a table's
/// leading listing pages hold only catalog-reachable objects and every attempt
/// restarts the prefix, the eligible orphan behind them is never reached no
/// matter how often the task runs. The cursor is the whole fix, so the proof is
/// about the cursor: each bounded pass checkpoints the last key it completely
/// classified, and the next attempt hands exactly that key to the listing seam
/// instead of relisting what it already proved.
///
/// The ambiguous delete is the other half. A delete whose outcome is unknown
/// must not move the frontier past the object it was about to reclaim, and it
/// must not write candidate ownership into task evidence — the prepared
/// `OrphanGc` operation owns that recovery, and task evidence records traversal
/// only. The successor therefore resumes at the unchanged cursor, replays the
/// prepared batch, and only then exhausts the prefix and clears its evidence.
///
/// # Panics
///
/// Panics when the fixture cannot start or any cursor, deletion, or evidence
/// assertion fails.
#[tokio::test]
async fn bounded_retry_resumes_after_cursor_without_starvation() {
    let mut promoted = PromotedRewriteFixture::start_unpromoted("orphan_resume").await;
    // One entry per page and one page per pass: every pass then classifies
    // exactly one key, which is what makes a leading protected run observable.
    promoted.fixture.config.orphan_gc_max_list_pages = 1;
    let store = CountingObjectStore::new(&promoted.fixture.storage);
    store.page_listing_by(1);
    let catalog = PromotionCatalogSeam::new(
        promoted.fixture.catalog.iceberg_catalog(),
        store.read_counter(),
    );
    let (clock, control) = manual_clock();
    let mut supervisor = SupervisedPromotion::start(
        &promoted.fixture,
        Arc::clone(&catalog) as Arc<dyn Catalog>,
        Arc::clone(&store) as Arc<dyn ForgeObjectStore>,
        clock.clone(),
    );
    supervisor.run_one_success().await;
    supervisor.restart_worker();
    supervisor.run_one_success().await;
    let protected = protected_forge_outputs(&promoted.fixture).await;
    assert!(
        !protected.is_empty(),
        "a published rewrite leaves catalog-reachable objects under the Forge data root"
    );
    let leading = protected
        .last()
        .expect("one protected key sorts last")
        .clone();
    let directory = leading
        .rsplit_once('/')
        .expect("a Forge output has a parent directory")
        .0
        .to_owned();
    let orphan = seed_object(
        &promoted.fixture,
        format!(
            "{directory}/{}-00000-{}.parquet",
            Uuid::now_v7(),
            Uuid::now_v7()
        ),
    )
    .await;
    assert!(
        orphan > leading,
        "the seeded orphan sorts behind every protected entry"
    );

    let forge = supervisor.forge();
    supervisor.shutdown().await;
    let cutoff = control
        .advance(ChronoDuration::hours(25))
        .expect("manual clock advance")
        .timestamp_millis();
    let worker = ForgeWorker::new(forge, ForgeWorkerConfig::default(), Uuid::now_v7())
        .expect("fixture Forge worker");
    let task_id = seed_ready_orphan_task(&promoted.fixture, cutoff).await;
    let listings_before = store.list_cursors().len();
    // The pass that first selects the orphan is the pass whose delete is left
    // ambiguous, so the arming happens before any pass runs.
    store.fail_next_deletes(1);

    let checkpoints = Box::pin(traverse_until_ambiguous_delete(
        &promoted.fixture,
        &worker,
        &store,
        task_id,
    ))
    .await;
    assert_resume_never_relists(&store, listings_before, &checkpoints, &leading);
    assert_ambiguity_holds_the_frontier(&promoted.fixture, task_id, &checkpoints, &orphan).await;
    Box::pin(assert_recovered_pass_exhausts_the_prefix(
        &promoted.fixture,
        &worker,
        task_id,
        &orphan,
    ))
    .await;
    for path in &protected {
        assert!(
            object_exists(&promoted.fixture, path).await,
            "orphan collection never touches a catalog-reachable object: {path}"
        );
    }
}

/// Asserts every pass resumed at its predecessor's checkpoint.
///
/// # Panics
///
/// Panics when a cursor repeats, moves backward, or replays an earlier page.
fn assert_resume_never_relists(
    store: &CountingObjectStore,
    listings_before: usize,
    checkpoints: &[String],
    leading: &str,
) {
    assert!(
        !checkpoints.is_empty(),
        "at least one protected entry preceded the orphan"
    );
    assert_eq!(
        checkpoints.last().map(String::as_str),
        Some(leading),
        "the last traversal pass stopped exactly on the final protected entry"
    );
    assert!(
        checkpoints.windows(2).all(|pair| pair[0] < pair[1]),
        "each checkpoint advances strictly: {checkpoints:?}"
    );
    let cursors = store.list_cursors();
    let observed = &cursors[listings_before..];
    assert_eq!(
        observed.len(),
        checkpoints.len().saturating_add(1),
        "every pass listed exactly once: {observed:?}"
    );
    assert_eq!(
        observed[0], None,
        "the first pass starts at the prefix head"
    );
    for (index, checkpoint) in checkpoints.iter().enumerate() {
        assert_eq!(
            observed[index.saturating_add(1)].as_deref(),
            Some(checkpoint.as_str()),
            "a successor resumes at its predecessor's checkpoint and relists nothing"
        );
    }
}

/// Asserts an ambiguous delete moved neither the cursor nor ownership.
///
/// # Panics
///
/// Panics when the cursor advanced, evidence gained candidate ownership, or the
/// candidate object was reported gone.
async fn assert_ambiguity_holds_the_frontier(
    fixture: &PromotionIntegrationFixture,
    task_id: Uuid,
    checkpoints: &[String],
    orphan: &str,
) {
    let (_, evidence) = orphan_task_row(fixture, task_id).await;
    assert_eq!(
        cursor_of(evidence.as_ref()).as_str(),
        checkpoints.last().map_or("", String::as_str),
        "an ambiguous delete leaves the frontier exactly where its predecessor left it"
    );
    let open: Vec<String> = sqlx::query_scalar(
        "SELECT phase FROM vala.forge_operation_state WHERE data_tenant_id=$1 AND family='orphan_gc'",
    )
    .bind(fixture.tenant.as_uuid())
    .fetch_all(fixture.operator_pool.pool())
    .await
    .expect("orphan-GC operation state is readable");
    assert_eq!(
        open,
        vec!["prepared".to_owned()],
        "the prepared batch, not task evidence, still owns the unresolved reclaim of {orphan}"
    );
}

/// Asserts the successor replays the prepared batch and then finishes.
///
/// # Panics
///
/// Panics when the pass fails, the orphan survives, or the task does not settle
/// with its evidence cleared.
async fn assert_recovered_pass_exhausts_the_prefix(
    fixture: &PromotionIntegrationFixture,
    worker: &ForgeWorker,
    task_id: Uuid,
    orphan: &str,
) {
    sqlx::query("UPDATE vala.forge_tasks SET state='ready',attempt_id=NULL,claimed_by=NULL,claim_expires_at=NULL,watermark_snapshot_id=NULL,watermark_timestamp_ms=NULL WHERE task_id=$1")
        .bind(task_id)
        .execute(fixture.operator_pool.pool())
        .await
        .expect("the failed attempt releases its claim");
    fixture.clear_task_backoff().await;
    let claim = worker
        .claim_for_test()
        .await
        .expect("claim transaction runs")
        .expect("the released orphan task is claimable again");
    assert_eq!(claim.task_id, task_id);
    worker
        .execute_orphan_cleanup_claim_for_test(claim, &CancellationToken::new())
        .await
        .expect("the recovered pass settles");
    assert!(
        !object_exists(fixture, orphan).await,
        "the prepared batch owns the recovery of its own ambiguous delete"
    );
    let (state, evidence) = orphan_task_row(fixture, task_id).await;
    assert_eq!(state, "succeeded", "an exhausted prefix ends the task");
    assert!(
        evidence.is_none(),
        "a completed orphan task carries no resume position: {evidence:?}"
    );
}

/// A sibling table's Forge root is refused before any catalog load or IO.
///
/// The plan input is a delete authority. A prefix that is well shaped — same
/// tenant, same warehouse, same current Forge table-version root — but names a
/// different table would still authorise deleting that table's objects, and the
/// dispatch's catalog-derived comparison only catches it after the worker has
/// already loaded metadata. The binding derived from the task row already names
/// the one table this task may touch, and the task's own claim is the only
/// authority it holds, so the refusal belongs before all of that: no catalog
/// load, no listing, no stat, and no delete may exist when it returns.
///
/// # Panics
///
/// Panics when the fixture cannot start, when the cross-table prefix is
/// accepted, or when any effect was reached before the refusal.
#[tokio::test]
async fn cross_table_plan_refuses_before_catalog_or_io() {
    let promoted = PromotedRewriteFixture::start_unpromoted("orphan_cross_table").await;
    let store = CountingObjectStore::new(&promoted.fixture.storage);
    let catalog = PromotionCatalogSeam::new(
        promoted.fixture.catalog.iceberg_catalog(),
        store.read_counter(),
    );
    let (clock, control) = manual_clock();
    let mut supervisor = SupervisedPromotion::start(
        &promoted.fixture,
        Arc::clone(&catalog) as Arc<dyn Catalog>,
        Arc::clone(&store) as Arc<dyn ForgeObjectStore>,
        clock.clone(),
    );
    supervisor.run_one_success().await;
    let forge = supervisor.forge();
    supervisor.shutdown().await;
    let cutoff = control
        .advance(ChronoDuration::hours(25))
        .expect("manual clock advance")
        .timestamp_millis();

    let fixture = &promoted.fixture;
    let owned = forge_root(fixture);
    // Same tenant, same warehouse, same Forge data root: only the table segment
    // differs, which is exactly the prefix a confused or hostile planner emits.
    let sibling = owned.replace(
        &fixture.binding.table_name,
        &format!("{}_sibling", fixture.binding.table_name),
    );
    assert_ne!(sibling, owned, "the decoy names a different table");
    let task_id = seed_ready_orphan_task_at(fixture, cutoff, sibling.clone()).await;

    let worker = ForgeWorker::new(
        Arc::clone(&forge),
        ForgeWorkerConfig::default(),
        Uuid::now_v7(),
    )
    .expect("fixture Forge worker");
    let claim = worker
        .claim_for_test()
        .await
        .expect("claim transaction runs")
        .expect("the ready orphan task is claimable");
    assert_eq!(claim.task_id, task_id, "no other task is claimable");
    let loads_before = catalog.loads();

    let refusal = worker
        .execute_claim(claim, &CancellationToken::new())
        .await
        .expect_err("a sibling table's Forge root is not this task's delete authority");
    assert!(
        matches!(
            &refusal,
            bifrost_oracle::forge::ForgeError::Invariant { detail }
                if detail.contains(&sibling) && detail.contains(&owned)
        ),
        "the refusal names the rejected prefix and this task's own root: {refusal}"
    );

    assert_eq!(
        catalog.loads(),
        loads_before,
        "the refusal precedes every catalog load"
    );
    assert!(
        store.list_cursors().is_empty(),
        "the refusal precedes every orphan listing"
    );
    assert_eq!(store.stats(), 0, "the refusal precedes every stat");
    assert_eq!(store.deletes(), 0, "the refusal precedes every delete");
    assert!(
        orphan_operations(fixture).await.is_empty(),
        "no orphan-GC batch was ever prepared"
    );
}

/// One durable authority whose loss must be independently observable.
///
/// Orphan collection deletes objects nothing else names, so the protected union
/// is the whole safety argument. A source that never changes a verdict on its
/// own is a source whose absence would go unnoticed, which is exactly how a
/// protection root quietly stops protecting. Each variant is therefore seeded
/// alone, over an otherwise-eligible orphan, and then removed again.
#[derive(Debug, Clone, Copy)]
enum ProtectionSource {
    /// A committed-but-unpromoted Scribe reference naming the object.
    HotFileList,
    /// An open Iceberg rewrite whose prepared outputs name the object.
    OpenRewrite,
    /// An open snapshot expiration over the same table.
    OpenExpire,
    /// An open orphan-GC batch over the same table.
    OpenOrphanGc,
    /// A prepared expired-cleanup candidate naming the object.
    PreparedCleanup,
}

impl ProtectionSource {
    /// Names this authority in assertion messages.
    const fn authority(self) -> &'static str {
        match self {
            Self::HotFileList => "a committed-but-unpromoted file_list reference",
            Self::OpenRewrite => "an open Iceberg rewrite's prepared outputs",
            Self::OpenExpire => "an open snapshot expiration",
            Self::OpenOrphanGc => "an open orphan-GC batch",
            Self::PreparedCleanup => "a prepared expired-cleanup candidate",
        }
    }

    /// Seeds exactly this authority over `orphan` and nothing else.
    ///
    /// # Panics
    ///
    /// Panics when the durable seed cannot be written.
    async fn seed(self, fixture: &PromotionIntegrationFixture, orphan: &str) {
        match self {
            Self::HotFileList => seed_hot_file_reference(fixture, orphan).await,
            Self::OpenRewrite => {
                seed_open_operation(fixture, "iceberg_rewrite", |id| {
                    rewrite_detail(fixture, id, orphan)
                })
                .await;
            }
            Self::OpenExpire => {
                seed_open_operation(fixture, "snapshot_expire", |id| expire_detail(fixture, id))
                    .await;
            }
            Self::OpenOrphanGc => {
                seed_open_operation(fixture, "orphan_gc", |id| orphan_gc_detail(fixture, id)).await;
            }
            Self::PreparedCleanup => seed_prepared_cleanup_candidate(fixture, orphan).await,
        }
    }

    /// Removes exactly this authority, restoring the bare fixture.
    ///
    /// # Panics
    ///
    /// Panics when the durable seed cannot be removed.
    async fn remove(self, fixture: &PromotionIntegrationFixture) {
        let statement = match self {
            Self::HotFileList => "DELETE FROM vala.file_list WHERE data_tenant_id=$1",
            Self::OpenRewrite | Self::OpenExpire | Self::OpenOrphanGc => {
                "DELETE FROM vala.forge_operation_state WHERE data_tenant_id=$1"
            }
            Self::PreparedCleanup => {
                "DELETE FROM vala.forge_tasks WHERE data_tenant_id=$1 AND strategy='expired_cleanup'"
            }
        };
        // The operator role may insert into these tables but does not own the
        // right to delete from every one of them, so the fixture teardown uses
        // the database owner rather than widening a production grant.
        let superuser = fixture.database.superuser_pool().expect("superuser pool");
        sqlx::query(statement)
            .bind(fixture.tenant.as_uuid())
            .execute(&superuser)
            .await
            .expect("the seeded authority is removable");
    }
}

/// Builds one prepared rewrite detail whose only output is `path`.
///
/// # Panics
///
/// Panics when the fixed partition boundary or storage path is rejected.
fn rewrite_detail(
    fixture: &PromotionIntegrationFixture,
    operation_id: Uuid,
    path: &str,
) -> serde_json::Value {
    use wyrd_spec::vala::api::{TimeGranularityWire, TimePartitionWire};
    use wyrd_spec::vala::audit_detail::{AuditDetail, ForgeIcebergRewritePhase};

    detail_value(AuditDetail::ForgeIcebergRewrite {
        operation_id,
        phase: ForgeIcebergRewritePhase::Prepared,
        group: table_resource(fixture),
        base_snapshot_id: 1,
        committed_snapshot_id: None,
        partition_spec_id: 0,
        time_partition: TimePartitionWire::new(
            TimeGranularityWire::Day,
            chrono::DateTime::from_timestamp(0, 0).expect("epoch is a valid instant"),
        )
        .expect("the epoch is an exact day boundary"),
        target_file_size_bytes: 1,
        input_paths: Vec::new(),
        output_paths: vec![storage_path(path)],
    })
}

/// Builds one prepared snapshot-expiration detail over this table.
///
/// Expiration carries no output paths, so its protection contribution is the
/// destructive-maintenance gate its openness raises over the whole table.
///
/// # Panics
///
/// Panics when the fixed metadata location is rejected.
fn expire_detail(fixture: &PromotionIntegrationFixture, operation_id: Uuid) -> serde_json::Value {
    use wyrd_spec::vala::audit_detail::{AuditDetail, ForgeSnapshotExpirePhase};

    detail_value(AuditDetail::ForgeSnapshotExpire {
        operation_id,
        phase: ForgeSnapshotExpirePhase::Prepared,
        group: table_resource(fixture),
        base_metadata_location: storage_path(&format!(
            "{}/metadata/v1.metadata.json",
            fixture.binding.object_prefix
        )),
        current_snapshot_id: Some(1),
        retained_ref_heads: vec![1],
        selected_snapshot_ids: Vec::new(),
    })
}

/// Builds one prepared orphan-GC detail over this table.
///
/// # Panics
///
/// Panics when the detail cannot be serialized.
fn orphan_gc_detail(
    fixture: &PromotionIntegrationFixture,
    operation_id: Uuid,
) -> serde_json::Value {
    use wyrd_spec::vala::audit_detail::{AuditDetail, ForgeOrphanGcPhase};

    detail_value(AuditDetail::ForgeOrphanGc {
        operation_id,
        phase: ForgeOrphanGcPhase::Prepared,
        group: table_resource(fixture),
        candidate_paths: Vec::new(),
        deleted_paths: Vec::new(),
        skipped_paths: Vec::new(),
        candidate_class: None,
        age_cutoff_ms: None,
    })
}

/// Serializes one audit detail into the persisted projection column shape.
///
/// # Panics
///
/// Panics when the detail cannot be serialized.
fn detail_value(detail: wyrd_spec::vala::audit_detail::AuditDetail) -> serde_json::Value {
    serde_json::to_value(detail).expect("the prepared detail serializes")
}

/// Validates one object key as an audit storage path.
///
/// # Panics
///
/// Panics when the key is not a representable storage path.
fn storage_path(path: &str) -> wyrd_spec::vala::audit_detail::StoragePath {
    wyrd_spec::vala::audit_detail::StoragePath::new(path.to_owned())
        .expect("the fixture path is a valid storage path")
}

/// Returns the canonical resource identity Forge files operations under.
fn table_resource(fixture: &PromotionIntegrationFixture) -> String {
    format!(
        "bifrost://{}/{}/{}",
        fixture.tenant, fixture.binding.table_ref.namespace, fixture.binding.table_ref.name
    )
}

/// Seeds one open operation row of `family` carrying `detail`.
///
/// # Panics
///
/// Panics when the insert fails.
async fn seed_open_operation(
    fixture: &PromotionIntegrationFixture,
    family: &str,
    detail: impl FnOnce(Uuid) -> serde_json::Value,
) {
    // The projection requires the row's identity and its detail's identity to
    // agree, so the operation id is minted once and used for both.
    let operation_id = Uuid::now_v7();
    let detail = detail(operation_id);
    sqlx::query(
        "INSERT INTO vala.forge_operation_state \
         (data_tenant_id,resource,family,operation_id,phase,prepared_detail,current_detail,\
          prepared_at,updated_at) \
         VALUES ($1,$2,$3,$4,'prepared',$5,$5,statement_timestamp(),statement_timestamp())",
    )
    .bind(fixture.tenant.as_uuid())
    .bind(table_resource(fixture))
    .bind(family)
    .bind(operation_id)
    .bind(&detail)
    .execute(fixture.operator_pool.pool())
    .await
    .expect("the open operation row seeds");
}

/// Seeds one non-terminal `file_list` row naming `path`.
///
/// This stands for a reference, not for a file: nothing reads its size, row
/// count, or LSN range. Scribe has no API for publishing a reference to an
/// object it did not itself write, so a seal cannot produce this shape.
///
/// # Panics
///
/// Panics when the insert fails.
async fn seed_hot_file_reference(fixture: &PromotionIntegrationFixture, path: &str) {
    let start = super::support::fixture_day()
        .and_hms_opt(0, 0, 0)
        .expect("midnight is a valid time")
        .and_utc();
    sqlx::query(
        "INSERT INTO vala.file_list \
         (id,data_tenant_id,namespace,table_name,file_path,file_size,row_count,min_event_time,\
          max_event_time,partition_granularity,partition_start,node_id,writer_epoch,wal_lsn_min,\
          wal_lsn_max,promotion_record) \
         VALUES ($1,$2,$3,$4,$5,1,1,$6,$7,'day',$8,$9,1,1,1,'{\"fixture\":\"orphan-sources\"}'::jsonb)",
    )
    .bind(Uuid::now_v7())
    .bind(fixture.tenant.as_uuid())
    .bind(&fixture.binding.logical_namespace)
    .bind(&fixture.binding.table_name)
    .bind(path)
    .bind(start + ChronoDuration::hours(12))
    .bind(start + ChronoDuration::hours(12) + ChronoDuration::seconds(1))
    .bind(start)
    .bind(Uuid::now_v7())
    .execute(fixture.operator_pool.pool())
    .await
    .expect("the hot reference seeds");
}

/// Seeds one prepared expired-cleanup task whose unresolved candidate is `path`.
///
/// # Panics
///
/// Panics when the insert fails.
async fn seed_prepared_cleanup_candidate(fixture: &PromotionIntegrationFixture, path: &str) {
    let candidate = serde_json::json!({
        "category": "data",
        "catalog": "wyrd-redux",
        "namespace": fixture.binding.table_ref.namespace.as_str(),
        "table": fixture.binding.table_ref.name,
        "path": path,
    });
    let evidence = serde_json::json!({
        "version": 2,
        "committed_snapshot_id": 1,
        "committed_metadata_location": "s3://fixture/metadata/v1.metadata.json",
        "committed_metadata_digest": "0".repeat(64),
        "cleanup_candidates": [candidate],
        "deleted_candidate_count": 0,
        "prepared_candidate_index": 0,
    });
    sqlx::query(
        "INSERT INTO vala.forge_tasks (task_id,data_tenant_id,catalog_name,namespace_name,table_name,strategy,base_snapshot_id,plan,plan_hash,estimated_files,estimated_bytes,state,ready_at,attempt_id,claimed_by,claim_expires_at,watermark_snapshot_id,watermark_timestamp_ms,evidence) \
         VALUES ($1,$2,'wyrd-redux',$3,$4,'expired_cleanup',$5,$6,decode(repeat('72',32),'hex'),1,1,'prepared',now(),$7,$7,now()+interval '10 minutes',1,0,$8)",
    )
    .bind(Uuid::now_v7())
    .bind(fixture.tenant.as_uuid())
    .bind(fixture.binding.table_ref.namespace.as_str())
    .bind(&fixture.binding.table_ref.name)
    .bind(1_i64)
    .bind(serde_json::json!({
        "version": 1,
        "inputs": [],
        "parameters": {
            "version": 1,
            "kind": "expired_cleanup",
            "source_task_id": Uuid::now_v7(),
            "committed_snapshot_id": 1,
            "committed_metadata_location": "s3://fixture/metadata/v1.metadata.json",
            "committed_metadata_digest": "0".repeat(64),
            "cleanup_candidates": [candidate],
        },
    }))
    .bind(Uuid::now_v7())
    .bind(&evidence)
    .execute(fixture.operator_pool.pool())
    .await
    .expect("the prepared cleanup task seeds");
}

/// Every durable protection authority fails closed on its own.
///
/// The pure-policy matrix proves each composed root is load-bearing, but it
/// composes those roots by hand. This proves the other half: that each real
/// durable source production reads actually reaches the union, one at a time,
/// through the production loader and the production predicate. A source that is
/// silently no longer read would leave its object eligible here even though the
/// policy test still passes.
///
/// Lease and fence loss are the two authorities that are not rows in the union
/// at all — they are the gate the worker holds over the table — so they are
/// proven through the real claim workflow rather than through the loader.
///
/// # Panics
///
/// Panics when the fixture cannot start, when a seeded authority does not
/// protect the orphan, when removing it does not restore eligibility, or when a
/// refused fence still deletes.
#[tokio::test]
async fn orphan_protection_sources_fail_closed_independently() {
    let batch = one_eligible_orphan("orphan_sources").await;
    let fixture = &batch.promoted.fixture;
    let orphan = batch.orphan.clone();

    for source in [
        ProtectionSource::HotFileList,
        ProtectionSource::OpenRewrite,
        ProtectionSource::OpenExpire,
        ProtectionSource::OpenOrphanGc,
        ProtectionSource::PreparedCleanup,
    ] {
        let authority = source.authority();
        assert_eligibility(
            &batch.forge,
            fixture,
            std::slice::from_ref(&orphan),
            "Eligible",
            &format!("nothing protects the orphan before {authority} is seeded"),
        )
        .await;
        source.seed(fixture, &orphan).await;
        assert_eligibility(
            &batch.forge,
            fixture,
            std::slice::from_ref(&orphan),
            "Protected",
            &format!("{authority} alone protects the orphan"),
        )
        .await;
        source.remove(fixture).await;
        assert_eligibility(
            &batch.forge,
            fixture,
            std::slice::from_ref(&orphan),
            "Eligible",
            &format!("removing {authority} removes the only thing protecting the orphan"),
        )
        .await;
    }

    assert_claim_loss_refuses_deletion(&batch).await;
}

/// Proves a claim lapsed mid-batch refuses the deletion it would have made.
///
/// The orphan-cleanup task's claim is the table's only exclusive authority. It
/// lapses while the first candidate is being stat'ed, and the per-candidate
/// fence recheck sits between that stat and the delete, so the refusal lands
/// with the object still intact.
///
/// # Panics
///
/// Panics when the refusal is not raised, or when the orphan is deleted.
async fn assert_claim_loss_refuses_deletion(batch: &OrphanBatch) {
    let fixture = &batch.promoted.fixture;
    fixture.clear_task_backoff().await;
    let worker = ForgeWorker::new(
        Arc::clone(&batch.forge),
        ForgeWorkerConfig::default(),
        Uuid::now_v7(),
    )
    .expect("fixture Forge worker");
    let claim = worker
        .claim_for_test()
        .await
        .expect("claim transaction runs")
        .expect("the ready orphan task is claimable");
    batch.store.pause_stat_at(1);
    let stop = CancellationToken::new();
    let (result, ()) = tokio::join!(
        worker.execute_orphan_cleanup_claim_for_test(claim, &stop),
        async {
            batch.store.stat_paused().await;
            fixture.expire_claims().await;
            batch.store.release_stat();
        }
    );
    // The batch was already prepared when the claim lapsed, so the attempt ends
    // in the retained shape an unresolved preparation always takes: its work is
    // left for the successor that reclaims the lapsed claim. Nothing else about
    // the pass changed between the paused stat and the release, so the lapse is
    // the only thing that could have stopped it.
    let refusal = result.expect_err("a lapsed claim cannot complete a deletion");
    assert!(
        matches!(refusal, bifrost_oracle::forge::ForgeError::ShutdownRetained),
        "a claim lost mid-batch retains the attempt rather than settling it: {refusal}"
    );
    assert_eq!(batch.store.deletes(), 0, "a lapsed claim deletes nothing");
    assert!(
        object_exists(fixture, &batch.orphan).await,
        "the orphan survives the refused authority"
    );
}

/// One promoted table carrying exactly one aged, eligible rowless orphan.
struct OrphanBatch {
    /// Live Scribe/Forge fixture over one repository-managed database.
    promoted: PromotedRewriteFixture,
    /// Delete-counting, pausable object store every effect goes through.
    store: Arc<CountingObjectStore>,
    /// Forge graph retained after the supervisor shut down.
    forge: Arc<bifrost_oracle::forge::Forge>,
    /// Durable identity of the ready orphan-cleanup task.
    task_id: Uuid,
    /// Object key of the single eligible orphan.
    orphan: String,
}

/// Promotes one table, seeds one aged orphan, and enqueues its cleanup task.
///
/// # Panics
///
/// Panics when the fixture cannot start or the clock cannot advance.
async fn one_eligible_orphan(name: &str) -> OrphanBatch {
    let promoted = PromotedRewriteFixture::start_unpromoted(name).await;
    let store = CountingObjectStore::new(&promoted.fixture.storage);
    let catalog = PromotionCatalogSeam::new(
        promoted.fixture.catalog.iceberg_catalog(),
        store.read_counter(),
    );
    let (clock, control) = manual_clock();
    let mut supervisor = SupervisedPromotion::start(
        &promoted.fixture,
        Arc::clone(&catalog) as Arc<dyn Catalog>,
        Arc::clone(&store) as Arc<dyn ForgeObjectStore>,
        clock.clone(),
    );
    supervisor.run_one_success().await;
    let orphan = seed_object(
        &promoted.fixture,
        format!(
            "{}/1/{}-00000-{}.parquet",
            forge_root(&promoted.fixture),
            Uuid::now_v7(),
            Uuid::now_v7()
        ),
    )
    .await;
    let forge = supervisor.forge();
    supervisor.shutdown().await;
    let cutoff = control
        .advance(ChronoDuration::hours(25))
        .expect("manual clock advance")
        .timestamp_millis();
    let task_id = seed_ready_orphan_task(&promoted.fixture, cutoff).await;
    OrphanBatch {
        promoted,
        store,
        forge,
        task_id,
        orphan,
    }
}

/// Reads the durable identity and phase of every orphan-GC operation row.
///
/// # Panics
///
/// Panics when the diagnostic read fails.
pub(super) async fn orphan_operations(
    fixture: &PromotionIntegrationFixture,
) -> Vec<(Uuid, String)> {
    sqlx::query_as(
        "SELECT operation_id,phase FROM vala.forge_operation_state WHERE data_tenant_id=$1 AND family='orphan_gc' ORDER BY prepared_at,operation_id",
    )
    .bind(fixture.tenant.as_uuid())
    .fetch_all(fixture.operator_pool.pool())
    .await
    .expect("orphan-GC operation state is readable")
}

/// Asserts the delete gate holds no Postgres transaction or advisory lock.
///
/// The preparation must commit and close before the first object call, because
/// an object store call is unbounded and a transaction held across it would
/// pin a connection and block every competing authority for its duration.
///
/// The advisory probe is scoped to this batch's own operation key because
/// `pg_locks` reports the whole cluster and other tests share this Postgres.
///
/// # Panics
///
/// Panics when this operation's advisory lock is held or the prepared row is
/// still locked by an open transaction.
async fn assert_delete_gate_is_sql_free(batch: &OrphanBatch) -> Uuid {
    let fixture = &batch.promoted.fixture;
    let operations = orphan_operations(fixture).await;
    let [(operation_id, phase)] = operations.as_slice() else {
        panic!("exactly one prepared orphan-GC batch exists: {operations:?}");
    };
    assert_eq!(phase, "prepared", "the batch is durable before its delete");
    let resource: String =
        sqlx::query_scalar("SELECT resource FROM vala.forge_operation_state WHERE operation_id=$1")
            .bind(operation_id)
            .fetch_one(fixture.operator_pool.pool())
            .await
            .expect("the prepared batch names its own resource");
    // pg_locks is cluster-wide, so an unfiltered advisory count also observes
    // every other test sharing this Postgres. Reconstruct exactly the key
    // `ForgeOperations::acquire_operation_lock` hashes and match only that
    // lock, split across the two halves pg_locks exposes.
    let advisory: i64 = sqlx::query_scalar(
        "WITH lock_key AS ( \
             SELECT hashtextextended( \
                 jsonb_build_array($1::uuid::text, $2::text, 'orphan_gc', $3::uuid::text)::text, \
                 0 \
             ) AS key \
         ) \
         SELECT count(*) FROM pg_locks, lock_key \
          WHERE locktype = 'advisory' \
            AND objsubid = 1 \
            AND classid = ((lock_key.key >> 32) & 4294967295)::oid \
            AND objid = (lock_key.key & 4294967295)::oid",
    )
    .bind(fixture.tenant.as_uuid())
    .bind(&resource)
    .bind(operation_id)
    .fetch_one(fixture.operator_pool.pool())
    .await
    .expect("advisory locks are readable");
    assert_eq!(advisory, 0, "no advisory lock spans the object delete");
    let mut probe = fixture
        .operator_pool
        .pool()
        .begin()
        .await
        .expect("independent transaction");
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        sqlx::query(
            "SELECT 1 FROM vala.forge_operation_state WHERE operation_id=$1 FOR UPDATE NOWAIT",
        )
        .bind(operation_id)
        .fetch_one(&mut *probe),
    )
    .await
    .expect("the independent lock is not blocked")
    .expect("the preparation transaction released the prepared row");
    probe.rollback().await.expect("release the probe lock");
    *operation_id
}

/// Asserts a post-preparation exit retained the attempt exactly as it stood.
///
/// # Panics
///
/// Panics when the task left `Running`, its attempt or cursor moved, its
/// failure budget was consumed, or a terminal task audit was appended.
async fn assert_attempt_is_retained(
    fixture: &PromotionIntegrationFixture,
    task_id: Uuid,
    attempt: Uuid,
) {
    let (state, evidence, attempts, current): (
        String,
        Option<serde_json::Value>,
        i32,
        Option<Uuid>,
    ) = sqlx::query_as(
        "SELECT state,evidence,attempt_count,attempt_id FROM vala.forge_tasks WHERE task_id=$1",
    )
    .bind(task_id)
    .fetch_one(fixture.operator_pool.pool())
    .await
    .expect("the orphan task is readable");
    assert_eq!(state, "running", "the prepared attempt is left standing");
    assert_eq!(
        current,
        Some(attempt),
        "the attempt generation is untouched"
    );
    assert_eq!(attempts, 0, "a retained exit consumes no failure budget");
    assert!(
        evidence.is_none(),
        "an unresolved batch writes no cursor: {evidence:?}"
    );
}

/// A prepared batch owns its own recovery across takeover and replay.
///
/// The delete gate is the dangerous point of this protocol: the batch is
/// durable, the object call is unbounded, and the attempt may die at any
/// instant. This proves the three properties that make that survivable. No
/// Postgres transaction or advisory lock spans the delete, so a stuck object
/// store cannot pin a connection or block a competing authority. A
/// post-preparation exit leaves the attempt exactly as it stood — same
/// generation, same empty cursor, no consumed budget, no terminal audit — so
/// nothing observes a settlement that did not happen. And the successor that
/// reclaims the lapsed lease replays the same batch identity rather than
/// listing a fresh one, so an object already deleted by the dead attempt is
/// recovered as deleted instead of being re-selected or lost.
///
/// # Panics
///
/// Panics when the fixture cannot start or any state, audit, or identity
/// assertion fails.
#[tokio::test]
async fn prepared_batch_takeover_is_replay_safe_and_sql_free_during_delete() {
    let batch = one_eligible_orphan("orphan_takeover").await;
    let fixture = &batch.promoted.fixture;
    let owner = ForgeWorker::new(
        Arc::clone(&batch.forge),
        ForgeWorkerConfig::default(),
        Uuid::now_v7(),
    )
    .expect("first fixture Forge worker");
    let claim = owner
        .claim_for_test()
        .await
        .expect("claim transaction runs")
        .expect("the ready orphan task is claimable");
    assert_eq!(claim.task_id, batch.task_id);
    let attempt = claim.attempt_id.expect("a claim carries its attempt");

    batch.store.pause_delete_at(1);
    let stop = CancellationToken::new();
    let mut prepared = Uuid::nil();
    let (result, ()) = tokio::join!(
        owner.execute_orphan_cleanup_claim_for_test(claim, &stop),
        async {
            batch.store.delete_paused().await;
            prepared = assert_delete_gate_is_sql_free(&batch).await;
            // The owner dies after its delete is submitted but before it can
            // resolve the batch: the worst survivable moment in the protocol.
            stop.cancel();
            batch.store.release_delete();
        }
    );
    let retained = result.expect_err("a post-preparation exit does not settle the attempt");
    assert!(
        matches!(
            retained,
            bifrost_oracle::forge::ForgeError::ShutdownRetained
        ),
        "a prepared batch retains its attempt for reclaim: {retained}"
    );
    assert_attempt_is_retained(fixture, batch.task_id, attempt).await;
    let unresolved = orphan_operations(fixture).await;
    assert!(
        matches!(unresolved.as_slice(), [(_, phase)] if phase == "prepared"),
        "an unresolved batch holds exactly one prepared operation: {unresolved:?}"
    );

    Box::pin(assert_takeover_replays_the_same_batch(
        &batch, prepared, attempt,
    ))
    .await;
}

/// Asserts the successor reclaims the task and replays the same batch.
///
/// # Panics
///
/// Panics when reclaim does not move the task, the replay creates a second
/// batch identity, the recovery is not audited exactly once, or the task does
/// not settle with its prefix exhausted.
async fn assert_takeover_replays_the_same_batch(
    batch: &OrphanBatch,
    prepared: Uuid,
    attempt: Uuid,
) {
    let fixture = &batch.promoted.fixture;
    fixture.expire_claims().await;
    let reclaimed = vala_sql::queries::forge_tasks::ForgeTasks::new(fixture.operator_pool.clone())
        .reclaim_expired_attempts(8)
        .await
        .expect("expired claims reclaim");
    assert_eq!(
        reclaimed.len(),
        1,
        "the lapsed claim returns exactly this task"
    );
    fixture.clear_task_backoff().await;

    let taker = ForgeWorker::new(
        Arc::clone(&batch.forge),
        ForgeWorkerConfig::default(),
        Uuid::now_v7(),
    )
    .expect("takeover fixture Forge worker");
    let claim = taker
        .claim_for_test()
        .await
        .expect("claim transaction runs")
        .expect("the reclaimed orphan task is claimable");
    assert_eq!(
        claim.task_id, batch.task_id,
        "takeover resumes the same task"
    );
    assert_ne!(
        claim.attempt_id,
        Some(attempt),
        "takeover runs under its own attempt generation"
    );
    taker
        .execute_orphan_cleanup_claim_for_test(claim, &CancellationToken::new())
        .await
        .expect("the takeover settles the prepared batch");

    let operations = orphan_operations(fixture).await;
    let [(identity, phase)] = operations.as_slice() else {
        panic!("recovery replays one batch instead of listing another: {operations:?}");
    };
    assert_eq!(
        *identity, prepared,
        "the batch identity is stable across takeover"
    );
    assert_ne!(
        phase, "prepared",
        "the replayed batch reaches a terminal phase"
    );
    assert!(
        !object_exists(fixture, &batch.orphan).await,
        "the reclaimed orphan is gone once its batch resolves"
    );
    let (state, evidence) = orphan_task_row(fixture, batch.task_id).await;
    assert_eq!(state, "succeeded", "the exhausted prefix ends the task");
    assert!(
        evidence.is_none(),
        "a completed orphan task carries no resume position: {evidence:?}"
    );
}

/// Proves a hung orphan delete surrenders the table's exclusive authority at
/// the lease bound and retains its prepared batch for replay.
///
/// The delete is suspended inside the object store and never released, the
/// shape of a hung store request. The worker's Forge runs a short lease TTL, so
/// the bound arrives quickly: the batch stays one prepared operation under the
/// standing attempt, and the maintenance-authority row is free for an Oracle
/// cut again instead of being held for as long as the store hangs.
///
/// # Panics
///
/// Panics when the batch does not return within the scenario bound, settles,
/// leaves anything but one prepared operation, or leaves the authority row
/// locked.
#[tokio::test]
async fn hung_orphan_delete_surrenders_table_authority_at_the_lease_bound() {
    let mut batch = one_eligible_orphan("orphan_hung_delete").await;
    let lease_ttl = std::time::Duration::from_secs(6);
    batch.promoted.fixture.config = bifrost_oracle::forge::ForgeConfig {
        lease_ttl,
        iceberg_total_retry_timeout: std::time::Duration::from_secs(2),
        catalog_request_timeout: std::time::Duration::from_secs(2),
        uncertainty_margin: std::time::Duration::from_secs(1),
        ..batch.promoted.fixture.config.clone()
    };
    let fixture = &batch.promoted.fixture;
    let forge = fixture.build_forge_for_test(
        fixture.catalog.iceberg_catalog(),
        Arc::clone(&batch.store) as Arc<dyn ForgeObjectStore>,
        batch.forge.clock_for_test(),
        bifrost_oracle::forge::ForgeWorkerCompletionObserver::new(),
        bifrost_oracle::forge::ForgeSchedulerTrigger::with_owner_for_test(Uuid::now_v7()),
    );
    let owner = ForgeWorker::new(forge, ForgeWorkerConfig::default(), Uuid::now_v7())
        .expect("short-lease Forge worker");
    let claim = owner
        .claim_for_test()
        .await
        .expect("claim transaction runs")
        .expect("the ready orphan task is claimable");
    let attempt = claim.attempt_id.expect("a claim carries its attempt");

    batch.store.pause_delete_at(1);
    let retained = tokio::time::timeout(
        lease_ttl * 4,
        owner.execute_orphan_cleanup_claim_for_test(claim, &CancellationToken::new()),
    )
    .await
    .expect("a hung delete does not hold the batch past the lease bound")
    .expect_err("a batch cut off at the bound does not settle the attempt");
    assert!(
        matches!(
            retained,
            bifrost_oracle::forge::ForgeError::ShutdownRetained
        ),
        "a prepared batch cut off at the bound retains its attempt for reclaim: {retained}"
    );
    assert_attempt_is_retained(fixture, batch.task_id, attempt).await;
    let unresolved = orphan_operations(fixture).await;
    assert!(
        matches!(unresolved.as_slice(), [(_, phase)] if phase == "prepared"),
        "the bounded batch stays one prepared operation: {unresolved:?}"
    );

    let identity = fixture.table_identity().await;
    let mut probe = fixture
        .operator_pool
        .pool()
        .begin()
        .await
        .expect("independent transaction");
    sqlx::query("SELECT 1 FROM vala.bifrost_table_maintenance_authority WHERE data_tenant_id=$1 AND catalog_name=$2 AND namespace_name=$3 AND table_name=$4 FOR SHARE NOWAIT")
        .bind(identity.tenant.as_uuid())
        .bind(&identity.catalog_name)
        .bind(&identity.namespace_name)
        .bind(&identity.table_name)
        .fetch_one(&mut *probe)
        .await
        .expect("the surrendered authority admits an Oracle cut's share lock");
    probe.rollback().await.expect("end the probe transaction");
    batch.store.release_delete();
}

/// Proves S9 (OC-1–OC-5) end to end against real PostgreSQL and Forge:
/// - Canonical bulk crash residue survives before the 24-hour bulk grace floor
///   even when `orphan_gc_ttl` is lowered to 1 second;
/// - After the 24-hour grace floor on normal Forge scheduling, Forge reclaims
///   the unreferenced canonical bulk file while preserving malformed lookalikes
///   (OC-4, OC-5);
/// - Holding `ExclusiveTableAuthority` (`FOR NO KEY UPDATE`) serializes against
///   `publish_snapshot` (`FOR SHARE`), and a bulk deadline that expires while
///   waiting on the lock is rejected by fresh post-wait `statement_timestamp()`
///   with `PublishSnapshotOutcome::Expired` (OC-3).
#[tokio::test]
async fn s9_bulk_orphan_cleanup_grace_floor_and_sql_publication_deadline_fence() {
    use std::time::Duration;
    use vala_sql::queries::olap_catalog::{
        PublishSnapshotOutcome, PublishSnapshotParams, bulk_admission_window, publish_snapshot,
    };
    use vala_sql::queries::oracle_reader_authority::BifrostTableMaintenanceAuthority;

    let mut fixture = PromotionIntegrationFixture::start("s9_bulk_orphan_gc").await;
    let prefix = fixture.binding.object_prefix.clone();
    let op_id = Uuid::now_v7();
    let file_id = Uuid::now_v7();
    let canonical_bulk = seed_object(
        &fixture,
        format!(
            "{prefix}/data/bulk/1/{op_id}/partition_granularity=hour/partition_start=2026-01-01T00Z/00000-{file_id}.vortex"
        ),
    )
    .await;
    let malformed_bulk = seed_object(
        &fixture,
        format!("{prefix}/data/bulk/1/not-a-uuid/00000-malformed.vortex"),
    )
    .await;

    // Controlled fixture clock starting at the object's creation time.
    let (clock, control) = manual_clock();
    let young_bulk_mtime = std::time::SystemTime::now() - Duration::from_hours(12);
    set_object_mtime(&fixture, &canonical_bulk, young_bulk_mtime);
    let aged_bulk_mtime = std::time::SystemTime::now() - Duration::from_hours(25);
    set_object_mtime(&fixture, &malformed_bulk, aged_bulk_mtime);

    // 1. Lower `orphan_gc_ttl` to 1s and advance only 12h: OC-1 24h floor must
    //    protect canonical bulk crash residue under PostgreSQL wall clock.
    control
        .advance(ChronoDuration::hours(12))
        .expect("advance 12h");
    fixture.config.orphan_gc_ttl = Duration::from_secs(1);
    let object_store = CountingObjectStore::new(&fixture.storage);
    let sup_enabled = SupervisedPromotion::start(
        &fixture,
        fixture.catalog.iceberg_catalog(),
        Arc::clone(&object_store) as Arc<dyn ForgeObjectStore>,
        clock.clone(),
    );
    let forge_enabled = sup_enabled.forge();
    sup_enabled.shutdown().await;
    forge_enabled
        .run_orphan_gc_for_test(&fixture.binding)
        .await
        .expect("12h orphan GC pass runs");
    assert!(
        object_exists(&fixture, &canonical_bulk).await,
        "young canonical bulk crash residue inside 24h grace floor must survive even when orphan_gc_ttl=1s"
    );
    assert!(
        object_exists(&fixture, &malformed_bulk).await,
        "malformed bulk path must survive"
    );

    // 2. Age canonical bulk object past 24h (to +25h+1s): canonical bulk orphan
    //    is reclaimed on normal Forge scheduling while malformed lookalike survives.
    set_object_mtime(&fixture, &canonical_bulk, aged_bulk_mtime);
    control
        .advance(ChronoDuration::hours(13) + ChronoDuration::seconds(1))
        .expect("advance 13h+1s");
    forge_enabled
        .run_orphan_gc_for_test(&fixture.binding)
        .await
        .expect("25h bulk orphan GC pass runs");
    assert!(
        !object_exists(&fixture, &canonical_bulk).await,
        "aged unreferenced canonical bulk crash residue must be reclaimed after 24h grace"
    );
    assert!(
        object_exists(&fixture, &malformed_bulk).await,
        "malformed bulk lookalike must never be deleted (OC-4)"
    );

    // 4. OC-3 SQL serialization & post-lock-wait expiry check against real PostgreSQL.
    let table = fixture
        .catalog
        .iceberg_catalog()
        .load_table(&fixture.binding.table_ident())
        .await
        .expect("load table");
    let table_uuid = table.metadata().uuid().to_string();
    let expected_location = table
        .metadata_location_result()
        .expect("metadata location")
        .to_owned();
    let published_location = format!(
        "{}/99999-s9-test.metadata.json",
        expected_location.rsplit_once('/').expect("metadata dir").0
    );

    // Derive a short 150ms publication deadline in PostgreSQL.
    let mut admit_conn = fixture
        .vala
        .tenant_conn(fixture.tenant)
        .await
        .expect("admit conn");
    let (_admitted_at, short_deadline) =
        bulk_admission_window(&mut admit_conn, Duration::from_millis(150))
            .await
            .expect("bulk_admission_window");
    admit_conn.commit().await.expect("commit admit");

    // Hold exclusive maintenance authority (`FOR NO KEY UPDATE`) across the deadline.
    let mut maint_conn = fixture
        .vala
        .tenant_conn(fixture.tenant)
        .await
        .expect("maint conn");
    let identity = fixture.table_identity().await;
    let exclusive = BifrostTableMaintenanceAuthority::new(&mut maint_conn)
        .exclusive(identity)
        .await
        .expect("exclusive table maintenance lock");

    let pg = fixture.vala.clone();
    let tenant = fixture.tenant;
    let ns = fixture.binding.logical_namespace.clone();
    let tbl = fixture.binding.table_name.clone();
    let uuid_clone = table_uuid.clone();
    let exp_clone = expected_location.clone();
    let pub_clone = published_location.clone();
    let pub_task = tokio::spawn(async move {
        let mut conn = pg.tenant_conn(tenant).await.expect("pub conn");
        let outcome = publish_snapshot(
            &mut conn,
            PublishSnapshotParams {
                namespace_name: &ns,
                table_name: &tbl,
                table_uuid: &uuid_clone,
                table_version: 1,
                expected_location: &exp_clone,
                published_location: &pub_clone,
                publication_deadline: Some(short_deadline),
            },
        )
        .await
        .expect("publish_snapshot executes");
        conn.commit().await.expect("pub commit");
        outcome
    });

    // Wait past the 150ms deadline while holding the exclusive maintenance lock.
    tokio::time::sleep(Duration::from_millis(250)).await;
    drop(exclusive);
    maint_conn.commit().await.expect("release maint lock");

    let outcome = pub_task.await.expect("pub task joins");
    assert_eq!(
        outcome,
        PublishSnapshotOutcome::Expired,
        "publication delayed past its deadline by maintenance lock must be rejected using fresh post-wait statement_timestamp()"
    );

    // Confirm an unexpired deadline with a stale expected_location still returns Conflict.
    let mut conn = fixture
        .vala
        .tenant_conn(fixture.tenant)
        .await
        .expect("conflict conn");
    let (_, valid_deadline) = bulk_admission_window(&mut conn, Duration::from_secs(60))
        .await
        .expect("valid deadline");
    let stale_loc = format!(
        "{}/00000-stale.metadata.json",
        expected_location.rsplit_once('/').expect("dir").0
    );
    let conflict = publish_snapshot(
        &mut conn,
        PublishSnapshotParams {
            namespace_name: &fixture.binding.logical_namespace,
            table_name: &fixture.binding.table_name,
            table_uuid: &table_uuid,
            table_version: 1,
            expected_location: &stale_loc,
            published_location: &published_location,
            publication_deadline: Some(valid_deadline),
        },
    )
    .await
    .expect("conflict check executes");
    conn.rollback().await.expect("rollback");
    assert_eq!(conflict, PublishSnapshotOutcome::Conflict);
}

/// Returns this fixture table's BulkIngest data root (`{table_prefix}/data/bulk`).
fn bulk_root(fixture: &PromotionIntegrationFixture) -> String {
    format!("{}/data/bulk", fixture.binding.object_prefix)
}

/// Sets the filesystem modification time of `key` in `fixture`'s local warehouse.
///
/// # Panics
///
/// Panics when the warehouse backend is not local or the file metadata update fails.
fn set_object_mtime(
    fixture: &PromotionIntegrationFixture,
    key: &str,
    mtime: std::time::SystemTime,
) {
    let wyrd_storage::BackendConfig::Local { root } = fixture.storage.backend() else {
        panic!("orphan cleanup test fixture expects local filesystem storage");
    };
    let path = root.join(key);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap_or_else(|error| panic!("open object {}: {error}", path.display()));
    file.set_modified(mtime)
        .unwrap_or_else(|error| panic!("set mtime on {}: {error}", path.display()));
}

/// Proves automatic bulk orphan cleanup stays disabled under default
/// [`ForgeConfig`] (leaving an aged unreferenced canonical bulk object intact
/// while still reclaiming an eligible ordinary Forge orphan) and, when
/// explicitly opted in via `enable_bulk_orphan_gc: true`, reclaims the aged
/// unreferenced canonical bulk object and ordinary Forge orphan while
/// preserving a young bulk object and a referenced bulk object.
///
/// # Panics
///
/// Panics when default configuration deletes an aged unreferenced canonical
/// bulk object or fails to reclaim an ordinary Forge orphan, or when explicit
/// opt-in fails to reclaim the aged unreferenced bulk or ordinary Forge orphan
/// or deletes the young or referenced bulk object.
#[tokio::test]
async fn r4_bulk_cleanup_runs_on_normal_forge_schedule() {
    use iceberg::spec::{DataContentType, DataFileBuilder, DataFileFormat, Struct};
    use iceberg::transaction::{ApplyTransactionAction as _, Transaction};
    use vala_sql::queries::olap_catalog::{
        PublishSnapshotOutcome, PublishSnapshotParams, bulk_admission_window, publish_snapshot,
    };

    for (name, opt_in_enable) in [
        ("r4_bulk_default_disabled", false),
        ("r4_bulk_opt_in_enabled", true),
    ] {
        let mut promoted = PromotedRewriteFixture::start_unpromoted(name).await;
        // Leave `enable_bulk_orphan_gc` untouched from `ForgeConfig::default()`
        // on the default case so changing the production default to `true`
        // fails this test; explicitly opt in only on the enabled control.
        let mut config = bifrost_oracle::forge::ForgeConfig {
            snapshot_retention: std::time::Duration::ZERO,
            ..bifrost_oracle::forge::ForgeConfig::default()
        };
        if opt_in_enable {
            config.enable_bulk_orphan_gc = true;
        }
        promoted.fixture.config = config;
        let enable_bulk_orphan_gc = opt_in_enable;
        let store = CountingObjectStore::new(&promoted.fixture.storage);
        let catalog = PromotionCatalogSeam::new(
            promoted.fixture.catalog.iceberg_catalog(),
            store.read_counter(),
        );
        let (clock, control) = manual_clock();
        let mut supervisor = SupervisedPromotion::start(
            &promoted.fixture,
            Arc::clone(&catalog) as Arc<dyn Catalog>,
            Arc::clone(&store) as Arc<dyn ForgeObjectStore>,
            clock,
        );
        // Promote Scribe hot objects and complete initial compaction so the table owes no compaction.
        supervisor.run_one_success().await;
        supervisor.restart_worker();
        supervisor.run_one_success().await;

        let now_sys = std::time::SystemTime::now();
        let old_mtime = now_sys - std::time::Duration::from_hours(26);
        let young_mtime = now_sys - std::time::Duration::from_hours(1);

        let aged_bulk = seed_object(
            &promoted.fixture,
            format!(
                "{}/1/{}/partition_granularity=hour/partition_start=2026-01-01T00Z/00000-{}.vortex",
                bulk_root(&promoted.fixture),
                Uuid::now_v7(),
                Uuid::now_v7()
            ),
        )
        .await;
        let young_bulk = seed_object(
            &promoted.fixture,
            format!(
                "{}/1/{}/partition_granularity=hour/partition_start=2026-01-01T00Z/00001-{}.vortex",
                bulk_root(&promoted.fixture),
                Uuid::now_v7(),
                Uuid::now_v7()
            ),
        )
        .await;
        let referenced_bulk = seed_object(
            &promoted.fixture,
            format!(
                "{}/1/{}/partition_granularity=hour/partition_start=2026-01-01T00Z/00002-{}.vortex",
                bulk_root(&promoted.fixture),
                Uuid::now_v7(),
                Uuid::now_v7()
            ),
        )
        .await;
        let aged_forge = seed_object(
            &promoted.fixture,
            format!(
                "{}/1/{}-00000-{}.parquet",
                forge_root(&promoted.fixture),
                Uuid::now_v7(),
                Uuid::now_v7()
            ),
        )
        .await;

        // Commit a real Iceberg snapshot referencing `referenced_bulk` so it is protected.
        let referenced_bulk_uri = format!(
            "{}/{}",
            bifrost_oracle::catalog::warehouse_uri(promoted.fixture.storage.backend())
                .trim_end_matches('/'),
            referenced_bulk
        );
        let table_before = promoted
            .fixture
            .catalog
            .iceberg_catalog()
            .load_table(&promoted.fixture.binding.table_ident())
            .await
            .expect("load table before committing referenced bulk file");
        let current_loc = table_before
            .metadata_location_result()
            .expect("current metadata location")
            .to_owned();
        let table_uuid = table_before.metadata().uuid().to_string();
        let data_file = DataFileBuilder::default()
            .content(DataContentType::Data)
            .file_path(referenced_bulk_uri)
            .file_format(DataFileFormat::Parquet)
            .file_size_in_bytes(64)
            .record_count(1)
            .partition(Struct::from_iter([Some(iceberg::spec::Literal::date(0))]))
            .partition_spec_id(table_before.metadata().default_partition_spec_id())
            .build()
            .expect("build referenced bulk DataFile");
        let tx = Transaction::new(&table_before);
        let action = tx.fast_append().add_data_files([data_file]);
        let capture_catalog = CaptureStagedCommitCatalog {
            base: table_before.clone(),
        };
        let staged_table = action
            .apply(tx)
            .expect("apply fast_append")
            .commit(&capture_catalog)
            .await
            .expect("stage TableCommit");
        let staged_loc_str = staged_table
            .metadata_location_result()
            .expect("staged metadata location")
            .to_owned();
        let staged_loc: iceberg::MetadataLocation =
            staged_loc_str.parse().expect("parse metadata loc");
        staged_table
            .metadata()
            .write_to(staged_table.file_io(), &staged_loc)
            .await
            .expect("write staged metadata JSON");
        let mut pub_conn = promoted
            .fixture
            .vala
            .tenant_conn(promoted.fixture.tenant)
            .await
            .expect("pub conn");
        let (_, valid_deadline) =
            bulk_admission_window(&mut pub_conn, std::time::Duration::from_mins(1))
                .await
                .expect("valid deadline");
        let pub_outcome = publish_snapshot(
            &mut pub_conn,
            PublishSnapshotParams {
                namespace_name: &promoted.fixture.binding.logical_namespace,
                table_name: &promoted.fixture.binding.table_name,
                table_uuid: &table_uuid,
                table_version: 1,
                expected_location: &current_loc,
                published_location: &staged_loc_str,
                publication_deadline: Some(valid_deadline),
            },
        )
        .await
        .expect("publish referenced bulk snapshot");
        assert_eq!(pub_outcome, PublishSnapshotOutcome::Published);
        pub_conn.commit().await.expect("commit referenced snapshot");

        set_object_mtime(&promoted.fixture, &aged_bulk, old_mtime);
        set_object_mtime(&promoted.fixture, &young_bulk, young_mtime);
        set_object_mtime(&promoted.fixture, &referenced_bulk, old_mtime);
        set_object_mtime(&promoted.fixture, &aged_forge, old_mtime);
        control
            .advance(ChronoDuration::hours(26))
            .expect("advance Forge clock");

        // Start worker and run normal scheduled maintenance pass.
        supervisor.restart_worker();
        supervisor.start_worker();
        supervisor.maintain_only().await;

        let aged_forge_reclaimed = !object_exists(&promoted.fixture, &aged_forge).await;
        let aged_bulk_reclaimed = !object_exists(&promoted.fixture, &aged_bulk).await;
        let young_bulk_survived = object_exists(&promoted.fixture, &young_bulk).await;
        let referenced_bulk_survived = object_exists(&promoted.fixture, &referenced_bulk).await;
        supervisor.shutdown().await;

        assert!(
            aged_forge_reclaimed,
            "eligible ordinary Forge orphan must be reclaimed on normal Forge schedule ({name})"
        );
        if enable_bulk_orphan_gc {
            assert!(
                aged_bulk_reclaimed,
                "aged unreferenced canonical bulk object must be reclaimed when bulk orphan cleanup is enabled"
            );
        } else {
            assert!(
                !aged_bulk_reclaimed,
                "automatic bulk orphan cleanup must stay disabled under default ForgeConfig"
            );
        }
        assert!(
            young_bulk_survived,
            "young canonical bulk object must survive Forge schedule ({name})"
        );
        assert!(
            referenced_bulk_survived,
            "referenced canonical bulk object must survive Forge schedule ({name})"
        );
    }
}

/// Proves FIND-R2-02: bulk orphan eligibility pins its age cutoff from PostgreSQL
/// (never advancing with the Forge host clock) and admits only exact canonical
/// `bulk::writer::bulk_object_uri` paths.
///
/// # Panics
///
/// Panics when a forward host-clock step makes a young bulk object eligible,
/// when a retry fails to reuse the planned PostgreSQL cutoff, when an aged
/// canonical orphan is not reclaimed, or when any unknown-age or malformed/noncanonical
/// path enters the delete set.
#[tokio::test]
async fn r3_bulk_eligibility_uses_postgres_age_and_exact_keys() {
    let mut promoted = PromotedRewriteFixture::start_unpromoted("r3_bulk_elig").await;
    promoted.fixture.config.enable_bulk_orphan_gc = true;
    let store = CountingObjectStore::new(&promoted.fixture.storage);
    let catalog = PromotionCatalogSeam::new(
        promoted.fixture.catalog.iceberg_catalog(),
        store.read_counter(),
    );
    let (clock, control) = manual_clock();
    let mut supervisor = SupervisedPromotion::start(
        &promoted.fixture,
        Arc::clone(&catalog) as Arc<dyn Catalog>,
        Arc::clone(&store) as Arc<dyn ForgeObjectStore>,
        clock.clone(),
    );
    supervisor.run_one_success().await;
    supervisor.restart_worker();
    supervisor.run_one_success().await;

    let bulk_prefix = bulk_root(&promoted.fixture);
    let op_id = Uuid::now_v7();
    let file_id = Uuid::now_v7();
    let young_bulk = seed_object(
        &promoted.fixture,
        format!(
            "{bulk_prefix}/1/{op_id}/partition_granularity=hour/partition_start=2026-01-02T03Z/00000-{file_id}.vortex"
        ),
    )
    .await;
    let aged_bulk = seed_object(
        &promoted.fixture,
        format!(
            "{bulk_prefix}/1/{op_id}/partition_granularity=hour/partition_start=2026-01-02T03Z/00001-{file_id}.vortex"
        ),
    )
    .await;
    let unknown_age_bulk = seed_object(
        &promoted.fixture,
        format!(
            "{bulk_prefix}/1/{op_id}/partition_granularity=hour/partition_start=2026-01-02T03Z/00002-{file_id}.vortex"
        ),
    )
    .await;
    let impossible_date_bulk = seed_object(
        &promoted.fixture,
        format!(
            "{bulk_prefix}/1/{op_id}/partition_granularity=hour/partition_start=2026-02-30T12Z/00003-{file_id}.vortex"
        ),
    )
    .await;
    let nonmidnight_day_bulk = seed_object(
        &promoted.fixture,
        format!(
            "{bulk_prefix}/1/{op_id}/partition_granularity=day/partition_start=2026-01-02T03Z/00004-{file_id}.vortex"
        ),
    )
    .await;
    // Its own operation, so a file system that ignores case does not store it
    // under the lowercase directory.
    let uppercase_uuid_bulk = seed_object(
        &promoted.fixture,
        format!(
            "{bulk_prefix}/1/{}/partition_granularity=hour/partition_start=2026-01-02T03Z/00005-{file_id}.vortex",
            Uuid::now_v7().to_string().to_uppercase()
        ),
    )
    .await;
    let simple_uuid_bulk = seed_object(
        &promoted.fixture,
        format!(
            "{bulk_prefix}/1/{op_id}/partition_granularity=hour/partition_start=2026-01-02T03Z/00006-{}.vortex",
            file_id.simple()
        ),
    )
    .await;
    let overpadded_ordinal_bulk = seed_object(
        &promoted.fixture,
        format!(
            "{bulk_prefix}/1/{op_id}/partition_granularity=hour/partition_start=2026-01-02T03Z/000007-{file_id}.vortex"
        ),
    )
    .await;

    let now_sys = std::time::SystemTime::now();
    let young_mtime = now_sys - std::time::Duration::from_hours(1);
    let aged_mtime = now_sys - std::time::Duration::from_hours(25);
    set_object_mtime(&promoted.fixture, &young_bulk, young_mtime);
    set_object_mtime(&promoted.fixture, &aged_bulk, aged_mtime);
    set_object_mtime(&promoted.fixture, &unknown_age_bulk, std::time::UNIX_EPOCH);
    for malformed in [
        &impossible_date_bulk,
        &nonmidnight_day_bulk,
        &uppercase_uuid_bulk,
        &simple_uuid_bulk,
        &overpadded_ordinal_bulk,
    ] {
        set_object_mtime(&promoted.fixture, malformed, aged_mtime);
    }

    // Step Forge's host clock 48 hours into the future while PostgreSQL time stays real.
    control
        .advance(ChronoDuration::hours(48))
        .expect("advance Forge host clock 48h");

    supervisor.restart_worker();
    supervisor.start_worker();
    supervisor.maintain_only().await;

    let mut failures = Vec::new();
    if !object_exists(&promoted.fixture, &young_bulk).await {
        failures.push("host-clock step made young canonical bulk object eligible".to_owned());
    }
    if object_exists(&promoted.fixture, &aged_bulk).await {
        failures.push("aged canonical bulk object was not reclaimed".to_owned());
    }
    if !object_exists(&promoted.fixture, &unknown_age_bulk).await {
        failures.push("unknown-age bulk object was deleted".to_owned());
    }
    for (label, path) in [
        ("impossible_date", &impossible_date_bulk),
        ("nonmidnight_day", &nonmidnight_day_bulk),
        ("uppercase_uuid", &uppercase_uuid_bulk),
        ("simple_uuid", &simple_uuid_bulk),
        ("overpadded_ordinal", &overpadded_ordinal_bulk),
    ] {
        if !object_exists(&promoted.fixture, path).await {
            failures.push(format!(
                "malformed/noncanonical bulk key ({label}) entered delete set: {path}"
            ));
        }
    }

    // Verify a queued bulk task's planned PostgreSQL cutoff is preserved on retry
    // even if the Forge host clock advances another 48h.
    let young_retry_bulk = seed_object(
        &promoted.fixture,
        format!(
            "{bulk_prefix}/1/{op_id}/partition_granularity=hour/partition_start=2026-01-02T03Z/00008-{file_id}.vortex"
        ),
    )
    .await;
    set_object_mtime(&promoted.fixture, &young_retry_bulk, young_mtime);
    let pg_now: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT statement_timestamp()")
        .fetch_one(promoted.fixture.operator_pool.pool())
        .await
        .expect("read PostgreSQL statement_timestamp");
    let planned_cutoff_ms = (pg_now - ChronoDuration::hours(24)).timestamp_millis();
    control
        .advance(ChronoDuration::hours(48))
        .expect("advance Forge host clock another 48h");
    let retry_task_id =
        seed_ready_orphan_task_at(&promoted.fixture, planned_cutoff_ms, bulk_prefix.clone()).await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let (state, _) = orphan_task_row(&promoted.fixture, retry_task_id).await;
        if state == "succeeded" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "retry bulk orphan task did not finish: state={state}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    if !object_exists(&promoted.fixture, &young_retry_bulk).await {
        failures.push(
            "retry under stepped host clock failed to reuse planned PostgreSQL cutoff".to_owned(),
        );
    }

    // --- FIND-R2-02: Interrupted bulk preparation preserves class and original PG cutoff ---
    // 1. Seed a canonical bulk object aged past `original_cutoff_ms`, interrupt its
    //    real delete after durable `Prepared` persistence via `fail_next_stats(1)`.
    let pg_now_r2: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT statement_timestamp()")
            .fetch_one(promoted.fixture.operator_pool.pool())
            .await
            .expect("read PostgreSQL statement_timestamp for R2-02");
    let original_cutoff_ms = (pg_now_r2 - ChronoDuration::hours(25)).timestamp_millis();
    let later_cutoff_ms = (pg_now_r2 - ChronoDuration::hours(24)).timestamp_millis();
    let older_than_original_mtime =
        std::time::SystemTime::now() - std::time::Duration::from_hours(26);
    let between_cutoffs_mtime =
        std::time::SystemTime::now() - std::time::Duration::from_mins(24 * 60 + 30);

    let interrupted_between_bulk = seed_object(
        &promoted.fixture,
        format!(
            "{bulk_prefix}/1/{op_id}/partition_granularity=hour/partition_start=2026-01-02T03Z/00009-{file_id}.vortex"
        ),
    )
    .await;
    set_object_mtime(
        &promoted.fixture,
        &interrupted_between_bulk,
        older_than_original_mtime,
    );

    let stats_before_between = store.stats();
    store.fail_next_stats(1);
    let interrupted_task_id =
        seed_ready_orphan_task_at(&promoted.fixture, original_cutoff_ms, bulk_prefix.clone()).await;
    let prep_wait_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let between_prep_op_id = loop {
        let rows: Vec<(Uuid, String, serde_json::Value)> = sqlx::query_as(
            "SELECT operation_id, phase, prepared_detail \
             FROM vala.forge_operation_state \
             WHERE data_tenant_id = $1 AND family = 'orphan_gc' AND phase = 'prepared'",
        )
        .bind(promoted.fixture.tenant.as_uuid())
        .fetch_all(promoted.fixture.operator_pool.pool())
        .await
        .expect("query open orphan_gc prepared operations");
        if store.stats() > stats_before_between
            && let Some((op_id, _, _)) = rows.into_iter().find(|(_, _, detail)| {
                detail
                    .get("candidate_paths")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter()
                            .any(|v| v.as_str() == Some(interrupted_between_bulk.as_str()))
                    })
            })
        {
            break op_id;
        }
        assert!(
            tokio::time::Instant::now() < prep_wait_deadline,
            "interrupted bulk delete did not persist an open Prepared orphan_gc operation"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    };
    // Cancel the retained interrupted task row so controlled follow-up sweeps
    // can run immediately while leaving `between_prep_op_id` open in
    // `forge_operation_state`.
    sqlx::query("DELETE FROM vala.forge_tasks WHERE task_id = $1")
        .bind(interrupted_task_id)
        .execute(promoted.fixture.operator_pool.pool())
        .await
        .expect("retire interrupted task row while leaving preparation open");
    assert!(
        object_exists(&promoted.fixture, &interrupted_between_bulk).await,
        "interrupted bulk object must survive after failed delete"
    );

    // 2. Run an ordinary Forge cleanup sweep (`forge_root`): it MUST leave the
    //    bulk preparation open and preserve the exact bulk key.
    let ordinary_forge_task_id = seed_ready_orphan_task_at(
        &promoted.fixture,
        later_cutoff_ms,
        forge_root(&promoted.fixture),
    )
    .await;
    let forge_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let (state, _) = orphan_task_row(&promoted.fixture, ordinary_forge_task_id).await;
        if state == "succeeded" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < forge_deadline,
            "ordinary Forge sweep did not finish: state={state}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let (phase_after_forge,): (String,) = sqlx::query_as(
        "SELECT phase FROM vala.forge_operation_state WHERE data_tenant_id = $1 AND operation_id = $2",
    )
    .bind(promoted.fixture.tenant.as_uuid())
    .bind(between_prep_op_id)
    .fetch_one(promoted.fixture.operator_pool.pool())
    .await
    .expect("read bulk preparation phase after ordinary Forge sweep");
    if phase_after_forge != "prepared" {
        failures.push(format!(
            "ordinary Forge sweep closed open bulk preparation {between_prep_op_id} (phase={phase_after_forge})"
        ));
    }
    if !object_exists(&promoted.fixture, &interrupted_between_bulk).await {
        failures.push("ordinary Forge sweep deleted interrupted bulk preparation key".to_owned());
    }

    // 3. Move the object mtime between `original_cutoff_ms` (-25h) and
    //    `later_cutoff_ms` (-24h), then run bulk recovery with `later_cutoff_ms`
    //    and a scan cursor past the key so only recovery evaluates `between_prep_op_id`.
    //    Recovery must evaluate against `original_cutoff_ms` and preserve the object.
    set_object_mtime(
        &promoted.fixture,
        &interrupted_between_bulk,
        between_cutoffs_mtime,
    );
    let bulk_later_task_id = Uuid::now_v7();
    let bulk_later_plan = serde_json::json!({
        "version": 1,
        "inputs": [bulk_prefix.clone()],
        "parameters": {"version": 1, "kind": "orphan_cleanup", "age_cutoff_ms": later_cutoff_ms},
    });
    let bulk_later_hash = {
        use sha2::{Digest as _, Sha256};
        Sha256::digest(bulk_later_plan.to_string().as_bytes()).to_vec()
    };
    let bulk_later_evidence = serde_json::json!({
        "version": 1,
        "start_after": format!("{interrupted_between_bulk}~"),
    });
    sqlx::query(
        "INSERT INTO vala.forge_tasks (task_id,data_tenant_id,catalog_name,namespace_name,table_name,strategy,base_snapshot_id,plan,plan_hash,evidence,estimated_files,estimated_bytes,state,ready_at) \
         VALUES ($1,$2,'wyrd-redux',$3,$4,'orphan_cleanup',0,$5,$6,$7,1,1,'ready',now())",
    )
    .bind(bulk_later_task_id)
    .bind(promoted.fixture.tenant.as_uuid())
    .bind(promoted.fixture.binding.table_ref.namespace.as_str())
    .bind(&promoted.fixture.binding.table_ref.name)
    .bind(bulk_later_plan)
    .bind(bulk_later_hash)
    .bind(bulk_later_evidence)
    .execute(promoted.fixture.operator_pool.pool())
    .await
    .expect("seed bulk recovery task with later cutoff");
    let later_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let (state, _) = orphan_task_row(&promoted.fixture, bulk_later_task_id).await;
        if state == "succeeded" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < later_deadline,
            "bulk recovery task with later cutoff did not finish: state={state}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let (phase_after_bulk_later, detail_after_bulk_later): (String, serde_json::Value) =
        sqlx::query_as(
            "SELECT phase, current_detail FROM vala.forge_operation_state \
             WHERE data_tenant_id = $1 AND operation_id = $2",
        )
        .bind(promoted.fixture.tenant.as_uuid())
        .bind(between_prep_op_id)
        .fetch_one(promoted.fixture.operator_pool.pool())
        .await
        .expect("read bulk preparation terminal state after later-cutoff recovery");
    let deleted_in_between_recovery = detail_after_bulk_later
        .get("deleted_paths")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|v| v.as_str() == Some(interrupted_between_bulk.as_str()))
        });
    let skipped_in_between_recovery = detail_after_bulk_later
        .get("skipped_paths")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|v| v.as_str() == Some(interrupted_between_bulk.as_str()))
        });
    if phase_after_bulk_later != "recovered"
        || deleted_in_between_recovery
        || !skipped_in_between_recovery
        || !object_exists(&promoted.fixture, &interrupted_between_bulk).await
    {
        failures.push(format!(
            "bulk recovery did not enforce original cutoff for between-cutoffs object \
             (phase={phase_after_bulk_later}, deleted={deleted_in_between_recovery}, \
             skipped={skipped_in_between_recovery}, exists={})",
            object_exists(&promoted.fixture, &interrupted_between_bulk).await
        ));
    }

    // 4. Independent interrupted eligible path: prove matching bulk preparation
    //    actually recovers and deletes without a fresh scan supplying the result.
    let interrupted_eligible_bulk = seed_object(
        &promoted.fixture,
        format!(
            "{bulk_prefix}/1/{op_id}/partition_granularity=hour/partition_start=2026-01-02T03Z/00010-{file_id}.vortex"
        ),
    )
    .await;
    set_object_mtime(
        &promoted.fixture,
        &interrupted_eligible_bulk,
        older_than_original_mtime,
    );
    let stats_before_elig = store.stats();
    store.fail_next_stats(1);
    let elig_prep_task_id = seed_ready_orphan_task_at(
        &promoted.fixture,
        original_cutoff_ms - 1_000,
        bulk_prefix.clone(),
    )
    .await;
    let elig_prep_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let eligible_prep_op_id = loop {
        let rows: Vec<(Uuid, serde_json::Value)> = sqlx::query_as(
            "SELECT operation_id, prepared_detail \
             FROM vala.forge_operation_state \
             WHERE data_tenant_id = $1 AND family = 'orphan_gc' AND phase = 'prepared'",
        )
        .bind(promoted.fixture.tenant.as_uuid())
        .fetch_all(promoted.fixture.operator_pool.pool())
        .await
        .expect("query open orphan_gc prepared operations for eligible recovery");
        if store.stats() > stats_before_elig
            && let Some((op_id, _)) = rows.into_iter().find(|(_, detail)| {
                detail
                    .get("candidate_paths")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter()
                            .any(|v| v.as_str() == Some(interrupted_eligible_bulk.as_str()))
                    })
            })
        {
            break op_id;
        }
        assert!(
            tokio::time::Instant::now() < elig_prep_deadline,
            "interrupted eligible bulk delete did not persist an open Prepared orphan_gc operation"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    };
    sqlx::query("DELETE FROM vala.forge_tasks WHERE task_id = $1")
        .bind(elig_prep_task_id)
        .execute(promoted.fixture.operator_pool.pool())
        .await
        .expect("retire interrupted eligible task row");
    assert!(
        object_exists(&promoted.fixture, &interrupted_eligible_bulk).await,
        "interrupted eligible bulk object must survive before recovery"
    );

    let elig_recover_task_id = Uuid::now_v7();
    let elig_recover_plan = serde_json::json!({
        "version": 1,
        "inputs": [bulk_prefix.clone()],
        "parameters": {"version": 1, "kind": "orphan_cleanup", "age_cutoff_ms": later_cutoff_ms - 1_000},
    });
    let elig_recover_hash = {
        use sha2::{Digest as _, Sha256};
        Sha256::digest(elig_recover_plan.to_string().as_bytes()).to_vec()
    };
    let elig_recover_evidence = serde_json::json!({
        "version": 1,
        "start_after": format!("{interrupted_eligible_bulk}~"),
    });
    sqlx::query(
        "INSERT INTO vala.forge_tasks (task_id,data_tenant_id,catalog_name,namespace_name,table_name,strategy,base_snapshot_id,plan,plan_hash,evidence,estimated_files,estimated_bytes,state,ready_at) \
         VALUES ($1,$2,'wyrd-redux',$3,$4,'orphan_cleanup',0,$5,$6,$7,1,1,'ready',now())",
    )
    .bind(elig_recover_task_id)
    .bind(promoted.fixture.tenant.as_uuid())
    .bind(promoted.fixture.binding.table_ref.namespace.as_str())
    .bind(&promoted.fixture.binding.table_ref.name)
    .bind(elig_recover_plan)
    .bind(elig_recover_hash)
    .bind(elig_recover_evidence)
    .execute(promoted.fixture.operator_pool.pool())
    .await
    .expect("seed eligible bulk recovery task with cursor past key");
    let elig_recover_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let (state, _) = orphan_task_row(&promoted.fixture, elig_recover_task_id).await;
        if state == "succeeded" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < elig_recover_deadline,
            "eligible bulk recovery task did not finish: state={state}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let (elig_phase, elig_detail): (String, serde_json::Value) = sqlx::query_as(
        "SELECT phase, current_detail FROM vala.forge_operation_state \
         WHERE data_tenant_id = $1 AND operation_id = $2",
    )
    .bind(promoted.fixture.tenant.as_uuid())
    .bind(eligible_prep_op_id)
    .fetch_one(promoted.fixture.operator_pool.pool())
    .await
    .expect("read eligible bulk preparation terminal state");
    let deleted_in_elig_recovery = elig_detail
        .get("deleted_paths")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|v| v.as_str() == Some(interrupted_eligible_bulk.as_str()))
        });
    if elig_phase != "recovered"
        || !deleted_in_elig_recovery
        || object_exists(&promoted.fixture, &interrupted_eligible_bulk).await
    {
        failures.push(format!(
            "matching interrupted eligible bulk preparation failed to recover and delete \
             (phase={elig_phase}, deleted_in_audit={deleted_in_elig_recovery}, exists={})",
            object_exists(&promoted.fixture, &interrupted_eligible_bulk).await
        ));
    }

    supervisor.shutdown().await;
    assert!(
        failures.is_empty(),
        "bulk eligibility defects observed:\n - {}",
        failures.join("\n - ")
    );
}

/// Minimal in-memory catalog shim that stages one Iceberg snapshot commit.
#[derive(Debug)]
struct CaptureStagedCommitCatalog {
    /// Base table snapshot to clone and stage new metadata from.
    base: iceberg::table::Table,
}

#[async_trait::async_trait]
impl Catalog for CaptureStagedCommitCatalog {
    async fn list_namespaces(
        &self,
        _parent: Option<&iceberg::NamespaceIdent>,
    ) -> iceberg::Result<Vec<iceberg::NamespaceIdent>> {
        unreachable!()
    }
    async fn create_namespace(
        &self,
        _namespace: &iceberg::NamespaceIdent,
        _properties: std::collections::HashMap<String, String>,
    ) -> iceberg::Result<iceberg::Namespace> {
        unreachable!()
    }
    async fn get_namespace(
        &self,
        _namespace: &iceberg::NamespaceIdent,
    ) -> iceberg::Result<iceberg::Namespace> {
        unreachable!()
    }
    async fn namespace_exists(
        &self,
        _namespace: &iceberg::NamespaceIdent,
    ) -> iceberg::Result<bool> {
        unreachable!()
    }
    async fn update_namespace(
        &self,
        _namespace: &iceberg::NamespaceIdent,
        _properties: std::collections::HashMap<String, String>,
    ) -> iceberg::Result<()> {
        unreachable!()
    }
    async fn drop_namespace(&self, _namespace: &iceberg::NamespaceIdent) -> iceberg::Result<()> {
        unreachable!()
    }
    async fn list_tables(
        &self,
        _namespace: &iceberg::NamespaceIdent,
    ) -> iceberg::Result<Vec<iceberg::TableIdent>> {
        unreachable!()
    }
    async fn create_table(
        &self,
        _namespace: &iceberg::NamespaceIdent,
        _creation: iceberg::TableCreation,
    ) -> iceberg::Result<iceberg::table::Table> {
        unreachable!()
    }
    async fn load_table(
        &self,
        _table: &iceberg::TableIdent,
    ) -> iceberg::Result<iceberg::table::Table> {
        Ok(self.base.clone())
    }
    async fn drop_table(&self, _table: &iceberg::TableIdent) -> iceberg::Result<()> {
        unreachable!()
    }
    async fn purge_table(&self, _table: &iceberg::TableIdent) -> iceberg::Result<()> {
        unreachable!()
    }
    async fn table_exists(&self, _table: &iceberg::TableIdent) -> iceberg::Result<bool> {
        unreachable!()
    }
    async fn rename_table(
        &self,
        _src: &iceberg::TableIdent,
        _dest: &iceberg::TableIdent,
    ) -> iceberg::Result<()> {
        unreachable!()
    }
    async fn register_table(
        &self,
        _table: &iceberg::TableIdent,
        _metadata_location: String,
    ) -> iceberg::Result<iceberg::table::Table> {
        unreachable!()
    }
    async fn update_table(
        &self,
        commit: iceberg::TableCommit,
    ) -> iceberg::Result<iceberg::table::Table> {
        commit.apply(self.base.clone())
    }
}

/// Proves FIND-R2-03 SQL lock-order serialization for both winners:
/// 1. Collector acquires `ExclusiveTableAuthority` (`FOR NO KEY UPDATE`) first;
///    a bulk publication waiting on `FOR SHARE` past its deadline is rejected
///    with `PublishSnapshotOutcome::Expired` on post-wait `statement_timestamp()`.
/// 2. Publication acquires `FOR SHARE` + `FOR UPDATE` first and commits a new
///    snapshot pointing to an aged canonical bulk file; the collector waits on
///    `FOR NO KEY UPDATE`, refreshes protection after acquiring the lock, and
///    preserves the newly committed file.
///
/// # Panics
///
/// Panics when lock contention does not synchronize deterministically or either
/// winner invariant fails.
#[tokio::test]
async fn r3_bulk_publication_gc_lock_order_preserves_winner() {
    use iceberg::spec::{DataContentType, DataFileBuilder, DataFileFormat, Struct};
    use iceberg::transaction::{ApplyTransactionAction as _, Transaction};
    use vala_sql::queries::olap_catalog::{
        PublishSnapshotOutcome, PublishSnapshotParams, bulk_admission_window, publish_snapshot,
    };

    let fixture = PromotionIntegrationFixture::start("r3_lock_order").await;
    let store = CountingObjectStore::new(&fixture.storage);
    let (clock, clock_control) = manual_clock();
    let sup = SupervisedPromotion::start(
        &fixture,
        fixture.catalog.iceberg_catalog(),
        Arc::clone(&store) as Arc<dyn ForgeObjectStore>,
        clock,
    );
    let forge = sup.forge();
    sup.shutdown().await;

    let prefix = fixture.binding.object_prefix.clone();
    let aged_mtime = std::time::SystemTime::now() - std::time::Duration::from_hours(26);

    // --- Winner Case 1: Collector wins first, delayed publication expires ---
    let orphan_path = seed_object(
        &fixture,
        format!(
            "{prefix}/data/bulk/1/{}/partition_granularity=day/partition_start=2026-01-01T00Z/00000-{}.vortex",
            Uuid::now_v7(),
            Uuid::now_v7()
        ),
    )
    .await;
    set_object_mtime(&fixture, &orphan_path, aged_mtime);

    let table = fixture
        .catalog
        .iceberg_catalog()
        .load_table(&fixture.binding.table_ident())
        .await
        .expect("load table");
    let table_uuid = table.metadata().uuid().to_string();
    let expected_location = table
        .metadata_location_result()
        .expect("metadata location")
        .to_owned();
    let stale_target_location = format!(
        "{}/99998-r3-expired.metadata.json",
        expected_location.rsplit_once('/').expect("metadata dir").0
    );

    store.pause_stat_at(1);
    let gc_forge = Arc::clone(&forge);
    let gc_binding = fixture.binding.clone();
    let gc_task = tokio::spawn(async move { gc_forge.run_orphan_gc_for_test(&gc_binding).await });
    tokio::time::timeout(std::time::Duration::from_secs(10), store.stat_paused())
        .await
        .expect("collector holds ExclusiveTableAuthority and pauses at stat");

    // Acquire the short deadline AFTER the collector has paused holding
    // ExclusiveTableAuthority so the publisher reliably enters the SQL lock
    // wait before the deadline expires on PostgreSQL's clock.
    let mut admit_conn = fixture
        .vala
        .tenant_conn(fixture.tenant)
        .await
        .expect("admit conn");
    let (_, short_deadline) =
        bulk_admission_window(&mut admit_conn, std::time::Duration::from_millis(800))
            .await
            .expect("bulk_admission_window");
    admit_conn.commit().await.expect("commit admit");

    let (pid_tx, pid_rx) = tokio::sync::oneshot::channel::<i32>();
    let pg = fixture.vala.clone();
    let tenant = fixture.tenant;
    let ns = fixture.binding.logical_namespace.clone();
    let tbl = fixture.binding.table_name.clone();
    let uuid_clone = table_uuid.clone();
    let exp_clone = expected_location.clone();
    let pub_clone = stale_target_location.clone();
    let pub_task = tokio::spawn(async move {
        let mut conn = pg.tenant_conn(tenant).await.expect("pub conn");
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("read pg_backend_pid");
        let _ = pid_tx.send(pid);
        let outcome = publish_snapshot(
            &mut conn,
            PublishSnapshotParams {
                namespace_name: &ns,
                table_name: &tbl,
                table_uuid: &uuid_clone,
                table_version: 1,
                expected_location: &exp_clone,
                published_location: &pub_clone,
                publication_deadline: Some(short_deadline),
            },
        )
        .await
        .expect("publish_snapshot executes");
        conn.commit().await.expect("pub commit");
        outcome
    });

    let pub_pid = pid_rx.await.expect("receive publication backend pid");
    let lock_wait_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let blocked: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE pid = $1 AND NOT granted")
                .bind(pub_pid)
                .fetch_one(fixture.operator_pool.pool())
                .await
                .expect("query pg_locks");
        if blocked > 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < lock_wait_deadline,
            "publication did not enter SQL lock wait against collector authority"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // Positive pre-expiry control: publisher must already be blocked on the
    // collector's maintenance lock while PostgreSQL still reports the deadline
    // as valid, AND `iceberg_tables` must not yet be locked by the publisher.
    let still_valid: bool = sqlx::query_scalar("SELECT statement_timestamp() <= $1")
        .bind(short_deadline)
        .fetch_one(fixture.operator_pool.pool())
        .await
        .expect("verify pre-expiry contention against PostgreSQL clock");
    assert!(
        still_valid,
        "publication must enter maintenance lock wait while PostgreSQL clock <= short_deadline"
    );
    let mut order_tx = fixture
        .operator_pool
        .pool()
        .begin()
        .await
        .expect("lock order tx");
    let unlocked: String = sqlx::query_scalar(
        "SELECT metadata_location FROM iceberg_catalog.iceberg_tables \
         WHERE catalog_name = 'wyrd-redux' AND table_namespace = $1 AND table_name = $2 \
         FOR UPDATE NOWAIT",
    )
    .bind(fixture.binding.physical_namespace().join("."))
    .bind(&fixture.binding.table_name)
    .fetch_one(&mut *order_tx)
    .await
    .expect("maintenance lock must be acquired before iceberg_tables row lock");
    assert_eq!(unlocked, expected_location);
    order_tx.rollback().await.expect("release lock order tx");

    // Wait until the short PostgreSQL deadline has elapsed on PostgreSQL's own
    // clock while publication is blocked on the lock.
    let expiry_wait_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let expired: bool = sqlx::query_scalar("SELECT statement_timestamp() > $1")
            .bind(short_deadline)
            .fetch_one(fixture.operator_pool.pool())
            .await
            .expect("query PostgreSQL statement_timestamp() against short_deadline");
        if expired {
            break;
        }
        assert!(
            tokio::time::Instant::now() < expiry_wait_deadline,
            "PostgreSQL clock did not advance past short_deadline"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    store.release_stat();
    let deleted = gc_task
        .await
        .expect("gc task joins")
        .expect("collector succeeds");
    assert_eq!(
        deleted, 1,
        "collector deletes aged unreferenced bulk orphan"
    );
    assert!(
        !object_exists(&fixture, &orphan_path).await,
        "deleted bulk orphan must be absent"
    );
    let expired_outcome = pub_task.await.expect("pub task joins");
    assert_eq!(
        expired_outcome,
        PublishSnapshotOutcome::Expired,
        "publication delayed past deadline by collector lock wait must expire on post-wait statement_timestamp()"
    );

    // --- Winner Case 2: Publication wins first, collector waits and preserves committed file ---
    let committed_bulk_key = format!(
        "{prefix}/data/bulk/1/{}/partition_granularity=day/partition_start=2026-01-01T00Z/00000-{}.vortex",
        Uuid::now_v7(),
        Uuid::now_v7()
    );
    seed_object(&fixture, committed_bulk_key.clone()).await;
    set_object_mtime(&fixture, &committed_bulk_key, aged_mtime);
    let committed_bulk_uri = format!(
        "{}/{}",
        bifrost_oracle::catalog::warehouse_uri(fixture.storage.backend()).trim_end_matches('/'),
        committed_bulk_key
    );

    let table_before = fixture
        .catalog
        .iceberg_catalog()
        .load_table(&fixture.binding.table_ident())
        .await
        .expect("reload table");
    let current_loc = table_before
        .metadata_location_result()
        .expect("current metadata location")
        .to_owned();
    let data_file = DataFileBuilder::default()
        .content(DataContentType::Data)
        .file_path(committed_bulk_uri)
        .file_format(DataFileFormat::Parquet)
        .file_size_in_bytes(64)
        .record_count(1)
        .partition(Struct::from_iter([Some(iceberg::spec::Literal::date(0))]))
        .partition_spec_id(table_before.metadata().default_partition_spec_id())
        .build()
        .expect("build DataFile");
    let tx = Transaction::new(&table_before);
    let action = tx.fast_append().add_data_files([data_file]);
    let capture_catalog = CaptureStagedCommitCatalog {
        base: table_before.clone(),
    };
    let staged_table = action
        .apply(tx)
        .expect("apply fast_append")
        .commit(&capture_catalog)
        .await
        .expect("stage TableCommit");
    let staged_loc_str = staged_table
        .metadata_location_result()
        .expect("staged metadata location")
        .to_owned();
    let staged_loc: iceberg::MetadataLocation = staged_loc_str.parse().expect("parse metadata loc");
    staged_table
        .metadata()
        .write_to(staged_table.file_io(), &staged_loc)
        .await
        .expect("write staged metadata JSON");

    let mut pub_conn = fixture
        .vala
        .tenant_conn(fixture.tenant)
        .await
        .expect("pub conn 2");
    let (_, valid_deadline) =
        bulk_admission_window(&mut pub_conn, std::time::Duration::from_mins(1))
            .await
            .expect("valid deadline");
    let pub_outcome = publish_snapshot(
        &mut pub_conn,
        PublishSnapshotParams {
            namespace_name: &fixture.binding.logical_namespace,
            table_name: &fixture.binding.table_name,
            table_uuid: &table_uuid,
            table_version: 1,
            expected_location: &current_loc,
            published_location: &staged_loc_str,
            publication_deadline: Some(valid_deadline),
        },
    )
    .await
    .expect("publish_snapshot succeeds before commit");
    assert_eq!(pub_outcome, PublishSnapshotOutcome::Published);
    let pub_xid: i64 = sqlx::query_scalar("SELECT pg_current_xact_id()::text::bigint")
        .fetch_one(&mut **pub_conn.transaction())
        .await
        .expect("read pub_conn2 xid");

    // Advance manual clock by 1s so Case 2's test orphan-cleanup task plan gets a fresh plan_hash.
    clock_control
        .advance(ChronoDuration::seconds(1))
        .expect("advance manual clock for Case 2 task plan");

    // Hold `pub_conn` uncommitted so `FOR SHARE` on maintenance_authority stays held.
    // Spawn collector; it must block on `FOR NO KEY UPDATE` until `pub_conn` commits.
    let stats_before = store.stats();
    let deletes_before = store.deletes();
    let gc_forge2 = Arc::clone(&forge);
    let gc_binding2 = fixture.binding.clone();
    let gc_task2 =
        tokio::spawn(async move { gc_forge2.run_orphan_gc_for_test(&gc_binding2).await });

    let collector_wait_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if gc_task2.is_finished() {
            let early = gc_task2.await.expect("gc task 2 joins");
            panic!(
                "collector exited early instead of blocking on maintenance authority: {early:?}"
            );
        }
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks \
             WHERE NOT granted AND transactionid::text::bigint = $1",
        )
        .bind(pub_xid)
        .fetch_one(fixture.operator_pool.pool())
        .await
        .expect("query pg_locks for collector wait on pub_xid");
        if blocked > 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < collector_wait_deadline,
            "collector did not block on ExclusiveTableAuthority against winning publication"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        store.stats(),
        stats_before,
        "collector must not refresh/stat while waiting for maintenance authority"
    );
    assert_eq!(
        store.deletes(),
        deletes_before,
        "collector must not delete while waiting for maintenance authority"
    );

    pub_conn.commit().await.expect("commit winning publication");
    let deleted_after_commit = gc_task2
        .await
        .expect("gc task 2 joins")
        .expect("collector completes after publication commit");
    assert_eq!(
        deleted_after_commit, 0,
        "collector must refresh protection after acquiring authority and skip the newly committed aged bulk file"
    );
    assert!(
        object_exists(&fixture, &committed_bulk_key).await,
        "newly published bulk file must survive collection"
    );
}

/// Proves §2.5 snapshot publication end-to-end through the real production
/// catalog writer (`BifrostCatalog::publish_pinned_snapshot`) across two
/// tenants sharing one logical table name: initial persisted pointers, valid
/// publication, genuine obsolete-definition conflict (pinned v1 after v2
/// becomes current), stale-pointer conflict, maintenance-before-table lock
/// ordering with pre-expiry contention and post-wait `Expired`, and cross-tenant
/// pointer isolation.
///
/// # Panics
///
/// Panics if any production catalog-writer fence, lock-ordering, or tenant
/// isolation invariant fails.
#[tokio::test]
async fn r4_publish_pinned_snapshot_fences_and_isolates_two_tenants() {
    use std::collections::HashMap;

    use arrow::datatypes::{DataType, Field};
    use bifrost_oracle::catalog::{CreateTableRequest, TableRef, TenantTableBinding};
    use bifrost_oracle::namespaces::BifrostNamespace;
    use iceberg::spec::{DataContentType, DataFileBuilder, DataFileFormat, Struct};
    use iceberg::transaction::{ApplyTransactionAction as _, Transaction};
    use vala_sql::queries::olap_catalog::{PublishSnapshotOutcome, bulk_admission_window};
    use vala_sql::queries::oracle_reader_authority::BifrostTableMaintenanceAuthority;
    use vala_sql::row_types::oracle_reader_authority::TableAuthorityIdentity;
    use wyrd_spec::auth::Attribution;
    use wyrd_spec::vala::ids::TableVersion;

    let fixture =
        PromotionIntegrationFixture::start("r4_publish_pinned_snapshot_two_tenants").await;
    let tenant_a = fixture.tenant;
    let tenant_b = fixture
        .database
        .seed_additional_tenant("pub-pinned-tenant-b")
        .await
        .expect("seed tenant B");
    let shared_name = "shared_pinned_events";
    let table_ref = TableRef::new(BifrostNamespace::Datasets, shared_name);
    let binding_a = TenantTableBinding::resolve((tenant_a, table_ref.clone()))
        .expect("resolve tenant A binding");
    let binding_b = TenantTableBinding::resolve((tenant_b, table_ref.clone()))
        .expect("resolve tenant B binding");

    let table_uid_a = fixture
        .catalog
        .create_table(CreateTableRequest {
            table: table_ref.clone(),
            user_fields: vec![
                Field::new("id", DataType::Int64, false),
                Field::new("label", DataType::Utf8, true),
            ],
            tenant: tenant_a,
            attribution: Attribution::unresolved(),
            physical_layout: None,
        })
        .await
        .expect("create table for tenant A");
    let _table_uid_b = fixture
        .catalog
        .create_table(CreateTableRequest {
            table: table_ref.clone(),
            user_fields: vec![
                Field::new("id", DataType::Int64, false),
                Field::new("label", DataType::Utf8, true),
            ],
            tenant: tenant_b,
            attribution: Attribution::unresolved(),
            physical_layout: None,
        })
        .await
        .expect("create table for tenant B");

    let read_pointer = |binding: &TenantTableBinding| {
        let pool = fixture.operator_pool.pool().clone();
        let phys_ns = binding.physical_namespace().join(".");
        let tbl = binding.table_name.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT metadata_location FROM iceberg_catalog.iceberg_tables \
                 WHERE catalog_name = 'wyrd-redux' AND table_namespace = $1 AND table_name = $2",
            )
            .bind(phys_ns)
            .bind(tbl)
            .fetch_one(&pool)
            .await
            .expect("read persisted metadata_location")
        }
    };

    let build_staged = |table: &iceberg::table::Table, suffix: &str| {
        let prefix = table.metadata().location().to_owned();
        let file_path = format!("{prefix}/data/bulk/1/00000-{suffix}.vortex");
        let df = DataFileBuilder::default()
            .content(DataContentType::Data)
            .file_path(file_path)
            .file_format(DataFileFormat::Parquet)
            .file_size_in_bytes(1024)
            .record_count(10)
            .partition(Struct::empty())
            .partition_spec_id(table.metadata().default_partition_spec_id())
            .build()
            .expect("build data file");
        let tx = Transaction::new(table);
        let action = tx.fast_append().add_data_files([df]);
        let tx = action.apply(tx).expect("apply fast_append");
        // Build the staged Table with its new metadata location without committing.
        let current = table.metadata();
        let next_seq = current.last_sequence_number() + 1;
        let meta_loc = table.metadata_location_result().expect("meta loc");
        let meta_dir = meta_loc.rsplit_once('/').expect("meta dir").0;
        let new_loc = format!(
            "{meta_dir}/{:05}-{}.metadata.json",
            next_seq,
            Uuid::now_v7()
        );
        let mut builder = current.clone().into_builder(Some(meta_loc.to_owned()));
        builder = builder
            .set_properties(HashMap::from([(
                format!("wyrd.test.pub.{suffix}"),
                "1".to_owned(),
            )]))
            .expect("set test property");
        let _ = tx;
        let built = builder.build().expect("build updated metadata");
        iceberg::table::Table::builder()
            .identifier(table.identifier().clone())
            .metadata(built.metadata)
            .metadata_location(new_loc)
            .file_io(table.file_io().clone())
            .runtime(iceberg::Runtime::current())
            .build()
            .expect("build staged table")
    };

    let table_a_0 = fixture
        .catalog
        .iceberg_catalog()
        .load_table(&binding_a.table_ident())
        .await
        .expect("load tenant A initial table");
    let table_b_0 = fixture
        .catalog
        .iceberg_catalog()
        .load_table(&binding_b.table_ident())
        .await
        .expect("load tenant B initial table");
    let loc_a_0 = table_a_0
        .metadata_location_result()
        .expect("tenant A initial location")
        .to_owned();
    let loc_b_0 = table_b_0
        .metadata_location_result()
        .expect("tenant B initial location")
        .to_owned();
    assert_ne!(
        loc_a_0, loc_b_0,
        "tenants must have distinct metadata locations"
    );
    assert_eq!(read_pointer(&binding_a).await, loc_a_0);
    assert_eq!(read_pointer(&binding_b).await, loc_b_0);

    let uuid_a = table_a_0.metadata().uuid();
    let uuid_b = table_b_0.metadata().uuid();
    let v1 = TableVersion::new(1).expect("v1");
    let v2 = TableVersion::new(2).expect("v2");

    let mut deadline_conn = fixture
        .vala
        .tenant_conn(tenant_a)
        .await
        .expect("deadline conn");
    let (_, valid_deadline) =
        bulk_admission_window(&mut deadline_conn, std::time::Duration::from_secs(60))
            .await
            .expect("valid deadline");
    deadline_conn.commit().await.expect("commit deadline conn");

    // 1. Valid publish through `BifrostCatalog::publish_pinned_snapshot`
    //    advances tenant A once while tenant B remains untouched.
    let staged_a_1 = build_staged(&table_a_0, "a1");
    let loc_a_1 = staged_a_1
        .metadata_location_result()
        .expect("staged_a_1 loc")
        .to_owned();
    let outcome = fixture
        .catalog
        .publish_pinned_snapshot(
            tenant_a,
            &binding_a,
            (uuid_a, v1, Some(valid_deadline)),
            &loc_a_0,
            &staged_a_1,
        )
        .await
        .expect("valid publish_pinned_snapshot");
    assert_eq!(outcome, PublishSnapshotOutcome::Published);
    assert_eq!(read_pointer(&binding_a).await, loc_a_1);
    assert_eq!(read_pointer(&binding_b).await, loc_b_0);

    // 2. Stale expected pointer (at current v1) returns Conflict and leaves
    //    both pointers untouched.
    let table_a_1 = fixture
        .catalog
        .iceberg_catalog()
        .load_table(&binding_a.table_ident())
        .await
        .expect("reload tenant A table");
    let staged_a_stale_ptr = build_staged(&table_a_1, "stale-ptr");
    let stale_ptr_outcome = fixture
        .catalog
        .publish_pinned_snapshot(
            tenant_a,
            &binding_a,
            (uuid_a, v1, Some(valid_deadline)),
            &loc_a_0,
            &staged_a_stale_ptr,
        )
        .await
        .expect("stale pointer publish_pinned_snapshot");
    assert_eq!(stale_ptr_outcome, PublishSnapshotOutcome::Conflict);
    assert_eq!(read_pointer(&binding_a).await, loc_a_1);
    assert_eq!(read_pointer(&binding_b).await, loc_b_0);

    // 3. Genuine obsolete definition: advance tenant A's definition to version
    //    2 while keeping the metadata pointer at `loc_a_1`, then attempt
    //    publication with the obsolete `v1` pin and matching `loc_a_1`.
    sqlx::query(
        "INSERT INTO iceberg_catalog.iceberg_table_versions \
         (catalog_name, table_namespace, table_name, table_uuid, table_version, metadata_location) \
         VALUES ('wyrd-redux', $1, $2, $3, 2, $4)",
    )
    .bind(binding_a.physical_namespace().join("."))
    .bind(&binding_a.table_name)
    .bind(uuid_a.to_string())
    .bind(&loc_a_1)
    .execute(fixture.operator_pool.pool())
    .await
    .expect("advance tenant A definition to v2");
    let staged_a_obsolete = build_staged(&table_a_1, "obsolete-v1");
    let obsolete_outcome = fixture
        .catalog
        .publish_pinned_snapshot(
            tenant_a,
            &binding_a,
            (uuid_a, v1, Some(valid_deadline)),
            &loc_a_1,
            &staged_a_obsolete,
        )
        .await
        .expect("obsolete version publish_pinned_snapshot");
    assert_eq!(obsolete_outcome, PublishSnapshotOutcome::Conflict);
    assert_eq!(read_pointer(&binding_a).await, loc_a_1);
    assert_eq!(read_pointer(&binding_b).await, loc_b_0);

    // 4. Deadline crossed while blocked behind exclusive maintenance lock:
    //    observe blocked backend while deadline is still valid, prove
    //    `iceberg_tables` is still unlocked (maintenance-before-table order),
    //    wait for PostgreSQL clock to cross deadline, release, expect Expired.
    let mut lock_conn = fixture
        .vala
        .tenant_conn(tenant_a)
        .await
        .expect("exclusive lock conn");
    let lock_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut **lock_conn.transaction())
        .await
        .expect("read exclusive lock backend pid");
    let exclusive = BifrostTableMaintenanceAuthority::new(&mut lock_conn)
        .exclusive(TableAuthorityIdentity {
            tenant: tenant_a,
            table_uid: *table_uid_a.as_bytes(),
            catalog_name: "wyrd-redux".to_owned(),
            namespace_name: binding_a.logical_namespace.clone(),
            table_name: binding_a.table_name.clone(),
        })
        .await
        .expect("acquire exclusive maintenance authority");
    let mut admit_conn = fixture
        .vala
        .tenant_conn(tenant_a)
        .await
        .expect("admit conn");
    let (_, short_deadline) =
        bulk_admission_window(&mut admit_conn, std::time::Duration::from_millis(800))
            .await
            .expect("short deadline");
    admit_conn.commit().await.expect("commit admit conn");

    let catalog_clone = Arc::clone(&fixture.catalog);
    let binding_a_clone = binding_a.clone();
    let loc_a_1_clone = loc_a_1.clone();
    let staged_a_exp = build_staged(&table_a_1, "expired-v2");
    let pub_task = tokio::spawn(async move {
        catalog_clone
            .publish_pinned_snapshot(
                tenant_a,
                &binding_a_clone,
                (uuid_a, v2, Some(short_deadline)),
                &loc_a_1_clone,
                &staged_a_exp,
            )
            .await
            .expect("publish_pinned_snapshot executes")
    });

    // Wait until `publish_pinned_snapshot`'s backend is blocked specifically on
    // `lock_conn`'s exclusive maintenance authority lock.
    let lock_wait = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
        )
        .bind(lock_pid)
        .fetch_one(fixture.operator_pool.pool())
        .await
        .expect("query pg_blocking_pids for maintenance authority wait");
        if blocked > 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < lock_wait,
            "publish_pinned_snapshot did not block on maintenance authority"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let pre_expiry: bool = sqlx::query_scalar("SELECT statement_timestamp() <= $1")
        .bind(short_deadline)
        .fetch_one(fixture.operator_pool.pool())
        .await
        .expect("check pre-expiry clock");
    assert!(
        pre_expiry,
        "publish_pinned_snapshot must enter maintenance lock wait before deadline expires"
    );
    let mut order_tx = fixture
        .operator_pool
        .pool()
        .begin()
        .await
        .expect("lock ordering tx");
    let unlocked_loc: String = sqlx::query_scalar(
        "SELECT metadata_location FROM iceberg_catalog.iceberg_tables \
         WHERE catalog_name = 'wyrd-redux' AND table_namespace = $1 AND table_name = $2 \
         FOR UPDATE NOWAIT",
    )
    .bind(binding_a.physical_namespace().join("."))
    .bind(&binding_a.table_name)
    .fetch_one(&mut *order_tx)
    .await
    .expect("maintenance lock must precede iceberg_tables row lock");
    assert_eq!(unlocked_loc, loc_a_1);
    order_tx.rollback().await.expect("release lock ordering tx");

    let expiry_wait = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let crossed: bool = sqlx::query_scalar("SELECT statement_timestamp() > $1")
            .bind(short_deadline)
            .fetch_one(fixture.operator_pool.pool())
            .await
            .expect("check post-expiry clock");
        if crossed {
            break;
        }
        assert!(
            tokio::time::Instant::now() < expiry_wait,
            "PostgreSQL clock did not cross short_deadline"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    drop(exclusive);
    lock_conn.rollback().await.expect("release exclusive lock");

    let expired_outcome = pub_task.await.expect("pub_task joins");
    assert_eq!(expired_outcome, PublishSnapshotOutcome::Expired);
    assert_eq!(read_pointer(&binding_a).await, loc_a_1);
    assert_eq!(read_pointer(&binding_b).await, loc_b_0);

    // 5. Tenant B publishes cleanly and advances ONLY its own pointer.
    let staged_b_1 = build_staged(&table_b_0, "b1");
    let loc_b_1 = staged_b_1
        .metadata_location_result()
        .expect("staged_b_1 loc")
        .to_owned();
    let outcome_b = fixture
        .catalog
        .publish_pinned_snapshot(
            tenant_b,
            &binding_b,
            (uuid_b, v1, Some(valid_deadline)),
            &loc_b_0,
            &staged_b_1,
        )
        .await
        .expect("tenant B publish_pinned_snapshot");
    assert_eq!(outcome_b, PublishSnapshotOutcome::Published);
    assert_eq!(read_pointer(&binding_a).await, loc_a_1);
    assert_eq!(read_pointer(&binding_b).await, loc_b_1);
}
