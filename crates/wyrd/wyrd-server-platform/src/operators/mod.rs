//! Tenant Operator connections control plane and routes.

pub mod routes;
pub mod service;

pub use routes::operator_connections_router;
pub use service::OperatorConnectionControl;
