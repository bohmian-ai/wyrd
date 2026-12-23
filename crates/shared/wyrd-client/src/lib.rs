//! The shared Wyrd client: the sole SDK-facing Rust client surface.
//!
//! This crate owns client transport configuration, credential resolution,
//! authentication, and the composed client capabilities — [`cards::Cards`],
//! [`storage::WyrdStorageClient`], [`state::WyrdState`], and [`Bifrost`] —
//! that the Rust, Python, and TypeScript SDKs project. Durable shared
//! security refs live in `wyrd-spec`.

#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]

/// Saved queries, charts and dashboards.
pub mod analytics;
pub mod auth;
mod authoring;
pub mod bifrost;
pub mod cards;
pub mod client;
pub mod config;
pub(crate) mod credentials_file;
pub mod environment;
pub mod error;
/// Experiment tracking: Run lifecycle, bounded recording, and reads.
pub mod experiments;
pub mod gateway_admin;
pub mod gateway_credential;
/// Tenant GitHub connection: connect, read and disconnect the deployment's App.
pub mod github;
pub mod global_config;
pub mod observe;
pub mod operator_connections;
pub mod platform;
pub mod principals;
pub mod rum;
pub mod saved_login;
pub mod state;
pub mod storage;
pub mod transport;
pub mod usage;
pub mod verify;

pub use analytics::Analytics;
pub use bifrost::{Bifrost, BulkLoadOptions, BulkLoadReceipt, QueueConfig};
pub use client::WyrdClient;
pub use experiments::Experiments;
pub use gateway_admin::Gateway;
pub use github::GithubConnection;
pub use global_config::GlobalConfig;
pub use operator_connections::OperatorConnections;
pub use platform::Platform;
pub use principals::Principals;
pub use rum::Rum;
pub use usage::Usage;
pub use verify::Evidence;
