//! Postgres-backed plan checks of the accept statements, skipped by the fast
//! lanes.
// raw-query grep allowlist: seeds and explains the verifier execution statements.

use serde_json::Value;
use sqlx::AssertSqlSafe;
use sqlx::types::Json;
use uuid::Uuid;
use wyrd_dev_fixtures::pg::PgFixture;

use super::{
    BINDING_TARGETS_INSTALLED_SQL, BINDING_TARGETS_SQL, KEYED_EXECUTIONS_SQL, LIVE_OCCURRENCES_SQL,
    RUNNABLE_TENANTS_SQL,
};

/// Executions seeded before a plan is read; enough that reading the whole
/// tenant is the plan a row-estimate join picks.
const SEEDED: i32 = 100_000;

/// Analyze `verification_queue` while empty, then insert [`SEEDED`] rows
/// for the fixture's tenant through `insert`, which binds the tenant as
/// `$1`, `principal` as `$2`, and the row count as `$3`. Statistics are
/// left stale, as on a table that filled after its last analyze.
///
/// # Panics
/// Panics when analyzing, seeding, or committing fails.
async fn seed_stale(fixture: &PgFixture, principal: Uuid, insert: &'static str) {
    let superuser = fixture.superuser_pool().expect("superuser pool");
    sqlx::query("ANALYZE wyrd.verification_queue")
        .execute(&superuser)
        .await
        .expect("empty table analyzes");
    let mut seed = superuser.begin().await.expect("seed transaction");
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *seed)
        .await
        .expect("seeding skips foreign keys");
    sqlx::query(insert)
        .bind(fixture.data_tenant_id().as_uuid())
        .bind(principal)
        .bind(SEEDED)
        .execute(&mut *seed)
        .await
        .expect("executions seed");
    seed.commit().await.expect("seed commits");
}

/// Every node of `plan` that reads `verification_queue`, as its node
/// type and index name.
fn execution_reads(plan: &Value) -> Vec<(Value, Value)> {
    let mut reads = Vec::new();
    let mut nodes = vec![&plan[0]["Plan"]];
    while let Some(node) = nodes.pop() {
        if node["Relation Name"] == "verification_queue" {
            reads.push((node["Node Type"].clone(), node["Index Name"].clone()));
        }
        nodes.extend(node["Plans"].as_array().into_iter().flatten());
    }
    assert!(!reads.is_empty(), "the plan reads no executions: {plan}");
    reads
}

/// The idempotency lookup probes `verifier_runs_manual_idempotency` once
/// per key and reads `verification_queue` through nothing else, even
/// when the table was analyzed empty and then filled, so a batch's cost
/// never follows the tenant's execution count.
///
/// # Panics
/// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or
/// the plan reads `verification_queue` other than through that index.
#[tokio::test]
async fn keyed_lookup_probes_the_idempotency_index_however_large_the_tenant() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let principal = Uuid::now_v7();
    seed_stale(
        &fixture,
        principal,
        "INSERT INTO wyrd.verification_queue (
             execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
             origin, sub_principal_id, act_principal_id, authority, status, error,
             max_attempts, created_at, updated_at, settled_at, idempotency_key,
             request_sha256, admission_at)
         SELECT gen_random_uuid(), $1, gen_random_uuid(), '1.0.0', gen_random_uuid(),
                'manual', $2, $2, '{}', 'errored', '{}', 3, now(), now(), now(),
                'key-' || g, '\\x00', now()
           FROM generate_series(1, $3) AS g",
    )
    .await;

    let keys: Vec<String> = (1..=1_000).map(|key| format!("key-{}", key * 50)).collect();
    let principals = vec![principal; keys.len()];
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
        "EXPLAIN (FORMAT JSON) {KEYED_EXECUTIONS_SQL}"
    )))
    .bind(&principals)
    .bind(&principals)
    .bind(&keys)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("lookup explains");

    for (node, index) in execution_reads(&plan) {
        assert!(
            node == "Index Scan" && index == "verifier_runs_manual_idempotency",
            "{node} via {index} in {plan}"
        );
    }
}

/// The runnable-tenant scan reads `verification_queue` only through its
/// claim indexes, never the table or a bitmap of the backlog, so each
/// claim round costs the tenants with work and not the rows queued.
///
/// # Panics
/// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or
/// the plan reads `verification_queue` other than through
/// `verifier_runs_due` or `verifier_runs_leased`.
#[tokio::test]
async fn runnable_scan_walks_the_claim_indexes_however_large_the_backlog() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    seed_stale(
        &fixture,
        Uuid::now_v7(),
        "INSERT INTO wyrd.verification_queue (
             execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
             origin, sub_principal_id, act_principal_id, authority, status,
             max_attempts, next_attempt_at, created_at, updated_at,
             accepted_revision, accepted_digest, admission_at)
         SELECT gen_random_uuid(), $1, gen_random_uuid(), '1.0.0', gen_random_uuid(),
                'manual', $2, $2, '{}', 'pending', 3, now() - g * INTERVAL '1 ms',
                now(), now(), 0, sha256('input'), now()
           FROM generate_series(1, $3) AS g",
    )
    .await;

    let operator = fixture.superuser_pool().expect("superuser pool");
    let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
        "EXPLAIN (FORMAT JSON) {RUNNABLE_TENANTS_SQL}"
    )))
    .fetch_one(&operator)
    .await
    .expect("scan explains");

    for (node, index) in execution_reads(&plan) {
        assert!(
            (node == "Index Only Scan" || node == "Index Scan")
                && matches!(
                    index.as_str(),
                    Some("verifier_runs_due" | "verifier_runs_leased")
                ),
            "{node} via {index} in {plan}"
        );
    }
}

