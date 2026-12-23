//! Concrete cheaply cloned state and composition-bound PR submission callbacks
//! for the GitHub integration HTTP surface.

use std::ops::Deref;
use std::sync::Arc;

use axum::extract::FromRef;
use futures_util::future::BoxFuture;
use serde::Deserialize;
use wyrd_server_auth::{AuthHandles, Caller};
use wyrd_server_foundation::{ServerPostgres, ServerTarget};
use wyrd_server_outbox::ScribeOutbox;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::github_connection::{
    GithubPullRequestReviewRequest, GithubPullRequestReviewResponse,
};
use wyrd_spec::ids::IdempotencyKey;
use wyrd_sql::queries::verifier_executions::PullRequestCause;

use crate::app::GithubApp;
use crate::connections::GithubConnections;

/// A `pull_request` webhook body, as far as admission reads it.
#[derive(Debug, Clone, Deserialize)]
pub struct PullRequestEvent {
    /// Event action.
    pub action: String,
    /// The PR number.
    pub number: u64,
    /// The repository the PR targets.
    pub repository: EventRepository,
    /// What an `edited` action changed.
    #[serde(default)]
    pub changes: EditChanges,
}

/// The repository a `pull_request` event names.
#[derive(Debug, Clone, Deserialize)]
pub struct EventRepository {
    /// Stable repository id.
    pub id: u64,
}

/// The changed fields of an `edited` action.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct EditChanges {
    /// Present when the base branch changed.
    pub base: Option<serde_json::Value>,
}

impl PullRequestEvent {
    /// The admission cause of an event that can change what the PR's
    /// current source is: open, reopen, ready for review, a new head, a
    /// base change, draft conversion, or close. `None` for metadata-only
    /// edits, labels, assignments and reviews, which cannot.
    #[must_use]
    pub fn cause(&self) -> Option<PullRequestCause> {
        Some(match self.action.as_str() {
            "opened" => PullRequestCause::Opened,
            "reopened" => PullRequestCause::Reopened,
            "ready_for_review" => PullRequestCause::ReadyForReview,
            "synchronize" => PullRequestCause::Synchronize,
            "converted_to_draft" => PullRequestCause::ConvertedToDraft,
            "closed" => PullRequestCause::Closed,
            "edited" if self.changes.base.is_some() => PullRequestCause::Edited,
            _ => return None,
        })
    }
}

/// Composition-bound callback that admits one signature-verified `pull_request`
/// webhook delivery into verification without `wyrd-server-github` depending on
/// verification.
pub type PullRequestWebhookHandler = Arc<
    dyn Fn(
            Arc<GithubApp>,
            DataTenantId,
            i64,
            String,
            PullRequestEvent,
        ) -> BoxFuture<'static, Result<(), WyrdError>>
        + Send
        + Sync,
>;

/// Composition-bound callback that admits one explicit fresh-review request
/// into verification without `wyrd-server-github` depending on verification.
pub type PullRequestReviewHandler = Arc<
    dyn Fn(
            Caller,
            GithubPullRequestReviewRequest,
            IdempotencyKey,
        ) -> BoxFuture<'static, Result<GithubPullRequestReviewResponse, WyrdError>>
        + Send
        + Sync,
>;

/// Shared handles for the GitHub integration routes.
///
/// Cloning is one `Arc` reference-count increment.
#[derive(Clone)]
pub struct GithubState(Arc<GithubStateInner>);

impl Deref for GithubState {
    type Target = GithubStateInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Process-wide handles and bound PR submission callbacks consumed by GitHub
/// HTTP routes.
pub struct GithubStateInner {
    /// Pooled PostgreSQL access.
    pub postgres: Arc<ServerPostgres>,
    /// The process authentication bundle, shared with every other domain.
    pub auth: AuthHandles,
    /// Shared Scribe outbox for audit staging.
    pub scribe_outbox: Arc<ScribeOutbox>,
    /// Configured GitHub App; `None` when not configured.
    pub github: Option<Arc<GithubApp>>,
    /// Configured server target role.
    pub role: ServerTarget,
    /// Bound submission handler for accepted `pull_request` webhook events.
    pub pull_request_webhook: PullRequestWebhookHandler,
    /// Bound submission handler for explicit PR review requests.
    pub pull_request_review: PullRequestReviewHandler,
}

impl GithubState {
    /// Wrap existing process-wide handles and submission callbacks in a shared
    /// [`GithubState`].
    #[must_use]
    pub fn new(inner: GithubStateInner) -> Self {
        Self(Arc::new(inner))
    }

    /// Borrow a [`GithubConnections`] service over this state's handles.
    #[must_use]
    pub fn connections(&self) -> GithubConnections<'_> {
        GithubConnections::new(
            &self.postgres,
            &self.auth,
            &self.scribe_outbox,
            self.github.as_deref(),
            self.role,
        )
    }
}

impl FromRef<GithubState> for AuthHandles {
    /// Share the authentication bundle bound at composition.
    fn from_ref(state: &GithubState) -> Self {
        state.auth.clone()
    }
}
