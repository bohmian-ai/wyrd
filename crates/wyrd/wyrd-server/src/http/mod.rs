//! Cross-feature HTTP router composition, OpenAPI, OTLP ingress, and SPA host.

pub mod openapi;
pub mod otlp;
pub mod router;
pub mod spa;

pub use router::build_router;
