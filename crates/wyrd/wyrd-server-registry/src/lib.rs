//! Server-side registry domain: Cards, experiments, and storage inventory
//! services and state-bound HTTP routers.
//!
//! Server-tier dependencies: [`wyrd_server_foundation`],
//! [`wyrd_server_outbox`], [`wyrd_server_bifrost`], [`wyrd_server_auth`],
//! [`wyrd_server_http`], and [`wyrd_server_github`] only. Must compile without
//! analytics, gateway, verification, platform, or inbound MCP.

pub mod cards;
pub mod experiments;
pub mod mcp_tools;
pub mod state;
pub mod storage;

pub use cards::cards_router;
pub use experiments::experiments_router;
pub use state::{RegistryState, RegistryStateInner};
pub use storage::storage_router;
