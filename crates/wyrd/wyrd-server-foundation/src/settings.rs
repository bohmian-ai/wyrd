//! Scalar startup settings, request-shaping limits, shared worker handles, and
//! lifecycle-neutral error helpers.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use wyrd_spec::error::WyrdError;

use crate::target::{DeploymentProfile, ServerTarget};

/// One named long-lived task an engine registers with the process supervisor at
/// startup; it runs until the shutdown token it was built with is cancelled.
pub type EngineWorker = (
    &'static str,
    Pin<Box<dyn Future<Output = ()> + Send + 'static>>,
);

/// Redact database failures at the public registry boundary.
///
/// Card registration surfaces a stable `WYRD_REGISTRY_*` unavailability error
/// rather than leaking driver or schema detail to the caller; the original
/// failure stays in the server log.
pub fn registry_db_error(error: impl std::fmt::Display) -> WyrdError {
    tracing::error!(%error, "card registration database operation failed");
    WyrdError::registry_unavailable("card registry unavailable")
}

/// Runtime-ready limits derived from config.
#[derive(Debug, Clone, Copy)]
pub struct LimitsConfig {
    /// Maximum allowed request body size in bytes.
    pub body_bytes: usize,
    /// Maximum streamed Audio transcription or translation upload in bytes.
    pub audio_upload_bytes: usize,
    /// Per-request processing timeout.
    pub timeout: Duration,
    /// Maximum in-flight concurrent requests.
    pub concurrency: usize,
}

impl Default for LimitsConfig {
    /// Production request limits used when configuration supplies none: 1 MiB
    /// bodies, 25 MiB audio uploads, a 30 s timeout, and 1024 concurrent
    /// requests.
    fn default() -> Self {
        Self {
            body_bytes: 1_048_576,
            audio_upload_bytes: 26_214_400,
            timeout: Duration::from_secs(30),
            concurrency: 1024,
        }
    }
}

/// Scalar values the server runs under, fixed at startup.
///
/// Owner-dependent production validation (`validate_production_settings`) stays
/// at the composition root because it inspects composed `Bifrost` and
/// `ServerAuth` handles.
#[derive(Debug, Clone, Copy)]
pub struct ServerSettings {
    /// Deployment posture (Development / Production) locked at boot.
    pub deployment_profile: DeploymentProfile,
    /// Closed process target derived from `WYRD_TARGET`.
    pub role: ServerTarget,
    /// Request-shaping limits for the router middleware stack.
    pub limits: LimitsConfig,
    /// How long an executed query profile stays reopenable from history.
    pub query_profile_retention: Duration,
}

/// Errors raised when validating an assembled production server state.
#[derive(Debug, thiserror::Error)]
pub enum ProductionValidationError {
    /// Token verifier is absent in a production build.
    #[error("auth.token_verifier is None in a production build; auth-plan boot must install it")]
    MissingTokenVerifier,
    /// The private Oracle peer was not constructed from verified production dependencies.
    #[error("oracle_peer is None in a production build; Oracle role boot must complete")]
    MissingOraclePeer,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{LimitsConfig, registry_db_error};
    use wyrd_spec::error::WyrdError;

    #[test]
    fn limits_config_default_matches_production_limits() {
        let limits = LimitsConfig::default();
        assert_eq!(limits.body_bytes, 1_048_576);
        assert_eq!(limits.audio_upload_bytes, 26_214_400);
        assert_eq!(limits.timeout, Duration::from_secs(30));
        assert_eq!(limits.concurrency, 1024);
    }

    #[test]
    fn registry_db_error_redacts_underlying_detail() {
        let err = registry_db_error("secret postgres column detail");
        assert!(matches!(err, WyrdError::RegistryUnavailable { .. }));
        assert!(!err.to_string().contains("secret postgres column detail"));
    }
}
