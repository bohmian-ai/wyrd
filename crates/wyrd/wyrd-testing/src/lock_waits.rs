//! Proof that reads run together: hold a table exclusively and watch which
//! readers wait for it at the same instant. A read that waits for a sibling
//! never waits beside it.

use std::time::Duration;

use crate::WyrdTestServer;

/// The table every Oracle read cut waits at.
pub const READ_CUT: &str = "vala.bifrost_table_publication_revisions";

/// Holds an exclusive lock on `tables`, so any read of one waits for it.
///
/// # Panics
/// Panics when the lock cannot be taken.
pub async fn hold(
    pool: &sqlx::PgPool,
    tables: &[&str],
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut lock = pool.begin().await.expect("the lock transaction begins");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "LOCK TABLE {} IN ACCESS EXCLUSIVE MODE",
        tables.join(", ")
    )))
    .execute(&mut *lock)
    .await
    .expect("the tables lock");
    lock
}

/// Waits until `readers` backends wait to read `tables`, one per table when
/// there are several, all at the same instant.
///
/// # Panics
/// Panics when they never wait together, as reads issued one after another
/// do not.
pub async fn await_waiting_readers(pool: &sqlx::PgPool, tables: &[&str], readers: i64) {
    let mut waiting = (0, 0);
    for _ in 0..200 {
        waiting = sqlx::query_as(
            "SELECT count(DISTINCT pid), count(DISTINCT relation) FROM pg_locks \
              WHERE NOT granted AND mode = 'AccessShareLock' \
                AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                AND relation = ANY($1::text[]::regclass[])",
        )
        .bind(tables)
        .fetch_one(pool)
        .await
        .expect("lock waiters read");
        if waiting.0 >= readers && waiting.1 == i64::try_from(tables.len()).expect("a count") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{readers} reads of {tables:?} never waited together, only {waiting:?}");
}

/// Connects a pool that can hold two locks while a third connection watches
/// their waiters.
///
/// # Panics
/// Panics when the fixture database refuses the connections.
pub async fn lock_pool(server: &WyrdTestServer) -> sqlx::PgPool {
    let fixture = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool");
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(3)
        .connect_with((*fixture.connect_options()).clone())
        .await
        .expect("the lock pool connects")
}

/// Makes every node forget its read cuts, so the next query reads one at
/// [`READ_CUT`].
///
/// # Panics
/// Panics when the notification cannot be sent.
pub async fn forget_read_cuts(pool: &sqlx::PgPool) {
    sqlx::query("SELECT pg_notify('bifrost_cut', '')")
        .execute(pool)
        .await
        .expect("the cut caches reset");
    tokio::time::sleep(Duration::from_millis(500)).await;
}
