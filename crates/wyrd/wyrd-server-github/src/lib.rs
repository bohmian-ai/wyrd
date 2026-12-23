//! Server-side GitHub App integration, connection management, repository
//! preflight, webhook/setup/callback routes, pull-request extraction,
//! provider presentation, and code-review cache custody.
//!
//! Server-tier dependencies: [`wyrd_server_foundation`],
//! [`wyrd_server_outbox`], [`wyrd_server_auth`], and [`wyrd_server_http`]
//! only. Must compile without registry or verification.

pub mod app;
pub mod config;
pub mod connections;
pub mod extraction;
pub mod presentation;
pub mod review_cache;
pub mod routes;
pub mod state;

pub use app::{
    AppInstallation, DeliveryFailure, FoundCheckRun, GithubApp, PullRequestBody,
    PullRequestRepository, PullRequestSide, refused, unavailable,
};
pub use config::GithubAppSettings;
pub use connections::{
    GithubConnections, InstallationAccess, SetupRedirect, TRANSACTION_TTL, WebhookDisposition,
    not_configured,
};
pub use extraction::{GithubExtraction, PULL_REQUEST_EXTRACT_VERSION, PullRequestSource};
pub use review_cache::{CodeReviewMetadata, CodeReviewObjects};
pub use routes::{github_router, github_setup_router, github_webhook_router};
pub use state::{
    EditChanges, EventRepository, GithubState, GithubStateInner, PullRequestEvent,
    PullRequestReviewHandler, PullRequestWebhookHandler,
};
