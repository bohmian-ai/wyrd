//! Experiment tracking: Runs of an Experiment, what they record, and the
//! reads that compare them.
//!
//! [`service::Tracking`] owns the behavior, [`routes`] adapts it to HTTP, and
//! [`history`] projects records into and out of the `bifrost.experiments`
//! tables.

mod history;
pub mod routes;
pub mod service;

pub use routes::experiments_router;

/// Whether Bifrost shows a revision of `run`, read by the production history
/// reader under `authority` instead of the one it resolves for itself.
///
/// # Errors
/// Returns the history read's own error, including Oracle's refusal of a table
/// `authority` does not grant.
#[cfg(any(test, feature = "test-support"))]
pub async fn run_recorded_under(
    state: &crate::RegistryState,
    authority: wyrd_server_auth::SystemReadAuthority,
    run: uuid::Uuid,
) -> Result<bool, wyrd_spec::error::WyrdError> {
    let recorded = history::HistoryReader::reading_with(state, authority)
        .recorded(&[run])
        .await?;
    Ok(!recorded.is_empty())
}
