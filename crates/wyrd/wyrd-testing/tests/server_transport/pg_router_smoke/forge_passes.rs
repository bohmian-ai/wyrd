//! Bounded triggers and waits for the Forge scheduler passes and role
//! readiness the router smoke suite drives.

use wyrd_testing::WyrdTestServer;

/// Diagnostic ceiling for one Forge role transition.
///
/// Every transition this matrix drives is caused by an explicit scheduler pass,
/// worker run, or durable seed, so the wait is a deadlock detector rather than a
/// schedule. It is deliberately far shorter than the production scheduler
/// interval: a wait that could absorb one natural wake would let a missing
/// trigger pass as a slow success.
pub(super) const FORGE_READINESS_CEILING: std::time::Duration = std::time::Duration::from_secs(15);

/// Drives exactly one production Forge scheduler pass and returns when it ends.
///
/// The scheduler is passive between wakes, so every coordinator transition in
/// this matrix is caused here rather than waited for. Completion is read from
/// the production pass counter, which advances whether the pass planned,
/// stood by, overflowed, or rolled back, so the caller may assert the resulting
/// readiness bit immediately instead of polling it.
///
/// # Panics
///
/// Panics when the requested pass does not complete within
/// [`FORGE_READINESS_CEILING`], which means the scheduler loop is not running or
/// is wedged rather than merely unready.
pub(super) async fn drive_scheduler_pass(server: &WyrdTestServer, label: &str) {
    drive_forge_pass(
        server,
        label,
        WyrdTestServer::request_forge_scheduler_pass_for_test,
    )
    .await;
}

/// Requests one leader maintenance pass and waits until the timer loop returns.
///
/// Maintenance runs manifest rewrite, expiry, and cleanup apart from the
/// heartbeat, so it publishes no readiness of its own; the caller drives a
/// heartbeat pass afterwards to observe the coordinator bit.
///
/// # Panics
///
/// Panics when the requested pass does not complete within
/// [`FORGE_READINESS_CEILING`].
pub(super) async fn drive_maintenance_pass(server: &WyrdTestServer, label: &str) {
    drive_forge_pass(
        server,
        label,
        WyrdTestServer::request_forge_maintenance_pass_for_test,
    )
    .await;
}

/// Issues one test-trigger request and waits for the pass counter to advance.
///
/// Both the heartbeat and maintenance loops count a returned pass on the same
/// trigger, so one bounded wait serves either request.
///
/// # Panics
///
/// Panics when the requested pass does not complete within
/// [`FORGE_READINESS_CEILING`], which means the loop is not running or is
/// wedged rather than merely unready.
async fn drive_forge_pass(server: &WyrdTestServer, label: &str, request: fn(&WyrdTestServer)) {
    let before = server.completed_forge_scheduler_passes_for_test();
    request(server);
    tokio::time::timeout(
        FORGE_READINESS_CEILING,
        server.wait_for_forge_scheduler_passes_for_test(before + 1),
    )
    .await
    .unwrap_or_else(|_| {
        let ready = server.state().forge().expect("Forge role").coordinator_readiness().is_ready();
        let completed = server.completed_forge_scheduler_passes_for_test();
        server.state().shutdown_token.cancel();
        panic!("{label}: scheduler timed out; ready={ready}, completed passes={completed}, requested={}", before + 1)
    });
}

/// Waits for the maintenance pass the coordinator runs as soon as it starts.
///
/// The leader maintenance timer's first tick is immediate, so a test that
/// drives its own passes must observe the boot pass first; otherwise the next
/// pass it drives is the boot pass still in flight, and its assertions describe
/// a pass that ran before the test finished arranging the world.
///
/// # Panics
///
/// Panics when the boot pass does not complete within the readiness budget.
pub(super) async fn await_boot_scheduler_pass(server: &WyrdTestServer, label: &str) {
    tokio::time::timeout(
        FORGE_READINESS_CEILING,
        server.wait_for_forge_scheduler_passes_for_test(1),
    )
    .await
    .unwrap_or_else(|_| {
        server.state().shutdown_token.cancel();
        panic!("{label}: the coordinator's boot planning pass never completed");
    });
}

/// Polls one Forge role bit until it reaches `expected`.
///
/// The composed in-process server does not run the background readiness loop,
/// so the contract is observed at the same shared bit `/readyz` reads.
///
/// # Panics
///
/// Panics when the bit never reaches `expected` within the budget.
pub(super) async fn await_forge_role(
    server: &WyrdTestServer,
    expected: bool,
    select: fn(&wyrd_server_bifrost::Forge) -> bifrost_oracle::forge::ForgeRoleReadiness,
    label: &str,
) {
    let readiness = select(server.state().forge().expect("Forge role"));
    if tokio::time::timeout(FORGE_READINESS_CEILING, async {
        while readiness.is_ready() != expected {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .is_err()
    {
        let ready = readiness.is_ready();
        server.state().shutdown_token.cancel();
        panic!(
            "{label}: expected ready={expected}, last ready={ready}, completed passes={}",
            server.completed_forge_scheduler_passes_for_test()
        );
    }
}

/// Waits until a promotion-debt read is blocked on a table lock.
///
/// # Panics
///
/// Panics when no such read blocks within the readiness budget.
pub(super) async fn await_blocked_debt_read(pool: &sqlx::PgPool) {
    tokio::time::timeout(FORGE_READINESS_CEILING, async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE wait_event_type='Lock' \
             AND query LIKE 'SELECT DISTINCT data_tenant_id,namespace,table_name FROM vala.file_list%')",
        )
        .fetch_one(pool)
        .await
        .expect("read blocked statements")
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the leader's debt read blocks");
}
