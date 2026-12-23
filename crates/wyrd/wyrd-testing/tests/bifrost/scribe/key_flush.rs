//! One tenant/table lives on one shard and flushes on its own triggers.

use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::scribe::geometry::{DEFAULT_GENERATION_MAX_AGE, ScribeGeometry};
use wyrd_testing::WyrdTestServer;

use super::support::{
    INGEST_BUSY, append_values, endpoint_client, register_table, sorted_values,
    start_scribe_server_with_geometry, tenant_key, unique_table, until_admitted,
};

/// Shards the pod runs before the restart: enough that random batch ids
/// would reach several.
const ROUTED_SHARDS: usize = 4;

/// Requests the busy table sends before the restart, each under a fresh id.
const ROUTED_BATCHES: i64 = 16;

/// Rows in one request before the restart.
const ROUTED_ROWS: i64 = 500;

/// The hot object target after the restart: a busy key reaching it flushes.
const HOT_TARGET_BYTES: u64 = 1024 * 1024;

/// WAL segment and memtable budget after the restart: far above what the
/// case writes, so only a key's own target can flush it.
const LARGE_BYTES: u64 = 256 * 1024 * 1024;

/// Rows in one busy request after the restart: half the hot target of
/// incompressible values.
const BUSY_ROWS: i64 = 65_536;

/// Busy requests after the restart: twice the hot target.
const BUSY_BATCHES: i64 = 4;

/// Bytes per row a pressure key assumes before it has measured its own.
const PRESSURE_ROW_BYTES_GUESS: usize = 200;

/// Sixteenths of the hot target each pressure key holds before the last
/// one, in write order: the largest is neither first nor last, so only
/// largest-first selection names it. They hold 41/64 of the budget, which
/// leaves room under 7/8 for the audit log key their requests fill.
const PRESSURE_SIXTEENTHS: [usize; 4] = [9, 14, 8, 10];

/// Sixty-fourths of the budget the pod holds once the last pressure key
/// writes: past 7/8 (56/64) with every key still below its own target, and
/// the last key smaller than the largest.
const PRESSURE_SIXTY_FOURTHS: usize = 57;

/// Sixteenths of the hot target each full-budget key fills to: four of them,
/// with the audit log's own writable key, leave less than one hot target of
/// a four-target budget free.
const FULL_BUDGET_SIXTEENTHS: usize = 12;

/// Rows of the one request that fills the rest of the budget: its key is
/// charged just under 1 MiB, below its own hot target.
const FULL_BUDGET_TRIGGER_ROWS: usize = 4_000;

/// The dwell the dwell case runs under: a key stays writable this long.
const SHORT_DWELL: std::time::Duration = std::time::Duration::from_secs(4);

/// How much later the young dwell key first writes than the old one.
const DWELL_GAP: std::time::Duration = std::time::Duration::from_secs(2);

/// How long the case waits for the background owners to settle.
const SETTLE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// The four-shard geometry the pod starts with.
fn routed_geometry() -> ScribeGeometry {
    ScribeGeometry::default()
        .with_shard_count(ROUTED_SHARDS)
        .expect("four shards is a valid geometry")
}

/// The one-shard geometry the pod restarts with: a 1 MiB hot target and
/// segment and memtable budget far above the case's writes.
fn flush_geometry() -> ScribeGeometry {
    ScribeGeometry::for_memtable_budget(
        LARGE_BYTES,
        LARGE_BYTES,
        DEFAULT_GENERATION_MAX_AGE,
        HOT_TARGET_BYTES,
    )
    .expect("the flush geometry is valid")
}

/// The one-shard geometry for memory pressure: a 1 MiB hot target and the
/// smallest budget startup accepts, four of them.
fn pressure_geometry() -> ScribeGeometry {
    ScribeGeometry::for_memtable_budget(
        LARGE_BYTES,
        4 * HOT_TARGET_BYTES,
        DEFAULT_GENERATION_MAX_AGE,
        HOT_TARGET_BYTES,
    )
    .expect("the pressure geometry is valid")
}

/// The incompressible values of busy request `batch`.
fn busy_values(batch: i64) -> Vec<i64> {
    (0..BUSY_ROWS)
        .map(|row| (batch * BUSY_ROWS + row).wrapping_mul(0x9E37_79B9_7F4A_7C15_u64.cast_signed()))
        .collect()
}