/// Seed 5,000 scheduled bindings sharing [`SEEDED`] executions, half of
/// them one binding's, and return that busiest binding.
///
/// # Panics
/// As [`seed_stale`], or when the busiest binding cannot be read.
async fn seed_bindings(fixture: &PgFixture) -> Uuid {
    seed_stale(
        fixture,
        Uuid::now_v7(),
        "WITH bindings AS (
             INSERT INTO wyrd.verification_bindings (
                 binding_id, data_tenant_id, owner_card_uid, owner_card_kind,
                 subject_occurrence_key, card_uid, verifier_card_uid, trigger_digest,
                 activation, schedule_cron)
             SELECT wyrd.uuid_v7(), $1, wyrd.uuid_v7(), 'Agent', '$owner', wyrd.uuid_v7(),
                    wyrd.uuid_v7(), 'sha256:a', 'schedule', '0 2 * * *'
               FROM generate_series(1, 5000)
             RETURNING binding_id, owner_card_uid, verifier_card_uid, card_uid
         ), numbered AS (SELECT *, row_number() OVER () AS n FROM bindings)
         INSERT INTO wyrd.verification_queue (
             execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
             origin, owner_card_uid, binding_id, trigger_digest, window_start, window_end,
             sub_principal_id, act_principal_id, authority, status, error, max_attempts,
             settled_at, created_at, updated_at, admission_at)
         SELECT wyrd.uuid_v7(), $1, b.verifier_card_uid, '1.0.0', b.card_uid, 'schedule',
                b.owner_card_uid, b.binding_id, 'sha256:a',
                now() + g * INTERVAL '1 minute', now() + (g + 1) * INTERVAL '1 minute',
                $2, $2, '{}', 'errored', '{}', 3, now(), now(), now(), now()
           FROM generate_series(1, $3) AS g
           JOIN numbered b ON b.n = CASE WHEN g % 2 = 0 THEN 1 ELSE 1 + g % 5000 END",
    )
    .await;
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    sqlx::query_scalar(
        "SELECT binding_id FROM wyrd.verification_queue
          GROUP BY binding_id ORDER BY count(*) DESC LIMIT 1",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("busiest binding reads")
}

/// The binding read seeks its binding and its newest execution by index,
/// without a sort or a scan of the binding's history, however many
/// bindings and executions the tenant holds. Once the binding names its
/// latest execution itself, no execution is read at all.
///
/// # Panics
/// Panics when a fixture cannot start, seeding or `EXPLAIN` fails, or a
/// plan sorts or reads either table other than through its index.
#[tokio::test]
async fn binding_status_seeks_its_binding_and_newest_execution() {
    for retirement in [false, true] {
        let (fixture, statement) = if retirement {
            let fixture = PgFixture::start_with_verification_retirement().await;
            (fixture, BINDING_TARGETS_SQL)
        } else {
            (PgFixture::start().await, BINDING_TARGETS_INSTALLED_SQL)
        };
        let fixture = fixture.expect("fixture starts");
        let binding = seed_bindings(&fixture).await;
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let (Json(plan),): (Json<Value>,) =
            sqlx::query_as(AssertSqlSafe(format!("EXPLAIN (FORMAT JSON) {statement}")))
                .bind(binding)
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("binding read explains");

        assert!(!plan.to_string().contains("Sort"), "no sort: {plan}");
        assert!(
            plan.to_string().contains("verification_bindings_pkey"),
            "the binding is read by key: {plan}"
        );
        if retirement {
            assert!(
                !plan.to_string().contains("verification_queue"),
                "no execution is read: {plan}"
            );
            continue;
        }
        for (node, index) in execution_reads(&plan) {
            assert!(
                index == "verifier_executions_by_binding",
                "{node} via {index} in {plan}"
            );
        }
    }
}

/// Finding the live executions of already decided occurrences seeks each
/// one's binding from the instant its window ended, however long the
/// binding's history, without the unique occurrence index.
///
/// # Panics
/// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or
/// the plan sorts or reads a table other than through its index.
#[tokio::test]
async fn decided_occurrences_seek_their_binding_from_the_window_end() {
    let fixture = PgFixture::start_with_verification_retirement()
        .await
        .expect("fixture starts");
    let binding = seed_bindings(&fixture).await;
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let now = chrono::Utc::now();
    let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
        "EXPLAIN (FORMAT JSON) {LIVE_OCCURRENCES_SQL}"
    )))
    .bind(vec![binding; 50])
    .bind(vec![now - chrono::Duration::days(1); 50])
    .bind(vec![now; 50])
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("lookup explains");

    let text = plan.to_string();
    assert!(!text.contains("Sort"), "no sort: {plan}");
    assert!(!text.contains("Seq Scan"), "no scan: {plan}");
    assert!(
        text.contains("created_at >= o.window_end"),
        "the seek starts at the window end: {plan}"
    );
    for (node, index) in execution_reads(&plan) {
        assert!(
            index == "verifier_executions_by_binding",
            "{node} via {index} in {plan}"
        );
    }
}
