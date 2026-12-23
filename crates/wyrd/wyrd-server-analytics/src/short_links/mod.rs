//! Tenant-scoped investigation short links.

/// HTTP routes for creating and resolving short links.
pub mod routes;
/// Short-link authorization, persistence, and bounded background cleanup.
pub mod service;

pub use routes::short_links_router;
pub use service::{DEFAULT_CLEANUP_BATCH_SIZE, short_link_cleanup_worker};
