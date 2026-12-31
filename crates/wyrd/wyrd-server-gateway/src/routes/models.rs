//! The `OpenAI`-compatible model list.

use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use wyrd_spec::gateway::openai::{GatewayModel, GatewayModelList, OpenAiErrorEnvelope};

use super::body::openai_error;
use crate::invocation::GatewayInvocation;
use crate::state::GatewayState;
use wyrd_server_http::WyrdErrorResponse;

#[utoipa::path(
    get,
    path = "/v1/models",
    responses(
        (status = 200, description = "OpenAI model list of the exact `<provider>/<model>` projections configured for the tenant that the caller may invoke", body = GatewayModelList),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, or configuration is unavailable, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `GET /v1/models`: the `OpenAI` model list of exact projections configured
/// for the caller's tenant and visible to the caller.
///
/// Each entry's `owned_by` is its provider; `created` is `0` because the
/// gateway records no provider release time. Failures render as the `OpenAI`
/// error envelope.
#[tracing::instrument(skip_all, fields(operation = "gateway.models.list"))]
pub async fn models(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
) -> Response {
    let listed = match caller {
        Ok(caller) => GatewayInvocation::new(&state).models(&caller).await,
        Err(WyrdErrorResponse(error)) => Err(error),
    };
    match listed {
        Ok(models) => Json(GatewayModelList {
            object: "list".to_owned(),
            data: models
                .iter()
                .map(|model| GatewayModel {
                    id: model.to_string(),
                    object: "model".to_owned(),
                    created: 0,
                    owned_by: model.deployment.as_str().to_owned(),
                })
                .collect(),
        })
        .into_response(),
        Err(error) => openai_error(&error),
    }
}