/// The memory buckets `server` holds for the Datasets table `name`: one per
/// shard that owns part of it.
///
/// # Panics
///
/// Panics when the Scribe cannot be inspected.
fn buckets(
    server: &WyrdTestServer,
    name: &str,
) -> Vec<bifrost_oracle::scribe::telemetry::ScribeBucketMemorySnapshot> {
    let table = TableRef::new(BifrostNamespace::Datasets, name);
    server
        .scribe_inspection_snapshot()
        .expect("the production Scribe is inspectable")
        .memory_by_bucket
        .into_iter()
        .filter(|bucket| bucket.seal_key.table == table)
        .collect()
}

/// A busy tenant/table writes to one shard and flushes on its own target,
/// while a quiet table on the same shard stays writable, across a restart
/// that changes the shard count.
///
/// Before the restart, a busy table sends [`ROUTED_BATCHES`] requests under
/// fresh batch ids and a quiet table sends one, on four shards. Each table
/// is held by exactly one shard: one memory bucket, never one per shard
/// its batch ids happen to hash to. The pod then restarts on one shard with
/// a 1 MiB hot target, and replay maps the recorded shards onto it. A
/// retry of a pre-restart busy request under its original batch id is
/// acknowledged and adds nothing. The busy table then writes twice its hot
/// target while the quiet table writes once on the same, only shard: the
/// busy key flushes on its own target and the quiet key stays writable,
/// with nothing of it frozen. Every acknowledged row reads back exactly once.
///
/// # Panics
///
/// Panics when an append, retry or read fails, when a table is held by more
/// than one shard, when the busy key never reaches its own flush, when the
/// quiet key is frozen with it, or when a table reads back anything but its
/// acknowledged rows.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn a_busy_table_flushes_alone_on_its_own_shard_across_a_shard_count_change() {
    let server = start_scribe_server_with_geometry(routed_geometry()).await;
    let tenant = server.data_tenant_id();
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    let (busy_name, quiet_name) = (unique_table("key_busy"), unique_table("key_quiet"));
    let busy = register_table(&server, tenant, BifrostNamespace::Datasets, &busy_name).await;
    let quiet = register_table(&server, tenant, BifrostNamespace::Datasets, &quiet_name).await;

    let mut busy_rows = Vec::new();
    let mut retried = None;
    for batch in 0..ROUTED_BATCHES {
        let start = batch * ROUTED_ROWS;
        let values: Vec<i64> = (start..start + ROUTED_ROWS).collect();
        let batch_id = uuid::Uuid::now_v7();
        append_values(&client, &busy, batch_id, &values)
            .await
            .expect("every routed busy request is acknowledged");
        retried.get_or_insert((batch_id, values.clone()));
        busy_rows.extend_from_slice(&values);
    }
    let mut quiet_rows: Vec<i64> = (0..100).collect();
    append_values(&client, &quiet, uuid::Uuid::now_v7(), &quiet_rows)
        .await
        .expect("the routed quiet request is acknowledged");
    for name in [&busy_name, &quiet_name] {
        let held = buckets(&server, name);
        let keys: std::collections::HashSet<_> =
            held.iter().map(|bucket| bucket.seal_key.clone()).collect();
        assert_eq!(
            held.len(),
            keys.len(),
            "one shard must hold each key of {name}, not one bucket per batch-id lane: {held:?}"
        );
    }

    let server =
        Box::pin(server.restart_bound(
            WyrdTestServer::builder().with_scribe_geometry_for_test(flush_geometry()),
        ))
        .await
        .expect("the server restarts on one shard over its retained volume");
    let client = endpoint_client(&server, &key);
    let (retried_id, retried_values) = retried.expect("a busy request was sent");
    append_values(&client, &busy, retried_id, &retried_values)
        .await
        .expect("a retry of a pre-restart request is acknowledged under its original id");

    for batch in 0..BUSY_BATCHES {
        let values = busy_values(batch);
        append_values(&client, &busy, uuid::Uuid::now_v7(), &values)
            .await
            .expect("every busy request is acknowledged");
        busy_rows.extend_from_slice(&values);
    }
    let later: Vec<i64> = (1_000..1_100).collect();
    append_values(&client, &quiet, uuid::Uuid::now_v7(), &later)
        .await
        .expect("the later quiet request is acknowledged");
    quiet_rows.extend_from_slice(&later);

    let scribe = server.bifrost_scribe().expect("the server owns a Scribe");
    let target = usize::try_from(HOT_TARGET_BYTES).expect("the hot target fits usize");
    let deadline = tokio::time::Instant::now() + SETTLE_DEADLINE;
    while buckets(&server, &busy_name)
        .iter()
        .map(|bucket| bucket.writable_bytes)
        .sum::<usize>()
        >= target
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the busy key must flush on its own hot target: {:?}",
            buckets(&server, &busy_name)
        );
        scribe.check_age(std::time::Instant::now());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let quiet_held = buckets(&server, &quiet_name);
    assert!(
        quiet_held.iter().any(|bucket| bucket.writable_bytes > 0)
            && quiet_held.iter().all(|bucket| bucket.immutable_bytes == 0),
        "a quiet key on the busy key's shard must stay writable and unfrozen: {quiet_held:?}"
    );

    busy_rows.sort_unstable();
    quiet_rows.sort_unstable();
    for (table, rows) in [(&busy, busy_rows), (&quiet, quiet_rows)] {
        assert_eq!(
            sorted_values(&client, table).await,
            rows,
            "{table} reads back exactly its acknowledged rows"
        );
    }
    server.shutdown().await.expect("the server drains cleanly");
}

