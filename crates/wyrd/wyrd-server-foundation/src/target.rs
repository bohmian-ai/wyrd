//! Closed process targets, deployment profiles, transport modes, and
//! lifecycle-neutral configuration error types.

use std::net::SocketAddr;
use std::path::PathBuf;

use serde::Deserialize;
use wyrd_auth_oidc::{AddressPolicy, ScreenedHttp};
use wyrd_kms::KmsError;

/// Directory used when `WYRD_BIFROST_DATA_DIR` is unset.
pub const DEFAULT_BIFROST_DATA_DIR: &str = ".wyrd/bifrost";

/// Fixed DNS SAN every peer-plane certificate presents and every outbound peer
/// dial verifies.
pub const PEER_SERVER_NAME: &str = "wyrd-peer";

/// Errors raised during configuration loading or validation.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// Config file at `path` could not be read from disk.
    #[error("config file at {path} could not be read")]
    ReadToml {
        /// Path that failed to read.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Config file at `path` could not be parsed as TOML.
    #[error("config file at {path} could not be parsed as TOML")]
    ParseToml {
        /// Path that failed to parse.
        path: PathBuf,
        /// Underlying TOML deserialization error.
        #[source]
        source: toml::de::Error,
    },
    /// `WYRD_CONFIG_PATH` points at a path that does not exist on disk.
    #[error("WYRD_CONFIG_PATH points at {path}, which does not exist")]
    MissingExplicitTomlPath {
        /// The missing path.
        path: PathBuf,
    },
    /// The signing-key file named by `WYRD_SIGNING_KEY_FILE` was refused:
    /// unreadable, not a regular owner-only file, or larger than one secret.
    #[error("signing-key file at {path} {reason}")]
    ReadSigningKey {
        /// Path that was refused.
        path: PathBuf,
        /// Static refusal; names no key material.
        reason: &'static str,
    },
    /// A `WYRD_KMS_*` projection is empty, not UTF-8, or names an unknown
    /// backend; the error names the setting, never its value.
    #[error(transparent)]
    Kms(#[from] KmsError),
    /// An environment variable is set but contains no value.
    #[error("environment variable {key} is set but empty")]
    EmptyEnvVar {
        /// Variable name.
        key: String,
    },
    /// An environment variable value could not be parsed into the expected type.
    #[error("environment variable {key} could not be parsed: {message}")]
    BadEnvVar {
        /// Variable name.
        key: String,
        /// Human-readable parse failure description.
        message: String,
    },
    /// Two or more mutually exclusive environment variables were both set.
    #[error("environment variables {keys:?} are mutually exclusive; set only one")]
    ConflictingEnvVars {
        /// Variable names that conflict.
        keys: Vec<String>,
    },
    /// HTTP and gRPC bind addresses resolve to the same socket address.
    #[error("HTTP and gRPC bind addresses must differ ({bind})")]
    BindCollision {
        /// The colliding address.
        bind: SocketAddr,
    },
    /// A configuration field failed range or cross-field validation.
    #[error("validation failure: {message}")]
    Invalid {
        /// Human-readable description of the failure.
        message: String,
    },
}

/// Deployment profile that selects hardened or relaxed runtime defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentProfile {
    /// Local development defaults. Relaxed gates, reflection enabled.
    #[default]
    Development,
    /// Production hardened defaults. Reflection disabled.
    Production,
}

impl DeploymentProfile {
    /// Returns `true` when the active profile is `production`.
    #[must_use]
    pub fn is_production(self) -> bool {
        matches!(self, Self::Production)
    }

    /// The outbound address policy identity-provider fetches run under.
    #[must_use]
    pub const fn screened_http(self) -> ScreenedHttp {
        ScreenedHttp::new(match self {
            Self::Production => AddressPolicy::BlockInternal,
            Self::Development => AddressPolicy::AllowInternal,
        })
    }
}

/// Which network transports the server binds and serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
#[clap(rename_all = "snake_case")]
pub enum ServeMode {
    /// Serve HTTP and gRPC (default).
    #[default]
    Both,
    /// Serve HTTP only.
    Http,
    /// Serve gRPC only.
    Grpc,
}

impl ServeMode {
    /// True when this mode binds the HTTP listener.
    #[must_use]
    pub fn serves_http(self) -> bool {
        matches!(self, Self::Both | Self::Http)
    }

    /// True when this mode binds the gRPC listener.
    #[must_use]
    pub fn serves_grpc(self) -> bool {
        matches!(self, Self::Both | Self::Grpc)
    }
}

/// Closed process target selected by `WYRD_TARGET`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
#[clap(rename_all = "kebab-case")]
pub enum ServerTarget {
    /// Serve every route, run direct and queued verification, and run Scribe,
    /// Oracle, and both Forge roles in-process.
    #[default]
    Combined,
    /// Execute only synchronous `verify`, with Scribe and Oracle in-process.
    Direct,
    /// Admit and execute only queued verification, with Scribe and Oracle
    /// in-process.
    Worker,
    /// Serve only Scribe ingest, tail, and live follower capabilities.
    BifrostIngest,
    /// Serve only Oracle query, lifecycle, and persisted follower capabilities.
    BifrostQuery,
    /// Run the Forge coordinator and worker without public API listeners.
    BifrostMaintenance,
}

