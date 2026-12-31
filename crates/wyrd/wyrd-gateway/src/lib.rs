//! In-process governed inference component of `wyrd-server`.
//!
//! `wyrd-server` authenticates the caller, authorizes the exact models, admits
//! the call against tenant limits and budgets, and owns every durable write.
//! It then hands this crate an immutable [`GatewayTenantSnapshot`] and a
//! [`CallPlan`]; [`GatewayEngine::execute`] resolves credentials per attempt,
//! walks the deterministic deployment order and fallback candidates under the
//! caller's deadline and cancellation, and returns attributable attempt
//! evidence for server accounting.
//!
//! The crate never queries Postgres, never authenticates, and exposes no
//! listener: it is a Rust API consumed only inside `wyrd-server`.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

mod adapter;
mod capabilities;
mod charges;
mod credential;
mod engine;
mod health;
mod managed;
mod pricing;
mod protocols;
mod providers;
mod request;
mod routing;
#[cfg(any(test, feature = "test-support"))]
mod scripted;
mod snapshot;
mod vault;

pub use adapter::HttpProviderDispatch;
pub use charges::{CycleCharges, ingress_overage, prorate};
pub use credential::{CredentialError, CredentialResolver, ProviderSecret};
pub use engine::{
    AttemptRecord, AttemptResult, AttemptUsage, CallExecution, CallInput, EventStream,
    ExecutionTiming, FailureClass, Frame, GatewayEngine, JsonAnswer, ProviderAttempt,
    ProviderRefusal, ResponseBody, ResponseCapture, StreamAborted, StreamEnd, outcome_error_code,
    outcome_name,
};
pub use health::DeploymentHealth;
pub use managed::ManagedSecretBinding;
pub use pricing::{
    GatewayCost, PRICE_CATALOG_SOURCE, PriceBook, PriceCatalog, PriceCatalogError, PricedModel,
    PricingContext,
};
pub use protocols::anthropic::{AnthropicBetas, anthropic_error_body};
pub use protocols::google::google_error_body;
pub use protocols::openai::batch::{BATCH_ENDPOINTS, BatchAction, BatchInput};
pub use protocols::openai::media::MediaRequest;
pub use protocols::openai::openai_error_body;
pub use protocols::{IngressDialect, UnsupportedRequest};
pub use providers::BuiltinEndpoints;
pub use request::RequestJson;
pub use routing::{CallPlan, PlannedCandidate};
#[cfg(any(test, feature = "test-support"))]
pub use scripted::{Scripted, Step};
pub use skald_providers::{MediaAnswer, OpenAiMediaRoute, UploadContent, UploadFile};
pub use snapshot::{
    CredentialAssignment, GatewayCredentialSnapshot, GatewayCredentialSource,
    GatewayTenantSnapshot, ManagedSecretPreparation, PreparedDeployment,
};
pub use vault::VaultBackend;