/// Writable bytes `server` holds for the Datasets table `name`.
fn writable_bytes(server: &WyrdTestServer, name: &str) -> usize {
    buckets(server, name)
        .iter()
        .map(|bucket| bucket.writable_bytes)
        .sum()
}

/// Writable bytes every key of `server` holds, the audit log's included:
/// the memtable budget counts all of them.
fn pod_writable_bytes(server: &WyrdTestServer) -> usize {
    server
        .scribe_inspection_snapshot()
        .expect("the production Scribe is inspectable")
        .memory_by_bucket
        .iter()
        .map(|bucket| bucket.writable_bytes)
        .sum()
}

/// Combined writable and immutable memtable bytes every key of `server` holds.
fn pod_memtable_bytes(server: &WyrdTestServer) -> usize {
    server
        .scribe_inspection_snapshot()
        .expect("the production Scribe is inspectable")
        .memory_by_bucket
        .iter()
        .map(|bucket| bucket.writable_bytes + bucket.immutable_bytes)
        .sum()
}

/// Combined writable and immutable memtable bytes held across all Datasets
/// (user-data) buckets of `server`, excluding the pressure-exempt audit log.
fn user_memtable_bytes(server: &WyrdTestServer) -> usize {
    server
        .scribe_inspection_snapshot()
        .expect("the production Scribe is inspectable")
        .memory_by_bucket
        .iter()
        .filter(|bucket| bucket.seal_key.table.namespace == BifrostNamespace::Datasets)
        .map(|bucket| bucket.writable_bytes + bucket.immutable_bytes)
        .sum()
}

/// Appends rows of `values` to `table` until its writable bytes reach
/// `goal`, and returns the rows written.
///
/// Each request is sized from the bytes per row measured so far, aiming at
/// half the remaining gap, so a key reaches its share in a few requests:
/// Scribe's charge per row varies with batch size, and every request also
/// adds an audit row to the pod's memtable.
///
/// # Panics
///
/// Panics when an append fails, when `values` runs out first, or when the
/// key reaches its own hot target.
async fn fill_to(
    server: &WyrdTestServer,
    client: &wyrd_client::WyrdClient,
    (name, table): (&str, &str),
    values: &[i64],
    goal: usize,
) -> Vec<i64> {
    let target = usize::try_from(HOT_TARGET_BYTES).expect("the hot target fits usize");
    let mut written = 0;
    loop {
        let held = writable_bytes(server, name);
        if held >= goal {
            break;
        }
        let per_row = if written == 0 {
            PRESSURE_ROW_BYTES_GUESS
        } else {
            held.div_ceil(written)
        };
        let rows = ((goal - held) / 2 / per_row).max(16);
        let chunk = values
            .get(written..written + rows)
            .expect("the key has rows left to reach its share");
        append_values(client, table, uuid::Uuid::now_v7(), chunk)
            .await
            .expect("every pressure request is acknowledged");
        written += chunk.len();
        assert!(
            writable_bytes(server, name) < target,
            "a pressure key stays below its own target: {:?}",
            buckets(server, name)
        );
    }
    values[..written].to_vec()
}

