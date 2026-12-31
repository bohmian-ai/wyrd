//! HTTP registration of tenant gateway administration and the handlers each
//! gateway workflow owns.
//!
//! [`gateway_router`] registers the administration and payload-object routes;
//! [`super::ingress::gateway_ingress_router`] registers the public
//! `OpenAI`-compatible handlers re-exported here.

use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::state::GatewayState;
use wyrd_server_http::WyrdErrorResponse;

mod administration;
mod batches;
mod body;
mod inference;
mod media;
mod models;
mod payloads;

pub use administration::*;
pub use batches::*;
pub use body::{JsonBody, usage_bound};
pub(crate) use body::{openai_error, relay, token_bound, typed_body};
pub(crate) use inference::PUBLIC_CALL_TIMEOUT;
pub use inference::*;
pub use media::*;
pub use models::*;
pub use payloads::*;

/// Handler result carrying a stable Wyrd error.
type GatewayResult<T> = Result<T, WyrdErrorResponse>;

/// Builds the tenant gateway administration and payload-object routes for the
/// `/v1` group; inference routes authenticate through
/// [`super::ingress::gateway_ingress_router`].
pub fn gateway_router(state: GatewayState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(gateway_payload_object))
        .routes(routes!(list_credentials))
        .routes(routes!(put_credential, get_credential, delete_credential))
        .routes(routes!(revoke_credential))
        .routes(routes!(renew_credential_encryption))
        .routes(routes!(list_deployments, apply_deployments))
        .routes(routes!(put_deployment, get_deployment, delete_deployment))
        .routes(routes!(put_fallback, get_fallback, delete_fallback))
        .routes(routes!(put_governance, get_governance, delete_governance))
        .routes(routes!(put_capture, get_capture))
        .routes(routes!(get_status))
        .routes(routes!(patch_governance))
        .routes(routes!(add_price))
        .routes(routes!(retire_price))
        .routes(routes!(overview_view))
        .routes(routes!(deployments_view))
        .routes(routes!(controls_view))
        .routes(routes!(pricing_view))
        .routes(routes!(credential_inventory))
        .routes(routes!(usage_summary))
        .routes(routes!(usage_models))
        .with_state(state)
}