impl ServerTarget {
    /// The `WYRD_TARGET` spelling of every target, in declaration order.
    pub const NAMES: [&'static str; 6] = [
        "combined",
        "direct",
        "worker",
        "bifrost-ingest",
        "bifrost-query",
        "bifrost-maintenance",
    ];

    /// Parses one `WYRD_TARGET` value.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "combined" => Some(Self::Combined),
            "direct" => Some(Self::Direct),
            "worker" => Some(Self::Worker),
            "bifrost-ingest" => Some(Self::BifrostIngest),
            "bifrost-query" => Some(Self::BifrostQuery),
            "bifrost-maintenance" => Some(Self::BifrostMaintenance),
            _ => None,
        }
    }

    /// Returns whether this target owns public API listeners.
    #[must_use]
    pub fn serves_api(self) -> bool {
        !matches!(self, Self::BifrostMaintenance)
    }

    /// Returns whether this target executes synchronous `verify`.
    #[must_use]
    pub fn runs_direct(self) -> bool {
        matches!(self, Self::Combined | Self::Direct)
    }

    /// Returns whether this target admits and executes queued verification.
    #[must_use]
    pub fn runs_queued(self) -> bool {
        matches!(self, Self::Combined | Self::Worker)
    }

    /// Returns whether this target serves any Verifier work.
    #[must_use]
    pub fn serves_verifiers(self) -> bool {
        self.runs_direct() || self.runs_queued()
    }

    /// The `WYRD_TARGET` spelling of this target.
    #[must_use]
    pub fn name(self) -> &'static str {
        Self::NAMES[self as usize]
    }

    /// Refuses synchronous `verify` on a target that does not run it.
    ///
    /// # Errors
    /// Returns [`wyrd_spec::error::WyrdError::VerificationWrongTarget`] unless
    /// [`Self::runs_direct`].
    pub fn require_direct(self, operation: &str) -> Result<(), wyrd_spec::error::WyrdError> {
        self.require(self.runs_direct(), "direct", operation)
    }

    /// Refuses queued Verifier work on a target that does not run it.
    ///
    /// # Errors
    /// Returns [`wyrd_spec::error::WyrdError::VerificationWrongTarget`] unless
    /// [`Self::runs_queued`].
    pub fn require_queued(self, operation: &str) -> Result<(), wyrd_spec::error::WyrdError> {
        self.require(self.runs_queued(), "queued", operation)
    }

    /// Builds the shared wrong-target refusal for `work`.
    ///
    /// # Errors
    /// Returns [`wyrd_spec::error::WyrdError::VerificationWrongTarget`] when
    /// `runs` is false.
    fn require(
        self,
        runs: bool,
        work: &str,
        operation: &str,
    ) -> Result<(), wyrd_spec::error::WyrdError> {
        if runs {
            return Ok(());
        }
        Err(wyrd_spec::error::WyrdError::VerificationWrongTarget {
            message: format!(
                "{operation} is {work} Verifier work, which this server's '{}' target does not run",
                self.name()
            ),
            details: serde_json::json!({
                "target": self.name(),
                "work": work,
                "operation": operation,
            }),
        })
    }

    /// Returns whether this target is one part of a split deployment.
    #[must_use]
    pub fn requires_peer(self) -> bool {
        !matches!(self, Self::Combined)
    }
}

#[cfg(test)]
mod tests {
    use super::{DeploymentProfile, ServeMode, ServerTarget};

    #[test]
    fn server_target_round_trips_and_enforces_work_boundaries() {
        for name in ServerTarget::NAMES {
            let parsed = ServerTarget::parse(name).expect("known target parses");
            assert_eq!(parsed.name(), name);
        }
        assert!(ServerTarget::parse("legacy-alias").is_none());

        assert!(ServerTarget::Combined.require_direct("verify").is_ok());
        assert!(ServerTarget::Combined.require_queued("enqueue").is_ok());
        assert!(ServerTarget::Direct.require_direct("verify").is_ok());
        assert!(ServerTarget::Direct.require_queued("enqueue").is_err());
        assert!(ServerTarget::Worker.require_direct("verify").is_err());
        assert!(ServerTarget::Worker.require_queued("enqueue").is_ok());
        assert!(!ServerTarget::BifrostMaintenance.serves_api());
        assert!(!ServerTarget::Combined.requires_peer());
        assert!(ServerTarget::BifrostQuery.requires_peer());
    }

    #[test]
    fn profile_and_serve_mode_predicates_match_contract() {
        assert!(!DeploymentProfile::Development.is_production());
        assert!(DeploymentProfile::Production.is_production());
        assert!(ServeMode::Both.serves_http() && ServeMode::Both.serves_grpc());
        assert!(ServeMode::Http.serves_http() && !ServeMode::Http.serves_grpc());
        assert!(!ServeMode::Grpc.serves_http() && ServeMode::Grpc.serves_grpc());
    }
}