/// Writable keys past 7/8 of the pod memtable budget flush largest first,
/// and only as many as bring it back under.
///
/// On one shard with a 1 MiB hot target and a 4 MiB budget, four tables
/// fill to between 8 and 14 sixteenths of the target each by measured
/// writable bytes, the largest second. Every request also adds an audit row;
/// once the outbox settles, the audit log's own writable key is counted too,
/// and the pod holds at most 7/8 of the budget: nothing freezes. A fifth
/// table fills until the pod holds 57/64, with every key still below its
/// own target. The 14-sixteenth key, neither the oldest nor the
/// newest, freezes; the other four stay writable with nothing frozen. Every
/// acknowledged row reads back exactly once.
///
/// # Panics
///
/// Panics when an append or read fails, when a key freezes below 7/8 of the
/// budget, when the largest key never freezes, when any other key freezes
/// with it, or when a table reads back anything but its acknowledged rows.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn memory_pressure_freezes_the_largest_keys_first() {
    let server = start_scribe_server_with_geometry(pressure_geometry()).await;
    let tenant = server.data_tenant_id();
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    let target = usize::try_from(HOT_TARGET_BYTES).expect("the hot target fits usize");
    let budget = 4 * target;
    let mut tables: Vec<(String, String, Vec<i64>)> = Vec::new();
    for (ordinal, sixteenths) in PRESSURE_SIXTEENTHS.iter().enumerate() {
        let name = unique_table(&format!("pressure_{ordinal}"));
        let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
        let values = busy_values(i64::try_from(ordinal).expect("ordinal fits i64"));
        let written = fill_to(
            &server,
            &client,
            (&name, &table),
            &values,
            target / 16 * sixteenths,
        )
        .await;
        tables.push((name, table, written));
    }
    server
        .settle_bifrost_outbox()
        .await
        .expect("every request's audit row reaches Scribe");
    let held = tables
        .iter()
        .flat_map(|(name, _, _)| buckets(&server, name))
        .collect::<Vec<_>>();
    let before = pod_writable_bytes(&server);
    assert!(
        held.iter().all(|bucket| bucket.immutable_bytes == 0) && before <= budget / 8 * 7,
        "below 7/8 of the budget ({before} of {budget} bytes) nothing freezes: {held:?}"
    );

    let name = unique_table("pressure_trigger");
    let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
    let values = busy_values(i64::try_from(tables.len()).expect("ordinal fits i64"));
    let goal = (budget / 64 * PRESSURE_SIXTY_FOURTHS).saturating_sub(before);
    let written = fill_to(&server, &client, (&name, &table), &values, goal).await;
    assert!(
        before + writable_bytes(&server, &name) > budget / 8 * 7,
        "the last pressure key takes the pod past 7/8 of the budget"
    );
    tables.push((name, table, written));

    let largest = &tables[1].0;
    let scribe = server.bifrost_scribe().expect("the server owns a Scribe");
    let deadline = tokio::time::Instant::now() + SETTLE_DEADLINE;
    while buckets(&server, largest)
        .iter()
        .any(|bucket| bucket.writable_bytes > 0)
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the largest key must freeze past 7/8 of the budget: {:?}",
            buckets(&server, largest)
        );
        scribe.check_age(std::time::Instant::now());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    scribe.check_age(std::time::Instant::now());
    for (name, _, _) in tables.iter().filter(|(name, _, _)| name != largest) {
        let held = buckets(&server, name);
        assert!(
            held.iter().any(|bucket| bucket.writable_bytes > 0)
                && held.iter().all(|bucket| bucket.immutable_bytes == 0),
            "a smaller key stays writable once the largest frees enough: {held:?}"
        );
    }

    for (_, table, values) in &tables {
        let mut expected = values.clone();
        expected.sort_unstable();
        assert_eq!(
            sorted_values(&client, table).await,
            expected,
            "{table} reads back exactly its acknowledged rows"
        );
    }
    server.shutdown().await.expect("the server drains cleanly");
}

