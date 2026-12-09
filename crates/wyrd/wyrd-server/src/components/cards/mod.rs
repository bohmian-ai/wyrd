//! Card declaration HTTP surface and its server-owned orchestration.

pub(crate) mod lookup;
mod mapping;
pub(crate) mod reconciler;
mod resolve;
pub(crate) mod routes;
pub(crate) mod service;

pub use routes::cards_router;
