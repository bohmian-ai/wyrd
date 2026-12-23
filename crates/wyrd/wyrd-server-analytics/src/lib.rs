//! Server-side analytics domain: public query admission and bounded
//! collection, Bifrost HTTP routes, analytics, usage reads, and browser RUM.
//!
//! Server-tier dependencies: [`wyrd_server_foundation`],
//! [`wyrd_server_outbox`], [`wyrd_server_bifrost`], [`wyrd_server_auth`], and
//! [`wyrd_server_http`] only. Must compile without registry, gateway, github,
//! verification, platform, or inbound MCP.

pub mod analytics;
pub mod bifrost;
pub mod mcp_tools;
pub mod observe;
pub mod query;
pub mod rum;
pub mod short_links;
pub mod state;
pub mod usage;

pub use analytics::analytics_router;
pub use bifrost::routes::router as bifrost_router;
pub use observe::observe_router;
pub use query::routes::router as query_router;
pub use rum::rum_router;
pub use short_links::{short_link_cleanup_worker, short_links_router};
pub use state::{AnalyticsState, AnalyticsStateInner};
pub use usage::usage_router;