/// A key flushes on its own dwell, not on another key's.
///
/// On one shard with a [`SHORT_DWELL`] dwell and every size limit far out of
/// reach, an old table writes once and a young table writes [`DWELL_GAP`]
/// later. The old key freezes once its own dwell passes, while the young key,
/// half a dwell younger, stays writable with nothing frozen. Both tables read
/// back exactly their acknowledged rows.
///
/// # Panics
///
/// Panics when an append or read fails, when the old key never freezes, when
/// the young key freezes with it, or when a table reads back anything but its
/// acknowledged rows.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn a_quiet_key_flushes_on_its_own_dwell() {
    let geometry = ScribeGeometry::for_memtable_budget(
        LARGE_BYTES,
        LARGE_BYTES,
        SHORT_DWELL,
        HOT_TARGET_BYTES,
    )
    .expect("the dwell geometry is valid");
    let server = start_scribe_server_with_geometry(geometry).await;
    let tenant = server.data_tenant_id();
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    let (old_name, young_name) = (unique_table("dwell_old"), unique_table("dwell_young"));
    let old = register_table(&server, tenant, BifrostNamespace::Datasets, &old_name).await;
    let young = register_table(&server, tenant, BifrostNamespace::Datasets, &young_name).await;

    let old_rows: Vec<i64> = (0..100).collect();
    append_values(&client, &old, uuid::Uuid::now_v7(), &old_rows)
        .await
        .expect("the old request is acknowledged");
    // The gap is the scenario: the two keys must differ in age.
    tokio::time::sleep(DWELL_GAP).await;
    let young_rows: Vec<i64> = (100..200).collect();
    append_values(&client, &young, uuid::Uuid::now_v7(), &young_rows)
        .await
        .expect("the young request is acknowledged");

    let scribe = server.bifrost_scribe().expect("the server owns a Scribe");
    let deadline = tokio::time::Instant::now() + SETTLE_DEADLINE;
    while writable_bytes(&server, &old_name) > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the old key must flush on its own dwell: {:?}",
            buckets(&server, &old_name)
        );
        scribe.check_age(std::time::Instant::now());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let young_held = buckets(&server, &young_name);
    assert!(
        young_held.iter().any(|bucket| bucket.writable_bytes > 0)
            && young_held.iter().all(|bucket| bucket.immutable_bytes == 0),
        "a key younger than its dwell stays writable: {young_held:?}"
    );

    for (table, rows) in [(&old, old_rows), (&young, young_rows)] {
        assert_eq!(
            sorted_values(&client, table).await,
            rows,
            "{table} reads back exactly its acknowledged rows"
        );
    }
    server.shutdown().await.expect("the server drains cleanly");
}

