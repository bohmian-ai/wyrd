//! Storage HTTP adapters and hourly storage reconciler.

pub mod coverage;
pub mod inventory;
mod lifetimes;
pub mod reconciler;
pub mod routes;

pub use routes::storage_router;
