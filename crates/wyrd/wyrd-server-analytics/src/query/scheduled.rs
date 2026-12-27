//! Authenticated server-side scheduled query caller.

use std::pin::pin;
use std::sync::Arc;

use arrow::record_batch::RecordBatch;
use tokio_util::sync::CancellationToken;
use wyrd_server_auth::Caller;
use wyrd_server_bifrost::{AuthorizedQueryRunner, ScheduledQueryOutcome};
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::api::BifrostQueryRequest;

use crate::state::AnalyticsState;

/// Server-side caller that runs one statement through public query admission
/// as a verified [`Caller`] and settles the returned stream through
/// [`AuthorizedQueryRunner`].
///
/// Already-authorized callers (SYSTEM reads, internal inventory, telemetry,
/// and verification workers) construct [`AuthorizedQueryRunner`] directly.
pub struct ScheduledQueryCaller {
    /// Shared analytics state owning public query admission and Bifrost.
    state: AnalyticsState,
    /// Verified caller whose statements pass public query admission.
    caller: Caller,
    /// Bound Bifrost runner owning cancellable open, fault hooks, and settlement.
    runner: AuthorizedQueryRunner,
}

impl ScheduledQueryCaller {
    /// Binds one verified caller whose statements pass public query admission.
    ///
    /// The Oracle context is derived from `caller` exactly as the public query
    /// service derives it, so the settlement this owner performs names the
    /// same tenant and request as the admitted stream.
    ///
    /// # Errors
    ///
    /// Returns the tenant invariant error when the principal and caller tenant
    /// disagree or name the system owner.
    pub fn authenticated(
        state: AnalyticsState,
        caller: Caller,
        cancellation: CancellationToken,
    ) -> Result<Self, WyrdError> {
        let context = caller.query_context(None)?;
        let runner = AuthorizedQueryRunner::new(Arc::clone(&state.bifrost), context, cancellation);
        Ok(Self {
            state,
            caller,
            runner,
        })
    }

    /// Runs and settles one statement through the ordinary public query entry.
    ///
    /// # Errors
    ///
    /// Returns `RunningQueryControlUnavailable` when this process has no query
    /// controls, the stable pre-stream admission or query error (an object
    /// denial is staged for audit first), a frame or Arrow decode error,
    /// [`WyrdError`] for a failed terminal, unconfirmed lifecycle routing, and
    /// a protocol error when the stream ended without a terminal frame.
    ///
    /// # Cancellation
    ///
    /// Cancelling the bound token while the stream is still opening cancels
    /// the query at its owner and still awaits the open; cancelling it
    /// afterwards cancels the live stream. Either way the run returns
    /// [`wyrd_spec::vala::error::BifrostError::QueryStreamIncomplete`].
    pub async fn run(
        &self,
        request: BifrostQueryRequest,
    ) -> Result<ScheduledQueryOutcome, WyrdError> {
        self.run_with(request, |_| Ok(())).await
    }

    /// Runs and settles one statement, handing each decoded batch to `on_batch`.
    ///
    /// Batches arrive in stream order and are not retained, so a caller that
    /// folds them keeps only its own state. A batch `on_batch` refuses ends
    /// consumption and settles the stream like any other failure.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::run`], and the error `on_batch` returned.
    ///
    /// # Cancellation
    ///
    /// Behaves as [`Self::run`].
    pub async fn run_with<F>(
        &self,
        request: BifrostQueryRequest,
        mut on_batch: F,
    ) -> Result<ScheduledQueryOutcome, WyrdError>
    where
        F: FnMut(RecordBatch) -> Result<(), WyrdError>,
    {
        let requested_deadline_ms = request.deadline_ms;
        let open = pin!(super::service::stream_query(
            self.state.clone(),
            self.caller.clone(),
            request,
            None,
        ));
        self.runner
            .open_and_settle(
                requested_deadline_ms,
                open,
                |_| Ok(()),
                |batch| std::future::ready(on_batch(batch)),
            )
            .await
    }
}
