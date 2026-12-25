//! Object-storage measurement and budget exhaustion of the fixture tenant.

use serde_json::json;
use wyrd_testing::WyrdTestServer;

/// Runs the hourly storage reconciliation of the fixture tenant now, so its
/// budgets are judged against the bytes it stores at this moment.
///
/// # Panics
/// Panics when the reconciliation fails.
pub(super) async fn measure_storage(server: &WyrdTestServer) {
    let now = chrono::Utc::now();
    let hour =
        chrono::DurationRound::duration_trunc(now, chrono::TimeDelta::hours(1)).unwrap_or(now);
    wyrd_server_registry::storage::reconciler::StorageReconciler::new(
        server.state().registry().clone(),
        server.operator_pool(),
    )
    .reconcile_tenant(server.data_tenant_id(), hour, now)
    .await
    .expect("the storage reconciler measures the tenant");
}

/// Sets the fixture tenant's own object-storage budget, with
/// `on_exhaustion`, to 10 bytes and publishes 10 measured bytes, exhausting
/// it.
///
/// # Panics
/// Panics when the usage cannot be published.
pub(super) async fn exhaust_object_storage(server: &WyrdTestServer, on_exhaustion: &str) {
    let state = server.state();
    let rules = json!({ "object_storage": { "bytes": 10, "on_exhaustion": on_exhaustion } });
    state
        .tenant_policies
        .set_usage_for_test(
            &state.postgres,
            server.data_tenant_id(),
            &serde_json::from_value(rules).expect("valid resource rules"),
            10,
        )
        .await;
}
