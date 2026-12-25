//! Tenant Operator connections and notification destinations control plane and
//! routes.

pub mod destinations;
pub mod routes;
pub mod service;

pub use routes::operator_connections_router;
pub use service::OperatorConnectionControl;
