//! Waits that run the production runtime until its work settles.

use std::collections::BTreeMap;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use wyrd_client::WyrdClient;
use wyrd_client::verify::Execution;
use wyrd_server_verification::VerificationRuntime;
use wyrd_spec::ids::ExecutionId;
use wyrd_testing::WyrdTestServer;
use wyrd_testing::verification::{ExecutionRow, VerificationFixture};

use super::{ServerJourneyError, WAIT};

/// The source slots `conversation-verifier` declares.
const SESSION_SLOTS: [&str; 2] = ["answered", "turns"];

/// Run the production runtime on `server` until every execution the tenant
/// holds is settled, `ready` accepts them and each is published, and return
/// what `ready` yields.
///
/// `ready` sees only fully settled rows, oldest first, and returns `None` to
/// keep the runtime going. Whether or not that succeeds, the runtime is then
/// cancelled and its task joined; a task still running after [`WAIT`] is
/// aborted and reaped.
///
/// # Errors
/// Returns the runtime's composition error, or the fixture, `ready`, or
/// timeout error that ended the wait. A runtime that panicked or outlasted
/// its shutdown is returned only when the wait itself succeeded, and logged
/// otherwise.
pub(super) async fn settle_until<T>(
    server: &WyrdTestServer,
    seed: &VerificationFixture,
    ready: impl AsyncFn(&[(ExecutionId, ExecutionRow)]) -> Result<Option<T>, ServerJourneyError>,
) -> Result<T, ServerJourneyError> {
    let runtime = VerificationRuntime::builder(server.state().verification_state())
        .build()
        .ok_or("the runtime did not compose")?;
    let stop = CancellationToken::new();
    let mut task = tokio::spawn(runtime.run(stop.clone()));
    let deadline = tokio::time::Instant::now() + WAIT;
    let settled = async {
        loop {
            let mut rows = Vec::new();
            for execution in seed.executions().await? {
                rows.push((execution, seed.execution(execution).await?));
            }
            if rows
                .iter()
                .all(|(_, row)| !["pending", "running", "retrying"].contains(&row.status.as_str()))
                && let Some(settled) = ready(&rows).await?
            {
                server.await_executions_published().await?;
                return Ok(settled);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("the expected executions never settled: {rows:?}").into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    .await;
    stop.cancel();
    let stopped = tokio::time::timeout(WAIT, &mut task).await;
    if stopped.is_err() {
        task.abort();
        let _ = task.await;
    }
    match settled {
        Ok(settled) => {
            stopped??;
            Ok(settled)
        }
        Err(error) => {
            if !matches!(stopped, Ok(Ok(()))) {
                tracing::error!(?stopped, "the runtime also failed to stop");
            }
            Err(error)
        }
    }
}

/// Run the production runtime until every group of `turns` has a settled
/// session execution covering all its turns in every one of
/// [`SESSION_SLOTS`], and return the latest per group.
///
/// A group whose quiet period ends before its last turn is judged runs on
/// partial evidence and again once the later results land, so the number of
/// executions does not say when every session is whole.
///
/// # Errors
/// Returns the runtime, fixture, status, or timeout error.
pub(super) async fn settled_sessions(
    server: &WyrdTestServer,
    seed: &VerificationFixture,
    admin: &WyrdClient,
    turns: &BTreeMap<&str, Vec<ExecutionId>>,
) -> Result<BTreeMap<String, ExecutionId>, ServerJourneyError> {
    settle_until(server, seed, async |rows| {
        let mut sessions = BTreeMap::new();
        for (execution, _) in rows {
            if turns.values().any(|own| own.contains(execution)) {
                continue;
            }
            let state = Execution::connect_with(*execution, admin)
                .await?
                .status()
                .await?;
            if let (Some(group), Some(snapshot)) = (state.group_id, state.group)
                && let Some(own) = turns.get(group.as_str())
                && snapshot.sources.len() == SESSION_SLOTS.len()
                && snapshot.sources.iter().all(|(slot, source)| {
                    SESSION_SLOTS.contains(&slot.as_str())
                        && own.iter().all(|turn| source.execution_ids.contains(turn))
                })
            {
                sessions.insert(group.to_string(), *execution);
            }
        }
        Ok((sessions.len() == turns.len()).then_some(sessions))
    })
    .await
}