/// At the full memtable budget a write gets retryable pressure, and its retry
/// is admitted once the pressure flush frees memory.
///
/// On one shard with a 1 MiB hot target and a 4 MiB budget, the case holds
/// pressure seals so nothing relieves the pod while it fills: four tables at
/// 12/16 of the target each, and a fifth with one [`FULL_BUDGET_TRIGGER_ROWS`]
/// request, still below its own target, take the pod to the full budget. The
/// next SDK request is refused with `WYRD_VALA_429_INGEST_BUSY`. Once seals
/// run again, the retry's own refusal requests the pressure seal, and the
/// retry of the same request is admitted. Every acknowledged row reads back
/// exactly once.
///
/// # Panics
///
/// Panics when an append or read fails other than as asserted, when the pod
/// does not reach the full budget, when the request at the full budget is
/// admitted, when its retry is never admitted, or when a table reads back
/// anything but its acknowledged rows.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn the_full_memtable_budget_refuses_writes_until_pressure_frees_memory() {
    let server = start_scribe_server_with_geometry(pressure_geometry()).await;
    let scribe = server.bifrost_scribe().expect("the server owns a Scribe");
    // Audit writes and the lifecycle tick would relieve the pod first.
    scribe.pause_pressure_seals_for_test();
    let tenant = server.data_tenant_id();
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    let target = usize::try_from(HOT_TARGET_BYTES).expect("the hot target fits usize");
    let budget = 4 * target;
    let mut tables: Vec<(String, String, Vec<i64>)> = Vec::new();
    for ordinal in 0..4 {
        let name = unique_table(&format!("full_{ordinal}"));
        let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
        let values = busy_values(ordinal);
        let written = fill_to(
            &server,
            &client,
            (&name, &table),
            &values,
            target / 16 * FULL_BUDGET_SIXTEENTHS,
        )
        .await;
        tables.push((name, table, written));
    }

    let name = unique_table("full_trigger");
    let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
    let values = busy_values(4)[..FULL_BUDGET_TRIGGER_ROWS].to_vec();
    append_values(&client, &table, uuid::Uuid::now_v7(), &values)
        .await
        .expect("a request below the full budget is acknowledged");
    let full = pod_writable_bytes(&server);
    let full_total = pod_memtable_bytes(&server);
    let full_user_total = user_memtable_bytes(&server);
    assert!(
        full >= budget && writable_bytes(&server, &name) < target,
        "one request below its own target fills the budget: {full} of {budget} bytes, {:?}",
        buckets(&server, &name)
    );
    assert_eq!(
        full_total, full,
        "at full pressure with seals paused, combined writable+immutable memory must match writable bytes without hidden immutable overshoot"
    );
    tables.push((name, table, values));

    let (_probe_name, probe_table, probe_rows) = &mut tables[0];
    let extra: Vec<i64> = (0..16).map(|row| -1 - row).collect();
    let batch = uuid::Uuid::now_v7();
    let refused = append_values(&client, probe_table, batch, &extra)
        .await
        .expect_err("a write at the full budget is refused");
    assert_eq!(
        refused.code(),
        INGEST_BUSY,
        "the full budget is retryable pressure: {refused:?}"
    );
    assert_eq!(
        user_memtable_bytes(&server),
        full_user_total,
        "a refused write at full pressure must not increase combined writable+immutable user memory"
    );
    scribe.resume_pressure_seals_for_test();
    let mut peak_user_during_relief = full_user_total;
    until_admitted("the retry after the pressure flush", || {
        peak_user_during_relief = peak_user_during_relief.max(user_memtable_bytes(&server));
        append_values(&client, probe_table, batch, &extra)
    })
    .await;
    let after_admitted_total = pod_memtable_bytes(&server);
    peak_user_during_relief = peak_user_during_relief.max(user_memtable_bytes(&server));
    probe_rows.extend(&extra);

    // Combined writable + immutable ownership must never exceed the full-pressure
    // level during relief (sealing transfers writable bytes to immutable without
    // duplicating or growing user memory) and pod-wide combined memory (including
    // audit) must return within the exact configured ceiling once admission resumes.
    assert!(
        peak_user_during_relief <= full_user_total,
        "combined writable+immutable user memory during relief must never exceed full-pressure level {full_user_total}, observed peak {peak_user_during_relief}"
    );
    assert!(
        after_admitted_total <= budget,
        "combined pod-wide writable+immutable memory after resumed admission must stay within configured ceiling {budget}, observed {after_admitted_total}"
    );

    for (_, table, values) in &tables {
        let mut expected = values.clone();
        expected.sort_unstable();
        assert_eq!(
            sorted_values(&client, table).await,
            expected,
            "{table} reads back exactly its acknowledged rows"
        );
    }

    // Real accounting makes progress through the delivery and retirement
    // lifecycle and counts every accepted custom-dataset row once.
    server
        .flush_bifrost()
        .await
        .expect("usage emissions settle");
    let expected_rows: u64 = tables
        .iter()
        .map(|(_, _, vals)| u64::try_from(vals.len()).expect("row count fits u64"))
        .sum();
    let now = chrono::Utc::now();
    let report = wyrd_client::usage::Usage::connect_with(&client)
        .await
        .expect("usage connects")
        .read(&wyrd_client::usage::UsageQuery {
            from: now - chrono::TimeDelta::days(1),
            to: now,
            granularity: wyrd_client::usage::UsageGranularity::Hour,
        })
        .await
        .expect("usage report reads settled usage_hourly");
    let custom_rows: u64 = report
        .totals
        .iter()
        .filter(|t| t.source == wyrd_client::usage::UsageSource::CustomData)
        .map(|t| t.rows)
        .sum();
    assert_eq!(
        custom_rows, expected_rows,
        "real usage accounting must count accepted rows exactly once under pressure recovery"
    );
    server.shutdown().await.expect("the server drains cleanly");
}
