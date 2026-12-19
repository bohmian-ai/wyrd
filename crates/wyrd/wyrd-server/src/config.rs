//! Typed server configuration with TOML file + environment variable loading.
//!
//! Load order: env overrides > TOML file > compiled defaults.

use num_traits::ToPrimitive;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::fmt::{self, Debug, Formatter};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use tokio::sync::Semaphore;
use url::Url;
use vala_bifrost_redux::resources::ScribeWorkerOverrides;
use vala_bifrost_redux::scribe::geometry::{ScribeGeometry, ScribeGeometryError};
use wyrd_auth_oidc::{AddressPolicy, ScreenedHttp};
use wyrd_gateway::{CredentialAssignment, CredentialResolver, VaultBackend};
use wyrd_kms::{KmsConfig, KmsError};
use wyrd_spec::TenantSlug;
use wyrd_spec::auth::IssuerTokenPolicy;
use wyrd_spec::gateway::{ExternalSecretReference, ProviderCredentialSourceView};
use wyrd_spec::ids::{CredentialBindingName, SecretBackendName};
use wyrd_spec::security::SecretRef;
use wyrd_telemetry::TelemetryConfig;
use wyrd_utils::secret::read_secret_file;

use crate::boot::data_root::DEFAULT_BIFROST_DATA_DIR;
use crate::verification::RuntimeLimits;
use crate::verification::hosted::HostedLimits;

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
    /// The signing-key file named by `WYRD_SIGNING_KEY_FILE` was refused by
    /// [`read_secret_file`]: unreadable, not a regular owner-only file, or
    /// larger than one secret.
    #[error("signing-key file at {path} {reason}")]
    ReadSigningKey {
        /// Path that was refused.
        path: PathBuf,
        /// The loader's static refusal; it names no key material.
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

// ──────────────────────────────────────────────────────────────────────────────
// Deployment profile
// ──────────────────────────────────────────────────────────────────────────────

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
    ///
    /// A multi-tenant production deployment accepts issuer URLs from
    /// semi-trusted tenant administrators, so the whole internal address space
    /// is off limits. Self-hosted, enterprise single-tenant, and development
    /// deployments legitimately run their provider on loopback or a private
    /// network. This is the one place the profile becomes a network policy;
    /// every discovery, token, and JWKS fetch takes the result.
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
///
/// One binary runs every deployment shape. `Combined` is the all-in-one
/// default; the other targets split Verifier work and Bifrost owners across
/// separately provisioned pods so direct verification never shares capacity
/// with queued work. Every split target runs only in explicit peer mode.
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
    ///
    /// Returns `None` for any value outside [`Self::NAMES`]; the removed
    /// targets have no aliases.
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
    pub(crate) fn serves_api(self) -> bool {
        !matches!(self, Self::BifrostMaintenance)
    }

    /// Returns whether this target executes synchronous `verify`.
    #[must_use]
    pub fn runs_direct(self) -> bool {
        matches!(self, Self::Combined | Self::Direct)
    }

    /// Returns whether this target admits and executes queued verification:
    /// enqueue, GitHub webhooks, deferred inputs, approvals, queued-only
    /// controls, and execution claims.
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
    /// Callers check this before authorization, admission, or any write, so a
    /// refused call leaves nothing behind.
    ///
    /// # Errors
    /// Returns [`wyrd_spec::error::WyrdError::VerificationWrongTarget`] unless
    /// [`Self::runs_direct`].
    pub(crate) fn require_direct(self, operation: &str) -> Result<(), wyrd_spec::error::WyrdError> {
        self.require(self.runs_direct(), "direct", operation)
    }

    /// Refuses queued Verifier work on a target that does not run it.
    ///
    /// Callers check this before authorization, admission, or any write, so a
    /// refused call leaves nothing behind.
    ///
    /// # Errors
    /// Returns [`wyrd_spec::error::WyrdError::VerificationWrongTarget`] unless
    /// [`Self::runs_queued`].
    pub(crate) fn require_queued(self, operation: &str) -> Result<(), wyrd_spec::error::WyrdError> {
        self.require(self.runs_queued(), "queued", operation)
    }

    /// Builds the shared wrong-target refusal for `work`.
    ///
    /// # Errors
    /// Returns [`wyrd_spec::error::WyrdError::VerificationWrongTarget`],
    /// naming this target, `work` and `operation`, when `runs` is false.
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
    ///
    /// A split target cannot reach the owners it does not run in-process, so
    /// it runs only in explicit peer mode.
    #[must_use]
    pub fn requires_peer(self) -> bool {
        !matches!(self, Self::Combined)
    }
}

/// Forge worker capacity and operational tuning for the current process role.
///
/// Every field is optional and defaults to the
/// value compiled into `vala_bifrost_redux::forge::ForgeConfig::default()` (or,
/// for `maintenance_interval_secs`, the boot maintenance-interval default). A
/// `[forge]` section that sets nothing therefore reproduces today's compiled
/// behavior byte-for-byte; the resolved values are assembled and validated once
/// at boot in `crate::boot`. Durations are expressed in whole seconds. Unknown
/// keys are rejected at parse time by `deny_unknown_fields`.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeRuntimeConfig {
    /// Maximum active tasks one tenant may hold concurrently (the D78 fairness
    /// bound).
    ///
    /// This bounds only the SQL fair claim, never local execution parallelism:
    /// a single claimed compaction task fans out into as many concurrent plan
    /// runners as the worker's compaction queue admits. Must be positive when
    /// set. Default 1.
    #[serde(default)]
    pub per_tenant_active_cap: Option<usize>,
    /// Age (seconds) after which an unreferenced object may be deleted by
    /// orphan GC. Must be positive when set. Default 86400 (24 hours).
    #[serde(default)]
    pub orphan_gc_ttl_secs: Option<u64>,
    /// Time (seconds) Forge keeps a replaced snapshot after first observing it
    /// replaced. Oracle queries record no reads, so this window is what keeps
    /// a running query's files: it must be at least
    /// `bifrost.oracle.max_query_deadline_ms`. Default 21600 (6 hours).
    #[serde(default)]
    pub snapshot_retention_secs: Option<u64>,
    /// Maximum object-store listing pages one orphan-GC candidate scan walks
    /// before yielding cleanly to a successor run. Must be at least 1 when set.
    /// Default 1024.
    #[serde(default)]
    pub orphan_gc_max_list_pages: Option<usize>,
    /// Wall-clock budget (seconds) for one orphan-GC run before it yields as
    /// Partial. Must be positive when set. Default 120 (2 minutes).
    #[serde(default)]
    pub orphan_gc_run_budget_secs: Option<u64>,
    /// Interval (seconds) between the Forge leader's manifest-rewrite,
    /// snapshot-expiry and cleanup passes. Must be positive when set.
    /// Default 3600 (1 hour).
    #[serde(default)]
    pub maintenance_interval_secs: Option<u64>,
    /// Soft rewrite file target for every table that declares no
    /// `write.target-file-size-bytes` property. Overridden by
    /// `WYRD_BIFROST_FORGE_TARGET_FILE_SIZE_BYTES`. Must be positive when set.
    /// Default 2147483648 (2 GiB).
    #[serde(default)]
    pub target_file_size_bytes: Option<u64>,
}

impl ForgeRuntimeConfig {
    /// Resolves the snapshot retention window, defaulting to the compiled
    /// Forge default.
    ///
    /// Boot hands this to Forge and validation compares it with the Oracle
    /// maximum query deadline, so both read the one resolved value.
    #[must_use]
    pub fn snapshot_retention(&self) -> Duration {
        self.snapshot_retention_secs.map_or_else(
            || vala_bifrost_redux::forge::ForgeConfig::default().snapshot_retention,
            Duration::from_secs,
        )
    }

    /// Resolve the per-tenant active cap, defaulting directly to one.
    ///
    /// This is the single place the D78 per-tenant fairness bound is derived
    /// from operator config. It is independent of execution parallelism, which
    /// the worker's compaction queue owns, so an unset value is one active task
    /// per tenant. The result feeds `ForgeWorkerConfig::per_tenant_active_cap`
    /// at worker spawn.
    #[must_use]
    pub const fn resolved_per_tenant_active_cap(&self) -> usize {
        match self.per_tenant_active_cap {
            Some(cap) => cap,
            None => 1,
        }
    }
}

/// Transport-selection configuration.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServeConfig {
    /// Transports to bind. Defaults to `Both`.
    #[serde(default)]
    pub mode: ServeMode,
}

/// Boot-time bounds and execution-lane sizing for Scribe.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScribeRuntimeConfig {
    /// Tokio coordination worker count; unset derives it from effective CPU
    /// through
    /// [`vala_bifrost_redux::resources::ScribeWorkers::resolve`].
    #[serde(default)]
    pub coordination_threads: Option<usize>,
    /// Ingress CPU worker count; unset derives it from effective CPU.
    #[serde(default)]
    pub ingress_cpu_threads: Option<usize>,
    /// Persistence CPU worker count for Parquet preparation and bounded replay
    /// work; unset derives it from effective CPU.
    #[serde(default)]
    pub persistence_cpu_threads: Option<usize>,
    /// WAL IO worker count. Boot runs at least one worker per shard; see
    /// [`Self::wal_io_workers`].
    #[serde(default = "default_scribe_wal_io_threads")]
    pub wal_io_threads: usize,
    /// Maximum encoded bytes accepted for one native or OTLP request.
    ///
    /// Scribe reserves a replayable envelope for one request of this size at
    /// boot and refuses to start when the node cannot cover it, so this is a
    /// capacity decision rather than only a validation bound.
    #[serde(default = "default_ingest_request_bytes")]
    pub ingest_request_bytes: usize,
    /// Most writes this process's Scribe outbox admits at once: queued,
    /// retrying, and in flight. Verifier calls that would take reservations
    /// past three quarters of it are refused with retryable pressure; past
    /// all of it, unreserved writes such as audit decisions are counted lost.
    /// Default 1,048,576, so `outbox_bytes` is the bound that normally binds.
    ///
    /// At least [`Self::MIN_OUTBOX_CAPACITY`] (28): three quarters of it must
    /// hold the 20 object inventory facts a first boot stages before any is
    /// written, one per built-in table it creates (two for the system owner
    /// and 18 for one tenant). A smaller value is refused at validation.
    #[serde(default = "default_outbox_capacity")]
    pub outbox_capacity: usize,
    /// Most accounted bytes this process's Scribe outbox admits at once,
    /// counting at least every captured payload and object a write holds.
    /// The same three-quarter reservation share applies: unreserved writes
    /// such as gateway captures are shed past a quarter of it, and Verifier
    /// calls are refused once reserved writes hold the rest. Default 1 GiB.
    #[serde(default = "default_outbox_bytes")]
    pub outbox_bytes: usize,
    /// Number of Scribe shards, each with its own memtable, appending to the
    /// volume WAL.
    ///
    /// Shards supply CPU; they change no memory, disk, or object-size limit.
    /// `WYRD_SCRIBE_SHARD_COUNT` overrides the file value. Default 1.
    #[serde(default = "default_scribe_shard_count")]
    pub shard_count: usize,
    /// Megabytes of WAL one data volume retains before Scribe flushes the
    /// keys pinning its oldest segment.
    ///
    /// `WYRD_MAX_FILE_SIZE_ON_DISK` overrides the file value. Unset, the cap
    /// equals the resolved memtable budget, whatever the shard count. It
    /// bounds disk use and replay time, sizes
    /// WAL segments at a sixteenth of itself, and does not change the staging
    /// hot-object target.
    #[serde(default)]
    pub max_file_size_on_disk: Option<u64>,
    /// Megabytes of Arrow every key of the pod may hold together, writable or
    /// frozen and waiting for staging or upload.
    ///
    /// Above 7/8 of it the largest keys flush; at the full budget writes
    /// receive retryable pressure. Startup refuses a budget below four hot
    /// object targets. `WYRD_MAX_FILE_SIZE_IN_MEMORY` overrides the file
    /// value. Unset, it is half the shared Bifrost memory cap and at least
    /// 2048.
    #[serde(default)]
    pub max_file_size_in_memory: Option<u64>,
    /// Seconds one key stays writable, or a staged member awaits assembly,
    /// before it flushes or assembles.
    ///
    /// `WYRD_MAX_FILE_RETENTION_TIME` overrides the file value. Default 600.
    #[serde(default = "default_scribe_max_file_retention_time")]
    pub max_file_retention_time: u64,
    /// Optional per-`SealKey` size that seals one key earlier than its shard.
    ///
    /// A key may seal earlier than the shard it belongs to; it may never seal
    /// later, so a value above the per-shard memtable limit is refused.
    #[serde(default)]
    pub seal_key_early_seal_bytes: Option<usize>,
    /// Optional per-`SealKey` age that seals one key earlier than its shard.
    #[serde(default)]
    pub seal_key_max_age_secs: Option<u64>,
    /// Maximum distinct event-day partitions in one request.
    #[serde(default = "default_ingest_time_partitions")]
    pub ingest_time_partitions: usize,
    /// Fixed WAL header and digest workspace bytes retained by an ingress root.
    #[serde(default = "default_ingest_wal_workspace_bytes")]
    pub ingest_wal_workspace_bytes: usize,
}

/// Independently deployable Bifrost server role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
#[clap(rename_all = "snake_case")]
pub enum BifrostRuntimeRole {
    /// WAL-backed ingest and tail service.
    Scribe,
    /// Maintenance scheduling and sealed-file coordination service.
    ForgeCoordinator,
    /// Bounded maintenance task execution service.
    ForgeWorker,
    /// Retained query execution and peer service.
    Oracle,
}

/// Immutable validated Bifrost role set derived from one public process target.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BifrostRoles {
    /// Closed selected role set.
    selected: BTreeSet<BifrostRuntimeRole>,
}

impl BifrostRoles {
    /// Constructs the exact effective roles for one public process target.
    #[must_use]
    pub fn for_target(target: ServerTarget) -> Self {
        let selected = match target {
            ServerTarget::Combined => [
                BifrostRuntimeRole::Scribe,
                BifrostRuntimeRole::ForgeCoordinator,
                BifrostRuntimeRole::ForgeWorker,
                BifrostRuntimeRole::Oracle,
            ]
            .into_iter()
            .collect(),
            ServerTarget::Direct | ServerTarget::Worker => {
                [BifrostRuntimeRole::Scribe, BifrostRuntimeRole::Oracle]
                    .into_iter()
                    .collect()
            }
            ServerTarget::BifrostQuery => [BifrostRuntimeRole::Oracle].into_iter().collect(),
            ServerTarget::BifrostIngest => [BifrostRuntimeRole::Scribe].into_iter().collect(),
            ServerTarget::BifrostMaintenance => [
                BifrostRuntimeRole::ForgeCoordinator,
                BifrostRuntimeRole::ForgeWorker,
            ]
            .into_iter()
            .collect(),
        };
        Self { selected }
    }

    /// Reports whether the exact role is selected.
    #[must_use]
    pub fn contains(&self, role: &BifrostRuntimeRole) -> bool {
        self.selected.contains(role)
    }

    /// Reports whether this selected graph owns the public Bifrost listener.
    #[must_use]
    pub fn serves_api(&self) -> bool {
        self.contains(&BifrostRuntimeRole::Scribe) || self.contains(&BifrostRuntimeRole::Oracle)
    }

    /// Returns selected roles in stable order.
    pub fn iter(&self) -> impl Iterator<Item = &BifrostRuntimeRole> {
        self.selected.iter()
    }

    /// Returns the number of selected concrete roles.
    #[must_use]
    pub fn len(&self) -> usize {
        self.selected.len()
    }

    /// Reports whether no Bifrost role is selected.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.selected.is_empty()
    }

    /// Reports whether this target owns the shared public Gate.
    #[must_use]
    pub fn serves_gate(&self) -> bool {
        self.contains(&BifrostRuntimeRole::Scribe) || self.contains(&BifrostRuntimeRole::Oracle)
    }
}

/// Oracle execution bounds owned by the server boot configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleRuntimeConfig {
    /// Waiting places in this node's query queue, shared by both classes.
    #[serde(default = "default_oracle_admission_waiters")]
    pub admission_waiters: usize,
    /// Longest time a query of either class may wait for an execution slot.
    ///
    /// A waiter also stops at its total query deadline when that is earlier.
    /// `WYRD_BIFROST_ORACLE_MAX_QUEUE_WAIT_MS` overrides it.
    #[serde(default = "default_oracle_max_queue_wait_ms")]
    pub max_queue_wait_ms: u64,
    /// Total query deadline for both classes when a caller sends no `deadline_ms`.
    ///
    /// It covers planning, queueing, and execution and does not restart when a
    /// query leaves the queue. `WYRD_BIFROST_ORACLE_DEFAULT_QUERY_DEADLINE_MS`
    /// overrides it.
    #[serde(default = "default_oracle_default_query_deadline_ms")]
    pub default_query_deadline_ms: u64,
    /// Longest total deadline any query may run under; a caller's larger
    /// `deadline_ms` is capped to it.
    ///
    /// Forge's snapshot retention must be at least this long, since it is the
    /// only thing keeping a running query's files.
    /// `WYRD_BIFROST_ORACLE_MAX_QUERY_DEADLINE_MS` overrides it.
    #[serde(default = "default_oracle_max_query_deadline_ms")]
    pub max_query_deadline_ms: u64,
    /// Maximum remote workers, excluding the leader.
    #[serde(default = "default_oracle_max_workers_per_query")]
    pub max_workers_per_query: usize,
    /// Maximum encoded frame size.
    #[serde(default = "default_oracle_max_frame_bytes")]
    pub max_frame_bytes: usize,
    /// Calibration profile path.
    #[serde(default)]
    pub calibration_profile: PathBuf,
    /// Whether development may start Oracle from a candidate profile.
    ///
    /// Production ignores this switch and always requires a supplied profile
    /// to be approved.
    #[serde(default)]
    pub allow_unapproved_profile: bool,
    /// Parquet bytes each distributed Analytical scan task reads.
    ///
    /// `datafusion-distributed` asks for one scan task per this many bytes,
    /// capped by the workers the query holds. Unset keeps its own default.
    #[serde(default)]
    pub file_scan_bytes_per_task: Option<usize>,
    /// Days an executed query profile stays reopenable from history.
    ///
    /// A read-time visibility bound: a profile recorded earlier is not
    /// returned. Forge expires `bifrost.system.query_profiles` partitions
    /// after the same window. `WYRD_BIFROST_ORACLE_QUERY_PROFILE_RETENTION_DAYS`
    /// overrides it. Default 7; must be within `1..=36500`.
    #[serde(default = "default_oracle_query_profile_retention_days")]
    pub query_profile_retention_days: u32,
}

/// Default waiting places per Oracle node across both query classes.
fn default_oracle_admission_waiters() -> usize {
    1_000
}
/// Default maximum Oracle queue wait in milliseconds: one hour.
fn default_oracle_max_queue_wait_ms() -> u64 {
    3_600_000
}
/// Default total Oracle query deadline in milliseconds: two hours.
fn default_oracle_default_query_deadline_ms() -> u64 {
    7_200_000
}
/// Default maximum Oracle query deadline in milliseconds: six hours.
fn default_oracle_max_query_deadline_ms() -> u64 {
    21_600_000
}
/// Default executed query profile retention in days: one week.
fn default_oracle_query_profile_retention_days() -> u32 {
    7
}
fn default_oracle_max_workers_per_query() -> usize {
    2
}
fn default_oracle_max_frame_bytes() -> usize {
    8 * 1024 * 1024
}

impl OracleRuntimeConfig {
    /// Returns the total deadline a query without `deadline_ms` runs under.
    ///
    /// Boot resolves it once from this configuration for both the local Oracle
    /// engine and the public forwarder, so neither path can fall back to the
    /// built-in default while the other honors the configured value.
    #[must_use]
    pub const fn default_query_deadline(&self) -> Duration {
        Duration::from_millis(self.default_query_deadline_ms)
    }

    /// Returns the longest total deadline any query may run under.
    ///
    /// Boot resolves it beside [`Self::default_query_deadline`] for both the
    /// local Oracle engine and the public forwarder.
    #[must_use]
    pub const fn max_query_deadline(&self) -> Duration {
        Duration::from_millis(self.max_query_deadline_ms)
    }

    /// Returns how long an executed query profile stays reopenable.
    #[must_use]
    pub const fn query_profile_retention(&self) -> Duration {
        Duration::from_secs(self.query_profile_retention_days as u64 * 86_400)
    }
}

impl Default for OracleRuntimeConfig {
    fn default() -> Self {
        Self {
            admission_waiters: default_oracle_admission_waiters(),
            max_queue_wait_ms: default_oracle_max_queue_wait_ms(),
            default_query_deadline_ms: default_oracle_default_query_deadline_ms(),
            max_query_deadline_ms: default_oracle_max_query_deadline_ms(),
            max_workers_per_query: default_oracle_max_workers_per_query(),
            max_frame_bytes: default_oracle_max_frame_bytes(),
            calibration_profile: PathBuf::new(),
            allow_unapproved_profile: false,
            file_scan_bytes_per_task: None,
            query_profile_retention_days: default_oracle_query_profile_retention_days(),
        }
    }
}

/// Complete benchmark-produced evidence required before Oracle activation.
///
/// The server does not select calibration values. It only verifies that the
/// benchmark owner supplied the complete schema and evidence references before
/// a maintainer may mark the profile approved.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OracleCalibrationProfile {
    /// Version of the calibration document schema understood by this server.
    schema_version: u16,
    /// Maintainer-controlled activation status.
    status: OracleCalibrationStatus,
    /// Content digest of the benchmark report that produced this profile.
    generated_from: String,
    /// Source revision exercised by the benchmark.
    source_revision: String,
    /// Hardware, operating-system, and runtime identity.
    environment: OracleCalibrationEnvironment,
    /// Reproducible workload inputs and measurement windows.
    workload: OracleCalibrationWorkload,
    /// Topology, tenant, class, and visibility coverage.
    matrix: OracleCalibrationMatrix,
    /// Measured slot shape used to derive the proposal.
    slot: OracleCalibrationSlot,
    /// Measured per-class allocation shape.
    class: OracleCalibrationClasses,
    /// Proposed runtime limits, each paired with an evidence case identifier.
    proposal: toml::Table,
    /// Required outcome measurements, each paired with an evidence case identifier.
    measurements: toml::Table,
}

/// Environment identity recorded by an Oracle calibration run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OracleCalibrationEnvironment {
    /// Hardware profile used by the run.
    hardware: String,
    /// Operating-system profile used by the run.
    os: String,
    /// Rust/runtime profile used by the run.
    runtime: String,
}

/// Reproducible workload identity recorded by an Oracle calibration run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OracleCalibrationWorkload {
    /// Content hashes for all workload definitions and fixtures.
    hashes: Vec<String>,
    /// Random seeds used by measured cases.
    seeds: Vec<u64>,
    /// Input data volumes exercised by measured cases.
    data_volumes_bytes: Vec<u64>,
    /// Warmup interval excluded from measurement.
    warmup_seconds: u64,
    /// Measurement interval used for reported results.
    measurement_seconds: u64,
}

/// Coverage matrix recorded by an Oracle calibration run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OracleCalibrationMatrix {
    /// Cluster topologies exercised by the run.
    topology: Vec<String>,
    /// Tenant modes exercised by the run.
    tenant: Vec<String>,
    /// Query classes exercised by the run.
    class: Vec<String>,
    /// Visibility modes exercised by the run.
    visibility: Vec<String>,
}

/// Measured slot shape recorded by an Oracle calibration run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OracleCalibrationSlot {
    /// CPU cores assigned to one measured slot.
    cpu_cores: f64,
    /// Memory bytes assigned to one measured slot.
    memory_bytes: u64,
    /// Fraction of capacity available after safety headroom.
    headroom: f64,
}

/// Per-class allocation shapes recorded by an Oracle calibration run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OracleCalibrationClasses {
    /// Interactive-query allocation shape.
    interactive: OracleCalibrationClass,
    /// Analytical-query allocation shape.
    analytical: OracleCalibrationClass,
}

/// Measured allocation shape for one query class.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OracleCalibrationClass {
    /// Fraction of measured capacity assigned to the class.
    share: f64,
    /// Minimum slots needed to admit the class.
    minimum_slots: u64,
}

/// Primitive admission values passed from server boot into Redux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OracleAdmissionTranslation {
    /// Interactive class slots after headroom and share allocation.
    pub interactive_slots: u32,
    /// Analytical class slots after headroom and share allocation.
    pub analytical_slots: u32,
    /// Fixed pod-local per-tenant Interactive slot-unit cap.
    pub tenant_interactive_slots: u32,
    /// Fixed pod-local per-tenant Analytical slot-unit cap; zero disables the class.
    pub tenant_analytical_slots: u32,
    /// Queue capacity copied from runtime configuration.
    pub queue_capacity: u32,
    /// Absolute queue wait cap.
    pub max_queue_wait: Duration,
}

/// Translate validated calibration evidence into private Redux primitives.
///
/// # Errors
/// Returns a message when headroom, class shares, derived capacities, or the
/// proposed per-tenant slot caps fall outside their resolved class bounds.
fn translate_oracle_calibration(
    profile: &OracleCalibrationProfile,
    runtime: &OracleRuntimeConfig,
    raw_slots: u32,
) -> Result<OracleAdmissionTranslation, String> {
    if !profile.slot.headroom.is_finite() || !(0.0..1.0).contains(&profile.slot.headroom) {
        return Err("slot.headroom must be finite and in [0, 1)".to_owned());
    }
    for (name, share) in [
        ("class.interactive.share", profile.class.interactive.share),
        ("class.analytical.share", profile.class.analytical.share),
    ] {
        if !share.is_finite() || !(0.0..=1.0).contains(&share) {
            return Err(format!("{name} must be finite and in [0, 1]"));
        }
    }
    let usable_value = f64::from(raw_slots) * (1.0 - profile.slot.headroom);
    let usable = checked_floor_u32(usable_value, "usable Oracle slots")?;
    if usable < 2 {
        return Err("usable Oracle slots must be at least 2".to_owned());
    }
    let interactive_minimum = checked_minimum_slots(
        profile.class.interactive.minimum_slots,
        "class.interactive.minimum_slots",
    )?;
    let analytical_minimum = checked_minimum_slots(
        profile.class.analytical.minimum_slots,
        "class.analytical.minimum_slots",
    )?;
    let interactive_slots = checked_floor_u32(
        f64::from(usable) * profile.class.interactive.share,
        "interactive class allocation",
    )?
    .max(interactive_minimum)
    .max(1);
    // Every query holds one slot unit, so any positive Analytical allocation
    // admits at least one query and zero disables the class.
    let analytical_slots = checked_floor_u32(
        f64::from(usable) * profile.class.analytical.share,
        "analytical class allocation",
    )?
    .max(analytical_minimum);
    let allocation_sum = interactive_slots
        .checked_add(analytical_slots)
        .ok_or_else(|| "Oracle class allocation sum exceeds u32".to_owned())?;
    if allocation_sum > usable {
        return Err(format!(
            "Oracle class allocation sum {allocation_sum} exceeds usable slots {usable}"
        ));
    }
    let interactive_limit = proposal_u32(&profile.proposal, "tenant.interactive_slot_limit")?;
    let analytical_limit = proposal_u32(&profile.proposal, "tenant.analytical_slot_limit")?;
    // Interactive may borrow the whole local total, so its tenant cap is bounded
    // by that total rather than by the protected floor. A cap outside its class
    // bounds is rejected: silently rewriting it would run a capacity contract
    // the approved profile does not declare.
    if !(1..=allocation_sum).contains(&interactive_limit) {
        return Err(format!(
            "tenant.interactive_slot_limit {interactive_limit} must be between 1 and {allocation_sum}"
        ));
    }
    // The class minimum is positive, so a calibrated split always admits
    // Analytical work and its tenant cap is positive too.
    if analytical_limit > analytical_slots {
        return Err(format!(
            "tenant.analytical_slot_limit {analytical_limit} must be between 1 and {analytical_slots}"
        ));
    }
    Ok(OracleAdmissionTranslation {
        interactive_slots,
        analytical_slots,
        tenant_interactive_slots: interactive_limit,
        tenant_analytical_slots: analytical_limit,
        queue_capacity: u32::try_from(runtime.admission_waiters)
            .map_err(|_| "queue capacity exceeds u32".to_owned())?,
        max_queue_wait: Duration::from_millis(runtime.max_queue_wait_ms),
    })
}

/// Converts a finite non-negative slot calculation without saturating casts.
///
/// # Errors
/// Returns an error when the value is non-finite, negative, or exceeds `u32`.
fn checked_floor_u32(value: f64, name: &str) -> Result<u32, String> {
    if !value.is_finite() || value < 0.0 {
        return Err(format!("{name} must be finite and non-negative"));
    }
    value
        .floor()
        .to_u32()
        .ok_or_else(|| format!("{name} exceeds u32"))
}

/// Converts and validates one measured class minimum.
///
/// # Errors
/// Returns an error when the minimum is zero or exceeds `u32`.
fn checked_minimum_slots(value: u64, name: &str) -> Result<u32, String> {
    let minimum = u32::try_from(value).map_err(|_| format!("{name} exceeds u32"))?;
    if minimum == 0 {
        return Err(format!("{name} must be positive"));
    }
    Ok(minimum)
}

/// Loads the validated calibration profile for server boot translation.
///
/// # Errors
/// Returns a message when a configured profile cannot be read or decoded.
pub(crate) fn load_oracle_admission_translation(
    runtime: &OracleRuntimeConfig,
    raw_slots: u32,
) -> Result<Option<OracleAdmissionTranslation>, String> {
    if runtime.calibration_profile.as_os_str().is_empty() {
        return Ok(None);
    }
    let contents = std::fs::read_to_string(&runtime.calibration_profile)
        .map_err(|error| format!("failed to read Oracle calibration profile: {error}"))?;
    let profile: OracleCalibrationProfile = toml::from_str(&contents)
        .map_err(|error| format!("failed to parse Oracle calibration profile: {error}"))?;
    translate_oracle_calibration(&profile, runtime, raw_slots).map(Some)
}

/// Reads one positive integer calibration proposal leaf.
///
/// # Errors
/// Returns an error when the leaf is missing, non-numeric, or non-positive.
fn proposal_u64(table: &toml::Table, path: &str) -> Result<u64, String> {
    let value = calibration_evidence_value(table, path)?;
    value
        .as_integer()
        .or_else(|| value.as_float().and_then(|value| value.to_i64()))
        .filter(|value| *value > 0)
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| format!("proposal.{path}.value must be positive"))
}

/// Reads one calibration proposal leaf constrained to a `u32` capacity.
///
/// # Errors
/// Returns an error when the leaf is invalid or exceeds `u32`.
fn proposal_u32(table: &toml::Table, path: &str) -> Result<u32, String> {
    u32::try_from(proposal_u64(table, path)?)
        .map_err(|_| format!("proposal.{path}.value exceeds u32"))
}

/// Closed activation status accepted from an Oracle calibration profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OracleCalibrationStatus {
    /// Benchmark evidence exists but has not been approved for production.
    Candidate,
    /// A maintainer approved the measured profile for production activation.
    Approved,
}

/// Proposal leaves required by the schema-v1 Oracle calibration contract.
/// Calibration schema revision this server accepts, with no aliases.
///
/// Revision 2 renamed the tenant proposal leaves to the fixed pod-local
/// slot-unit caps that replaced the contention-dependent ceilings. A revision-1
/// profile names limits that no longer exist, so it is rejected rather than
/// migrated.
const ORACLE_CALIBRATION_SCHEMA_VERSION: u16 = 2;

const ORACLE_CALIBRATION_PROPOSALS: &[&str] = &[
    "slot.cpu_cores_per_slot",
    "slot.memory_bytes_per_slot",
    "slot.headroom_factor",
    "class.interactive.share",
    "class.interactive.minimum_slots",
    "class.analytical.share",
    "class.analytical.minimum_slots",
    "tenant.interactive_slot_limit",
    "tenant.analytical_slot_limit",
    "classification.assumed_scan_bytes_per_second",
    "classification.analytical_threshold_millis",
    "placement.max_attempts",
    "placement.deadline_millis",
    "placement.jitter_min_millis",
    "placement.jitter_max_millis",
    "reservation.pending_ttl_seconds",
    "membership.expiration_seconds",
    "distribution.max_workers_per_query",
    "distribution.fragment_target_rows",
    "distribution.fragment_target_bytes",
    "distribution.max_fragment_bytes",
    "distribution.max_frame_bytes",
    "distribution.max_in_flight_fragments",
    "distribution.max_worker_concurrency",
    "memory.oracle_limit_bytes",
    "memory.class_limits",
    "spill.limit_bytes",
    "performance.p95_query_millis",
    "performance.p99_query_millis",
    "performance.p95_ttfb_millis",
    "performance.p99_ttfb_millis",
    "performance.minimum_rows_per_second",
    "performance.last_stable_concurrency",
    "performance.maximum_object_store_throttle_rate",
];

/// Measurement leaves required by the schema-v1 Oracle calibration contract.
const ORACLE_CALIBRATION_MEASUREMENTS: &[&str] = &[
    "latency.p50_query_millis",
    "latency.p95_query_millis",
    "latency.p99_query_millis",
    "throughput.rows_per_second",
    "correctness.passed_cases",
    "resource.peak_memory_bytes",
    "retry.attempts",
    "rejection.count",
    "audit.records",
    "terminal.count",
];

impl OracleCalibrationProfile {
    /// Validate completeness and internal bounds without choosing runtime values.
    ///
    /// # Errors
    ///
    /// Returns a message when identity, workload, matrix, measured slot/class
    /// shape, proposal evidence, or outcome measurements are absent or invalid.
    fn validate_complete(&self) -> Result<(), String> {
        if self.schema_version != ORACLE_CALIBRATION_SCHEMA_VERSION {
            return Err(format!(
                "schema_version must be {ORACLE_CALIBRATION_SCHEMA_VERSION}"
            ));
        }
        for (name, value) in [
            ("generated_from", self.generated_from.as_str()),
            ("source_revision", self.source_revision.as_str()),
            ("environment.hardware", self.environment.hardware.as_str()),
            ("environment.os", self.environment.os.as_str()),
            ("environment.runtime", self.environment.runtime.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(format!("{name} must not be empty"));
            }
        }
        validate_non_empty_strings("workload.hashes", &self.workload.hashes)?;
        if self.workload.seeds.is_empty() {
            return Err("workload.seeds must not be empty".to_owned());
        }
        if self.workload.data_volumes_bytes.is_empty()
            || self.workload.data_volumes_bytes.contains(&0)
        {
            return Err("workload.data_volumes_bytes must contain positive values".to_owned());
        }
        if self.workload.warmup_seconds == 0 || self.workload.measurement_seconds == 0 {
            return Err(
                "workload warmup_seconds and measurement_seconds must be positive".to_owned(),
            );
        }
        validate_non_empty_strings("matrix.topology", &self.matrix.topology)?;
        validate_non_empty_strings("matrix.tenant", &self.matrix.tenant)?;
        validate_non_empty_strings("matrix.class", &self.matrix.class)?;
        validate_non_empty_strings("matrix.visibility", &self.matrix.visibility)?;

        if !self.slot.cpu_cores.is_finite() || self.slot.cpu_cores <= 0.0 {
            return Err("slot.cpu_cores must be finite and positive".to_owned());
        }
        if self.slot.memory_bytes == 0 {
            return Err("slot.memory_bytes must be positive".to_owned());
        }
        if !self.slot.headroom.is_finite() || self.slot.headroom < 0.0 || self.slot.headroom >= 1.0
        {
            return Err("slot.headroom must be finite and in [0, 1)".to_owned());
        }
        validate_calibration_class("class.interactive", &self.class.interactive)?;
        validate_calibration_class("class.analytical", &self.class.analytical)?;

        validate_evidence_table("proposal", &self.proposal, ORACLE_CALIBRATION_PROPOSALS)?;
        validate_evidence_table(
            "measurements",
            &self.measurements,
            ORACLE_CALIBRATION_MEASUREMENTS,
        )?;
        let max_workers =
            calibration_evidence_value(&self.proposal, "distribution.max_workers_per_query")?
                .as_integer()
                .ok_or_else(|| {
                    "proposal.distribution.max_workers_per_query.value must be an integer"
                        .to_owned()
                })?;
        if !(0..=63).contains(&max_workers) {
            return Err(
                "proposal.distribution.max_workers_per_query.value must be in 0..=63".to_owned(),
            );
        }
        Ok(())
    }
}

/// Validate that a list contains at least one non-empty string.
///
/// # Errors
///
/// Returns a message when the list is empty or contains a blank value.
fn validate_non_empty_strings(name: &str, values: &[String]) -> Result<(), String> {
    if values.is_empty() || values.iter().any(|value| value.trim().is_empty()) {
        return Err(format!("{name} must contain non-empty values"));
    }
    Ok(())
}

/// Validate one measured class allocation shape.
///
/// # Errors
///
/// Returns a message when the share is not a finite fraction or the minimum
/// slot count is zero.
fn validate_calibration_class(name: &str, value: &OracleCalibrationClass) -> Result<(), String> {
    if !value.share.is_finite() || value.share <= 0.0 || value.share > 1.0 {
        return Err(format!("{name}.share must be finite and in (0, 1]"));
    }
    if value.minimum_slots == 0 {
        return Err(format!("{name}.minimum_slots must be positive"));
    }
    Ok(())
}

/// Validate every required evidence leaf in one calibration table.
///
/// # Errors
///
/// Returns a message when a required dotted path is absent, malformed, has an
/// empty case identifier, or includes unsupported sibling fields.
fn validate_evidence_table(
    table_name: &str,
    table: &toml::Table,
    required_paths: &[&str],
) -> Result<(), String> {
    for path in required_paths {
        let leaf = calibration_table_path(table, path)?;
        if leaf.len() != 2 || !leaf.contains_key("value") || !leaf.contains_key("evidence_case_id")
        {
            return Err(format!(
                "{table_name}.{path} must contain exactly value and evidence_case_id"
            ));
        }
        let case_id = leaf["evidence_case_id"]
            .as_str()
            .ok_or_else(|| format!("{table_name}.{path}.evidence_case_id must be a string"))?;
        if case_id.trim().is_empty() {
            return Err(format!(
                "{table_name}.{path}.evidence_case_id must not be empty"
            ));
        }
    }
    Ok(())
}

/// Resolve a dotted calibration path to its evidence leaf table.
///
/// # Errors
///
/// Returns a message when any path segment is absent or not a table.
fn calibration_table_path<'a>(
    table: &'a toml::Table,
    path: &str,
) -> Result<&'a toml::Table, String> {
    let mut current = table;
    let mut segments = path.split('.').peekable();
    while let Some(segment) = segments.next() {
        let value = current
            .get(segment)
            .ok_or_else(|| format!("missing required calibration field {path}"))?;
        let next = value
            .as_table()
            .ok_or_else(|| format!("calibration field {path} must be an evidence table"))?;
        if segments.peek().is_none() {
            return Ok(next);
        }
        current = next;
    }
    Err(format!("invalid empty calibration path {path}"))
}

/// Resolve the measured value stored at a required proposal path.
///
/// # Errors
///
/// Returns a message when the evidence leaf or its value is absent.
fn calibration_evidence_value<'a>(
    table: &'a toml::Table,
    path: &str,
) -> Result<&'a toml::Value, String> {
    calibration_table_path(table, path)?
        .get("value")
        .ok_or_else(|| format!("calibration field {path} is missing value"))
}

/// Role selection and nested runtime bounds for Bifrost.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BifrostRuntimeConfig {
    /// Portable absolute resource caps consumed by the Bifrost-owned detector.
    #[serde(default)]
    pub resources: BifrostResourceConfig,
    /// Scribe runtime bounds.
    #[serde(default)]
    pub scribe: ScribeRuntimeConfig,
    /// Oracle runtime bounds.
    #[serde(default)]
    pub oracle: OracleRuntimeConfig,
    /// Storage I/O bounds applied by this node's one Bifrost storage owner.
    #[serde(default)]
    pub storage: BifrostStorageIoConfig,
    /// Role-neutral private peer plane shared by Scribe and Oracle.
    #[serde(default)]
    pub peer: BifrostPeerConfig,
    /// Local root for every Bifrost-managed path, set only by `WYRD_BIFROST_DATA_DIR`.
    #[serde(skip)]
    pub data_dir: Option<PathBuf>,
}

impl BifrostRuntimeConfig {
    /// Projects the resource and Scribe worker settings onto the checked
    /// resource policy.
    ///
    /// This is the only translation from server configuration to Bifrost
    /// resource planning, so boot and tests resolve the same shared cap and
    /// worker counts from the same fields. Validation happens where the policy
    /// meets an observation, never here.
    #[must_use]
    pub fn resource_policy(
        &self,
        roles: std::collections::BTreeSet<vala_bifrost_redux::resources::BifrostRole>,
        scratch_root: Option<PathBuf>,
        volume_roots: Option<vala_bifrost_redux::resources::BifrostVolumeRoots>,
    ) -> vala_bifrost_redux::resources::BifrostResourcePolicy {
        let resources = &self.resources;
        vala_bifrost_redux::resources::BifrostResourcePolicy {
            roles,
            process_memory_limit_bytes: resources.process_memory_limit_bytes,
            server_memory_min_bytes: resources.server_memory_min_bytes,
            bifrost_memory_limit_bytes: resources.memory_limit_bytes,
            scratch_limit_bytes: resources.scratch_limit_bytes,
            effective_cpu: resources.effective_cpu,
            scribe_workers: self.scribe.worker_overrides(),
            oracle_query_slot_limit: resources.oracle_query_slot_limit,
            oracle_partition_scan_bytes: resources.oracle_partition_scan_bytes,
            scratch_root,
            volume_roots,
        }
    }

    /// Resolved local Bifrost data root: the environment override, else `.wyrd/bifrost`.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        self.data_dir
            .as_deref()
            .unwrap_or(Path::new(DEFAULT_BIFROST_DATA_DIR))
    }
}

/// Explicit peer mode: the private Bifrost listener and its mTLS transport.
///
/// Absent by default. A process without it runs its co-located Scribe,
/// Oracle, and Forge in-process and opens no private socket. Peer mode is
/// enabled by supplying both `address` and `tls_dir`, even for the first of
/// several replicas; each replica publishes its own address through the
/// existing fenced `vala.cluster_nodes` membership.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BifrostPeerConfig {
    /// Socket address the private peer listener binds.
    #[serde(default = "default_peer_bind")]
    pub bind: SocketAddr,
    /// Runtime-supplied `host:port` peers dial this replica at.
    ///
    /// Published as `https://{address}`; never inferred from `bind`.
    #[serde(default)]
    pub address: Option<String>,
    /// Directory holding the cluster bundle: `ca.crt`, `tls.crt`, `tls.key`.
    #[serde(default)]
    pub tls_dir: Option<PathBuf>,
}

impl Default for BifrostPeerConfig {
    /// Produces the disabled peer plane of the default single-process target.
    fn default() -> Self {
        Self {
            bind: default_peer_bind(),
            address: None,
            tls_dir: None,
        }
    }
}

impl BifrostPeerConfig {
    /// Reports whether any peer-mode input was supplied.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.address.is_some() || self.tls_dir.is_some()
    }

    /// Returns the membership URI for a validated peer address.
    #[must_use]
    pub fn advertised_uri(&self) -> Option<String> {
        self.address
            .as_ref()
            .map(|address| format!("https://{address}"))
    }

    /// Reads the cluster bundle when peer mode is enabled.
    ///
    /// Returns `Ok(None)` for the default in-process deployment, which reads no
    /// certificate files and opens no peer socket.
    ///
    /// # Errors
    ///
    /// Returns a message naming the file when any of `ca.crt`, `tls.crt`, or
    /// `tls.key` cannot be read, or when the key is not UTF-8 PEM text.
    pub fn read_bundle(&self) -> Result<Option<PeerTlsBundle>, String> {
        let Some(dir) = self.tls_dir.as_deref().filter(|_| self.is_enabled()) else {
            return Ok(None);
        };
        let read = |name: &str| {
            let path = dir.join(name);
            std::fs::read(&path)
                .map_err(|error| format!("failed to read peer TLS {}: {error}", path.display()))
        };
        let private_key = String::from_utf8(read("tls.key")?)
            .map_err(|_| "peer TLS tls.key is not PEM text".to_owned())?;
        Ok(Some(PeerTlsBundle {
            ca_certificate: read("ca.crt")?,
            certificate_chain: read("tls.crt")?,
            private_key: secrecy::SecretString::from(private_key),
        }))
    }

    /// Validates the explicit peer-mode inputs.
    ///
    /// Every target that runs in peer mode opens the private listener, so peer
    /// mode takes both `address` and `tls_dir` or neither.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Invalid`] when only one of `address` and
    /// `tls_dir` is supplied, `tls_dir` is empty, or `address` is not a bare
    /// `host:port`.
    fn validate(&self) -> Result<(), ConfigError> {
        let (address, tls_dir) = match (&self.address, &self.tls_dir) {
            (None, None) => return Ok(()),
            (Some(address), Some(tls_dir)) => (address, tls_dir),
            _ => {
                return Err(ConfigError::Invalid {
                    message: "peer mode requires both WYRD_PEER_ADDRESS and WYRD_PEER_TLS_DIR"
                        .to_owned(),
                });
            }
        };
        if tls_dir.as_os_str().is_empty() {
            return Err(ConfigError::Invalid {
                message: "WYRD_PEER_TLS_DIR must name a directory".to_owned(),
            });
        }
        let parsed = url::Url::parse(&format!("https://{address}")).ok();
        let bare_host_port = parsed.as_ref().is_some_and(|url| {
            url.host_str().is_some_and(|host| !host.is_empty())
                && url.port().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
                && !address.ends_with('/')
        });
        if !bare_host_port {
            return Err(ConfigError::Invalid {
                message: format!("WYRD_PEER_ADDRESS must be host:port, got {address:?}"),
            });
        }
        Ok(())
    }
}

/// Fixed DNS identity every peer leaf certificate carries and every peer dials.
///
/// The dedicated cluster CA plus this one name is the whole peer trust model:
/// it admits a trusted cluster process, never a tenant.
pub const PEER_SERVER_NAME: &str = "wyrd-peer";

/// The PEM cluster bundle read from [`BifrostPeerConfig::tls_dir`].
pub struct PeerTlsBundle {
    /// Dedicated cluster CA certificate (`ca.crt`).
    pub ca_certificate: Vec<u8>,
    /// This replica's leaf certificate chain (`tls.crt`).
    pub certificate_chain: Vec<u8>,
    /// This replica's private key (`tls.key`).
    pub private_key: secrecy::SecretString,
}

/// Canonical deployed private peer port.
///
/// Public gRPC keeps `50051`; the private peer plane is a separate socket on
/// `50052` so a Service or NetworkPolicy can name exactly one of them.
fn default_peer_bind() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 50052))
}

/// Reports whether two listener binds would contend for the same socket.
///
/// Equal ports collide when the addresses are equal or either one is the
/// unspecified wildcard, because a wildcard listener also claims the port on
/// every specific address (`0.0.0.0:50052` against `127.0.0.1:50052`).
fn binds_overlap(left: SocketAddr, right: SocketAddr) -> bool {
    left.port() == right.port()
        && (left.ip() == right.ip() || left.ip().is_unspecified() || right.ip().is_unspecified())
}

/// Optional storage I/O bounds for this node's one Bifrost storage owner.
///
/// Every field is optional and resolved against the node's managed memory and
/// selected roles at boot, so an unset deployment gets validated defaults and a
/// stated one fails boot rather than clamping silently. Connect-time and
/// HTTP-pool settings are deliberately absent: the already-built
/// `StorageHandle` owns the client, and a second place to configure it would be
/// a second answer to the same question.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BifrostStorageIoConfig {
    /// Per-attempt backend request timeout in milliseconds.
    #[serde(default)]
    pub request_timeout_ms: Option<u64>,
    /// Retries allowed after the first attempt of an idempotent read.
    #[serde(default)]
    pub max_retries: Option<u32>,
    /// Total wall-clock ceiling across one read's attempts, in milliseconds.
    #[serde(default)]
    pub max_retry_elapsed_ms: Option<u64>,
    /// Node-wide ceiling on concurrent backend requests.
    #[serde(default)]
    pub max_concurrent_requests: Option<usize>,
    /// Decoded Parquet metadata cache budget in bytes; zero disables it.
    #[serde(default)]
    pub metadata_cache_bytes: Option<u64>,
    /// Parquet byte-range cache budget in bytes; zero disables it.
    #[serde(default)]
    pub data_cache_bytes: Option<u64>,
}

impl BifrostStorageIoConfig {
    /// Projects this configuration onto the Bifrost storage owner's own shape.
    ///
    /// The server config is the operator-facing surface; the validated policy
    /// lives with the owner that enforces it, and this is the single conversion
    /// between them.
    #[must_use]
    pub const fn to_storage_config(self) -> vala_bifrost_redux::storage::BifrostStorageConfig {
        vala_bifrost_redux::storage::BifrostStorageConfig {
            request_timeout_ms: self.request_timeout_ms,
            max_retries: self.max_retries,
            max_retry_elapsed_ms: self.max_retry_elapsed_ms,
            max_concurrent_requests: self.max_concurrent_requests,
            metadata_cache_bytes: self.metadata_cache_bytes,
            data_cache_bytes: self.data_cache_bytes,
        }
    }
}

/// Optional absolute caps for portable Bifrost resource discovery.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BifrostResourceConfig {
    /// Optional ceiling on this process's memory, below detected host memory.
    ///
    /// Every capability's memory comes from one process ledger: this value
    /// less [`Self::server_memory_min_bytes`]. Processes sharing a host or a
    /// container allocation must each set a non-overlapping ceiling, because
    /// host memory cannot assign them disjoint budgets. A value may only
    /// lower the detected host memory.
    /// `WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES` overrides it.
    #[serde(default)]
    pub process_memory_limit_bytes: Option<usize>,
    /// Optional lower cap on the one shared Bifrost memory budget.
    ///
    /// Unset, the cap is the detected process memory limit less
    /// [`Self::server_memory_min_bytes`]. A value may only lower that figure;
    /// boot refuses zero or anything above it rather than clamping.
    #[serde(default)]
    pub memory_limit_bytes: Option<usize>,
    /// Minimum process memory left to non-Bifrost server work, in bytes.
    ///
    /// Defaults to 1 GiB and may only rise. It is accounting headroom, not a
    /// reservation or a server cap; boot refuses a value below the default or
    /// one that leaves Bifrost no memory.
    #[serde(default)]
    pub server_memory_min_bytes: Option<usize>,
    /// Optional disposable scratch cap; filesystem availability may be tighter.
    #[serde(default)]
    pub scratch_limit_bytes: Option<u64>,
    /// Optional effective CPU cap; available parallelism may be tighter.
    #[serde(default)]
    pub effective_cpu: Option<usize>,
    /// Optional Oracle query slot-unit concurrency limit for this node.
    ///
    /// Unlike the caps above this is a capacity decision rather than a detected
    /// bound, so it may raise as well as lower the default. Leaving it unset
    /// derives twice effective CPU, never below the portable slot-unit floor.
    #[serde(default)]
    pub oracle_query_slot_limit: Option<usize>,
    /// Optional scanned bytes that earn one Oracle execution partition.
    ///
    /// Oracle sizes each query's partitions from the bytes it scans, and the
    /// Scribe follower deals live batches by the same value. Unset keeps
    /// 24 MiB; zero is refused.
    /// `WYRD_BIFROST_ORACLE_PARTITION_SCAN_BYTES` overrides it.
    #[serde(default)]
    pub oracle_partition_scan_bytes: Option<u64>,
}

fn default_scribe_wal_io_threads() -> usize {
    4
}

/// Returns the default for [`ScribeRuntimeConfig::ingest_request_bytes`].
fn default_ingest_request_bytes() -> usize {
    vala_bifrost_redux::gate::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES
}

/// Returns the default for [`ScribeRuntimeConfig::outbox_capacity`].
fn default_outbox_capacity() -> usize {
    crate::scribe_outbox::SCRIBE_CAPACITY
}

/// Returns the default for [`ScribeRuntimeConfig::outbox_bytes`].
fn default_outbox_bytes() -> usize {
    crate::scribe_outbox::SCRIBE_BYTES
}

/// Bytes in one megabyte of the megabyte-valued Scribe size settings.
const SCRIBE_MEGABYTE: u64 = 1024 * 1024;

/// Returns the default for [`ScribeRuntimeConfig::shard_count`].
fn default_scribe_shard_count() -> usize {
    vala_bifrost_redux::scribe::geometry::DEFAULT_SHARD_COUNT
}

/// Returns the default for [`ScribeRuntimeConfig::max_file_retention_time`].
fn default_scribe_max_file_retention_time() -> u64 {
    vala_bifrost_redux::scribe::geometry::DEFAULT_GENERATION_MAX_AGE.as_secs()
}

/// Returns the immutable V1 event-day hard maximum.
fn default_ingest_time_partitions() -> usize {
    vala_bifrost_redux::gate::limits::OTLP_WIRE_LIMITS.time_partitions
}

/// Returns the immutable V1 WAL-workspace hard maximum.
fn default_ingest_wal_workspace_bytes() -> usize {
    vala_bifrost_redux::gate::limits::BIFROST_WAL_WORKSPACE_LIMIT_BYTES
}

impl Default for ScribeRuntimeConfig {
    fn default() -> Self {
        Self {
            coordination_threads: None,
            ingress_cpu_threads: None,
            persistence_cpu_threads: None,
            wal_io_threads: default_scribe_wal_io_threads(),
            ingest_request_bytes: default_ingest_request_bytes(),
            outbox_capacity: default_outbox_capacity(),
            outbox_bytes: default_outbox_bytes(),
            shard_count: default_scribe_shard_count(),
            max_file_size_on_disk: None,
            max_file_size_in_memory: None,
            max_file_retention_time: default_scribe_max_file_retention_time(),
            seal_key_early_seal_bytes: None,
            seal_key_max_age_secs: None,
            ingest_time_partitions: default_ingest_time_partitions(),
            ingest_wal_workspace_bytes: default_ingest_wal_workspace_bytes(),
        }
    }
}

impl ScribeRuntimeConfig {
    /// The smallest `outbox_capacity` whose reserved share,
    /// [`wyrd_runtime::outbox::RESERVED_SHARE`] of it rounded down, holds
    /// every object inventory fact boot stages while creating the built-in
    /// tables; see [`crate::components::platform::builtins::BOOT_INVENTORY_FACTS`].
    pub const MIN_OUTBOX_CAPACITY: usize = {
        let (taken, of) = wyrd_runtime::outbox::RESERVED_SHARE;
        (crate::components::platform::builtins::BOOT_INVENTORY_FACTS * of).div_ceil(taken)
    };

    /// WAL IO workers boot starts: `wal_io_threads`, raised to one per shard.
    ///
    /// Each shard's group commit holds a worker for its blocking append and
    /// `fdatasync`, so fewer workers than shards queue one shard's append
    /// behind another shard's sync.
    #[must_use]
    pub fn wal_io_workers(&self) -> usize {
        self.wal_io_threads.max(self.shard_count)
    }

    /// The worker counts set explicitly, which the resource plan applies over
    /// its CPU-derived defaults.
    #[must_use]
    pub const fn worker_overrides(&self) -> ScribeWorkerOverrides {
        ScribeWorkerOverrides {
            coordination_threads: self.coordination_threads,
            ingress_cpu_threads: self.ingress_cpu_threads,
            persistence_cpu_threads: self.persistence_cpu_threads,
        }
    }

    /// Validate that every configured bound can provide bounded operation.
    ///
    /// # Errors
    ///
    /// Returns a field-specific boot error when a thread, ingest, or outbox
    /// bound is zero, a frozen cardinality bound exceeds its immutable V1 maximum, the
    /// configured request cannot be represented by tonic/WAL v4 framing, a
    /// shard count, file size, or retention time is zero or a size overflows
    /// bytes. Geometry coherence depends on Forge's resolved target, so
    /// [`Self::scribe_geometry`] refuses it separately.
    pub fn validate(&self) -> Result<(), String> {
        let thread_values = [
            ("coordination_threads", self.coordination_threads),
            ("ingress_cpu_threads", self.ingress_cpu_threads),
            ("persistence_cpu_threads", self.persistence_cpu_threads),
            ("wal_io_threads", Some(self.wal_io_threads)),
        ];
        if let Some((name, _value)) = thread_values
            .into_iter()
            .find(|(_, value)| *value == Some(0))
        {
            return Err(format!("scribe.{name} must be at least 1"));
        }
        let rotation_values = [
            (
                "shard_count",
                u64::try_from(self.shard_count).unwrap_or(u64::MAX),
            ),
            (
                "max_file_size_on_disk",
                self.max_file_size_on_disk.unwrap_or(1),
            ),
            (
                "max_file_size_in_memory",
                self.max_file_size_in_memory.unwrap_or(1),
            ),
            ("max_file_retention_time", self.max_file_retention_time),
        ];
        if let Some((name, _value)) = rotation_values.into_iter().find(|(_, value)| *value == 0) {
            return Err(format!("scribe.{name} must be at least 1"));
        }
        for (name, megabytes) in [
            (
                "max_file_size_on_disk",
                self.max_file_size_on_disk.unwrap_or(1),
            ),
            (
                "max_file_size_in_memory",
                self.max_file_size_in_memory.unwrap_or(1),
            ),
        ] {
            if megabytes.checked_mul(SCRIBE_MEGABYTE).is_none() {
                return Err(format!("scribe.{name} megabytes overflow a byte count"));
            }
        }
        if self.seal_key_max_age_secs == Some(0) {
            return Err("scribe.seal_key_max_age_secs must be at least 1".to_owned());
        }
        if self.ingest_request_bytes == 0 {
            return Err("scribe.ingest_request_bytes must be at least 1".to_owned());
        }
        if self.outbox_capacity < Self::MIN_OUTBOX_CAPACITY {
            return Err(format!(
                "scribe.outbox_capacity must be at least {}: three quarters of it must hold \
                 the {} object inventory facts boot stages while creating the built-in tables",
                Self::MIN_OUTBOX_CAPACITY,
                crate::components::platform::builtins::BOOT_INVENTORY_FACTS,
            ));
        }
        if self.outbox_bytes == 0 {
            return Err("scribe.outbox_bytes must be at least 1".to_owned());
        }
        if self
            .ingest_request_bytes
            .checked_mul(vala_bifrost_redux::gate::limits::BIFROST_INGEST_EXPANSION_FACTOR)
            .is_none()
        {
            return Err(
                "scribe.ingest_request_bytes times the expanded-data factor exceeds usize"
                    .to_owned(),
            );
        }
        if u32::try_from(self.ingest_request_bytes).is_err() {
            return Err(
                "scribe.ingest_request_bytes exceeds WAL v4 payload representability".to_owned(),
            );
        }
        let ingest_values = [
            (
                "ingest_time_partitions",
                self.ingest_time_partitions,
                default_ingest_time_partitions(),
            ),
            (
                "ingest_wal_workspace_bytes",
                self.ingest_wal_workspace_bytes,
                default_ingest_wal_workspace_bytes(),
            ),
        ];
        if let Some((name, _, _)) = ingest_values.iter().find(|(_, value, _)| *value == 0) {
            return Err(format!("scribe.{name} must be at least 1"));
        }
        if let Some((name, value, maximum)) = ingest_values
            .iter()
            .find(|(_, value, maximum)| value > maximum)
        {
            return Err(format!(
                "scribe.{name} must not exceed the V1 hard maximum {maximum} (got {value})"
            ));
        }
        Ok(())
    }

    /// Derives the validated independent Scribe geometry from this configuration.
    ///
    /// This is the single conversion from operator-facing megabyte and
    /// second fields into the checked [`ScribeGeometry`] the Scribe runtime
    /// owns, so no caller can assemble an unvalidated geometry of its own.
    /// The memtable budget is `max_file_size_in_memory` when set, otherwise
    /// half of `bifrost_cap_bytes`, the shared Bifrost memory cap, and never
    /// less than 2 GiB. The retained WAL cap is `max_file_size_on_disk` when
    /// set, otherwise the memtable budget, and one WAL segment is a sixteenth
    /// of it. The staging hot-object target
    /// is the smaller of the 512 MiB default and
    /// `forge_target_file_size_bytes`, Forge's resolved rewrite target, and
    /// never follows the cap.
    ///
    /// # Errors
    ///
    /// Returns the [`ScribeGeometryError`] naming the geometry field that is
    /// zero or out of range, a memtable budget below four hot object targets,
    /// or a per-`SealKey` control that would fire after the key's own trigger. [`Self::validate`] refuses a
    /// megabyte size that overflows bytes; this conversion saturates.
    pub fn scribe_geometry(
        &self,
        forge_target_file_size_bytes: u64,
        bifrost_cap_bytes: u64,
    ) -> Result<ScribeGeometry, ScribeGeometryError> {
        use vala_bifrost_redux::scribe::geometry::{
            DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES, WAL_RETAINED_SEGMENTS,
        };
        let memtable_bytes = self.max_file_size_in_memory.map_or_else(
            || ScribeGeometry::derived_memtable_budget_bytes(bifrost_cap_bytes),
            |megabytes| megabytes.saturating_mul(SCRIBE_MEGABYTE),
        );
        let retained_bytes = self.max_file_size_on_disk.map_or_else(
            || ScribeGeometry::derived_wal_retained_bytes(memtable_bytes),
            |megabytes| megabytes.saturating_mul(SCRIBE_MEGABYTE),
        );
        ScribeGeometry::new(
            self.shard_count,
            retained_bytes / WAL_RETAINED_SEGMENTS,
            memtable_bytes,
            Duration::from_secs(self.max_file_retention_time),
            self.seal_key_early_seal_bytes,
            self.seal_key_max_age_secs.map(Duration::from_secs),
            DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES.min(forge_target_file_size_bytes),
        )?
        .with_wal_retained_bytes(retained_bytes)
    }

    /// Freezes the validated operator-selected limits passed to Gate and Scribe.
    ///
    /// The configured request bytes become the single wire ceiling; the
    /// expanded-data ceiling is derived from it, and the OTLP value depth is a
    /// fixed structural rule rather than an operator setting.
    #[must_use]
    pub fn ingest_limits(&self) -> vala_bifrost_redux::gate::limits::IngestLimits {
        vala_bifrost_redux::gate::limits::IngestLimits {
            max_frame_bytes: self.ingest_request_bytes,
            otlp: vala_bifrost_redux::gate::limits::OtlpWireLimits {
                request_bytes: self.ingest_request_bytes,
                value_depth: vala_bifrost_redux::gate::limits::BIFROST_OTLP_VALUE_DEPTH_LIMIT,
                time_partitions: self.ingest_time_partitions,
            },
            wal_workspace_bytes: self.ingest_wal_workspace_bytes,
        }
    }
}

/// The Prometheus-compatible backend platform Performance reads fleet history
/// from (`[platform_metrics]`).
///
/// The URL comes from TOML or `WYRD_PLATFORM_METRICS_URL`; the bearer token
/// only from `WYRD_PLATFORM_METRICS_BEARER_TOKEN_FILE` or
/// `WYRD_PLATFORM_METRICS_BEARER_TOKEN`, never TOML. Neither is accepted
/// from a request or returned to a browser. Unset leaves the metric panels
/// reporting an unconfigured source.
#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformMetricsConfig {
    /// Base URL of the backend's HTTP API, `http` or `https`.
    #[serde(default)]
    pub url: Option<String>,
    /// Bearer token the backend requires; environment or file only.
    #[serde(skip)]
    pub bearer_token: Option<SecretString>,
}

impl PlatformMetricsConfig {
    /// The validated backend base URL, or `None` when unconfigured.
    ///
    /// The URL is operator configuration: it must be `http` or `https` and
    /// carry no userinfo, query or fragment, so no credential rides in it
    /// and the API path joins cleanly.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] naming the field, never its value.
    pub fn endpoint(&self) -> Result<Option<url::Url>, ConfigError> {
        let Some(raw) = &self.url else {
            return Ok(None);
        };
        let invalid = |reason: &str| ConfigError::Invalid {
            message: format!("platform_metrics.url {reason}"),
        };
        let mut url = url::Url::parse(raw).map_err(|_| invalid("is not a URL"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(invalid("must use http or https"));
        }
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid("must not carry credentials, a query or a fragment"));
        }
        if !url.path().ends_with('/') {
            let path = format!("{}/", url.path());
            url.set_path(&path);
        }
        Ok(Some(url))
    }
}

impl Debug for PlatformMetricsConfig {
    /// Redacting debug: prints the URL and whether a token is present.
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlatformMetricsConfig")
            .field("url", &self.url)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Prometheus metrics server configuration.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsConfig {
    /// Whether to bind the metrics listener. Defaults to true.
    #[serde(default = "default_metrics_enabled")]
    pub enabled: bool,
    /// Explicit bind address. When `None`, resolves to loopback on the HTTP
    /// port + 1. The endpoint is unauthenticated, so the default deliberately
    /// stays on loopback rather than inheriting the (possibly public) HTTP IP.
    #[serde(default)]
    pub bind: Option<SocketAddr>,
    /// Whether this process installs the benchmark recorder instead of the
    /// Prometheus recorder: its metrics listener then serves the read-only
    /// benchmark snapshot, `GET /benchmark/snapshot`, and no `/metrics`
    /// exposition. Defaults to false; only a benchmark-owned server enables
    /// it, and it requires a loopback bind and a `bench` build.
    #[serde(default)]
    pub benchmark_snapshot: bool,
}

fn default_metrics_enabled() -> bool {
    true
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            enabled: default_metrics_enabled(),
            bind: None,
            benchmark_snapshot: false,
        }
    }
}

/// Verification runtime configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationConfig {
    /// Whether an API-serving process runs the verification runtime.
    ///
    /// Defaults to true; the scheduler and runner coordinate through the
    /// durable queue, so every replica may run them.
    #[serde(default = "default_verification_enabled")]
    pub enabled: bool,
    /// `verify` calls one process runs at once; unset keeps the default.
    /// `WYRD_VERIFICATION_DIRECT_EXECUTIONS` overrides it.
    #[serde(default)]
    pub direct_executions: Option<usize>,
    /// Queued executions one process runs at once; unset keeps the default.
    /// `WYRD_VERIFICATION_QUEUED_EXECUTIONS` overrides it.
    #[serde(default)]
    pub queued_executions: Option<usize>,
    /// Ceiling of one queued execution from its first claim, in
    /// milliseconds; unset keeps the default.
    /// `WYRD_VERIFICATION_EXECUTION_TIMEOUT_MS` overrides it.
    #[serde(default)]
    pub execution_timeout_ms: Option<u64>,
    /// Gateway model calls every `verify` call and queued execution of one
    /// process make at once; unset keeps the default.
    /// `WYRD_VERIFICATION_MODEL_CALLS` overrides it.
    #[serde(default)]
    pub model_calls: Option<usize>,
    /// The resolved Deployment limits: defaults, then the file capacities
    /// above, then `WYRD_VERIFICATION_*`, validated at startup.
    #[serde(skip)]
    pub limits: HostedLimits,
    /// The resolved runtime bounds; only the queued execution slots and the
    /// queued execution deadline are configurable, resolved as `limits` is.
    #[serde(skip)]
    pub runtime: RuntimeLimits,
}

/// Serde default for [`VerificationConfig::enabled`].
fn default_verification_enabled() -> bool {
    true
}

impl Default for VerificationConfig {
    /// The runtime is enabled with default limits.
    fn default() -> Self {
        Self {
            enabled: default_verification_enabled(),
            direct_executions: None,
            queued_executions: None,
            execution_timeout_ms: None,
            model_calls: None,
            limits: HostedLimits::default(),
            runtime: RuntimeLimits::default(),
        }
    }
}

impl VerificationConfig {
    /// Resolve [`Self::limits`] and [`Self::runtime`]: the approved defaults,
    /// then each execution capacity and the queued
    /// deadline from its `WYRD_VERIFICATION_*` variable when set, else from
    /// the file; then every other `WYRD_VERIFICATION_*` Deployment limit;
    /// then refuse inconsistent merged limits, whatever their source.
    ///
    /// Each value is checked only once it wins, so a valid variable repairs
    /// a stale file value. Each limit is a positive integer; `_MIB`/`_KIB`
    /// are binary units and `_ms`/`_MS` milliseconds. Admission counts must
    /// fit a semaphore, and the queued deadline must be a timestamp from now. Unset values keep
    /// the approved defaults.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] naming a winning file value that is
    /// zero, overflows its unit, or exceeds its runtime representation,
    /// [`ConfigError::BadEnvVar`] naming a variable that is empty, not a
    /// positive integer, overflows its unit, or exceeds its runtime
    /// representation, and [`ConfigError::Invalid`] naming the variables of
    /// an inconsistent pair.
    pub fn resolve_limits(&mut self) -> Result<(), ConfigError> {
        /// One kibibyte.
        const KIB: u64 = 1024;
        /// One mebibyte.
        const MIB: u64 = 1024 * KIB;
        let limits = &mut self.limits;
        set_count(
            "verification.model_calls",
            self.model_calls,
            "WYRD_VERIFICATION_MODEL_CALLS",
            Semaphore::MAX_PERMITS,
            &mut limits.model_calls,
        )?;
        set_count(
            "verification.direct_executions",
            self.direct_executions,
            "WYRD_VERIFICATION_DIRECT_EXECUTIONS",
            Semaphore::MAX_PERMITS,
            &mut limits.direct_executions,
        )?;
        set_count(
            "verification.queued_executions",
            self.queued_executions,
            "WYRD_VERIFICATION_QUEUED_EXECUTIONS",
            Semaphore::MAX_PERMITS,
            &mut self.runtime.execution_slots,
        )?;
        if let Some(timeout) = Selected::of(
            "verification.execution_timeout_ms",
            self.execution_timeout_ms,
            "WYRD_VERIFICATION_EXECUTION_TIMEOUT_MS",
        )? {
            self.runtime.execution_timeout = timeout.deadline()?;
        }
        set_scaled(
            "WYRD_VERIFICATION_MONTY_MIN_WORKERS",
            1,
            &mut limits.monty_min_workers,
        )?;
        set_scaled(
            "WYRD_VERIFICATION_MONTY_MEMORY_MIB",
            MIB,
            &mut limits.monty_memory_bytes,
        )?;
        set_millis(
            "WYRD_VERIFICATION_CODE_TIMEOUT_MS",
            &mut limits.code_timeout,
        )?;
        set_millis(
            "WYRD_VERIFICATION_AGENT_CODE_BUDGET_MS",
            &mut limits.agent_code_budget,
        )?;
        set_scaled(
            "WYRD_VERIFICATION_FILE_MAX_MIB",
            MIB,
            &mut limits.file_max_bytes,
        )?;
        set_scaled(
            "WYRD_VERIFICATION_FILES_MAX_MIB",
            MIB,
            &mut limits.files_max_bytes,
        )?;
        set_scaled(
            "WYRD_VERIFICATION_PUBLICATIONS_MAX",
            1,
            &mut limits.publications_max,
        )?;
        set_scaled(
            "WYRD_VERIFICATION_ARCHIVE_MAX_MIB",
            MIB,
            &mut limits.archive_max_bytes,
        )?;
        set_scaled(
            "WYRD_VERIFICATION_ARCHIVE_MAX_ENTRIES",
            1,
            &mut limits.archive_max_entries,
        )?;
        set_scaled(
            "WYRD_VERIFICATION_ARCHIVE_MAX_RATIO",
            1,
            &mut limits.archive_max_ratio,
        )?;
        set_scaled(
            "WYRD_VERIFICATION_EXTRACT_MAX_PAGES",
            1,
            &mut limits.extract_max_pages,
        )?;
        set_scaled(
            "WYRD_VERIFICATION_EXTRACT_TEXT_MAX_MIB",
            MIB,
            &mut limits.extract_text_max_bytes,
        )?;
        set_scaled(
            "WYRD_VERIFICATION_SCRATCH_MAX_MIB",
            MIB,
            &mut limits.scratch_max_bytes,
        )?;
        set_scaled(
            "WYRD_VERIFICATION_WORK_WRITE_MAX_MIB",
            MIB,
            &mut limits.work_write_max_bytes,
        )?;
        set_scaled(
            "WYRD_VERIFICATION_TOOL_RESULT_MAX_KIB",
            KIB,
            &mut limits.tool_result_max_bytes,
        )?;
        set_scaled(
            "WYRD_VERIFICATION_TOOL_ARGUMENT_MAX_KIB",
            KIB,
            &mut limits.tool_argument_max_bytes,
        )?;
        set_scaled(
            "WYRD_VERIFICATION_AGENT_TOOL_MAX_CALLS",
            1,
            &mut limits.agent_tool_max_calls,
        )?;
        set_millis("WYRD_VERIFICATION_TIMEOUT_MS", &mut limits.verify_timeout)?;
        let inconsistent = [
            (
                limits.file_max_bytes > limits.files_max_bytes,
                "WYRD_VERIFICATION_FILE_MAX_MIB exceeds WYRD_VERIFICATION_FILES_MAX_MIB",
            ),
            (
                limits.work_write_max_bytes > limits.scratch_max_bytes,
                "WYRD_VERIFICATION_WORK_WRITE_MAX_MIB exceeds WYRD_VERIFICATION_SCRATCH_MAX_MIB",
            ),
        ];
        if let Some((_, message)) = inconsistent.into_iter().find(|(bad, _)| *bad) {
            return Err(ConfigError::Invalid {
                message: message.to_owned(),
            });
        }
        Ok(())
    }
}

/// One verification setting's winning raw value, before unit conversion:
/// its environment variable when set, else its server TOML file value, so a
/// valid override repairs a stale file value and a refusal names the input
/// that won.
struct Selected<'a> {
    /// The environment variable or TOML key the value came from.
    name: &'a str,
    /// Whether `name` is an environment variable.
    env: bool,
    /// The positive value.
    value: u64,
}

impl<'a> Selected<'a> {
    /// Select the positive integer in `key` over the file's `value` for
    /// `file_key`; `None` when neither is set.
    ///
    /// # Errors
    /// Returns [`ConfigError::BadEnvVar`] when `key` is set but empty or not
    /// a positive integer, and [`ConfigError::Invalid`] naming `file_key`
    /// when the file's value wins and is zero.
    fn of(
        file_key: &'a str,
        value: Option<u64>,
        key: &'a str,
    ) -> Result<Option<Self>, ConfigError> {
        if let Some(value) = env_positive(key)? {
            return Ok(Some(Self {
                name: key,
                env: true,
                value,
            }));
        }
        match value {
            Some(0) => Err(ConfigError::Invalid {
                message: format!("{file_key} must be positive"),
            }),
            value => Ok(value.map(|value| Self {
                name: file_key,
                env: false,
                value,
            })),
        }
    }

    /// The refusal of this value as its source's error, `reason` saying why.
    fn refuse(&self, reason: &str) -> ConfigError {
        let value = self.value;
        if self.env {
            ConfigError::BadEnvVar {
                key: self.name.to_owned(),
                message: format!("{value} {reason}"),
            }
        } else {
            ConfigError::Invalid {
                message: format!("{} {value} {reason}", self.name),
            }
        }
    }

    /// This millisecond count as a queued execution deadline. The runner
    /// binds it as signed milliseconds, PostgreSQL adds it to the statement
    /// time as an interval, and the queue reads that timestamp back as a
    /// `DateTime<Utc>`; a timestamp from now that fits `DateTime<Utc>` also
    /// fits the interval's signed microseconds.
    ///
    /// # Errors
    /// Returns this value's refusal when it exceeds signed milliseconds or
    /// ends past the latest `DateTime<Utc>` from now.
    fn deadline(&self) -> Result<Duration, ConfigError> {
        let timeout = Duration::from_millis(self.value);
        TimeDelta::from_std(timeout)
            .ok()
            .and_then(|delta| Utc::now().checked_add_signed(delta))
            .map(|_| timeout)
            .ok_or_else(|| self.refuse("cannot be represented as a queued execution deadline"))
    }
}

/// Overwrite `target` with the winning count of `key` or the file's `value`
/// for `file_key`, refusing one above `max`.
///
/// # Errors
/// Returns every error of [`Selected::of`], and the winner's refusal when it
/// exceeds `max`.
fn set_count(
    file_key: &str,
    value: Option<usize>,
    key: &str,
    max: usize,
    target: &mut usize,
) -> Result<(), ConfigError> {
    let value = value.map(|count| u64::try_from(count).unwrap_or(u64::MAX));
    if let Some(selected) = Selected::of(file_key, value, key)? {
        *target = usize::try_from(selected.value)
            .ok()
            .filter(|count| *count <= max)
            .ok_or_else(|| selected.refuse(&format!("exceeds the runtime's limit of {max}")))?;
    }
    Ok(())
}

/// Overwrite `target` with the positive integer in `key` times `unit`.
///
/// # Errors
/// Returns [`ConfigError::BadEnvVar`] when the value is empty, not a positive
/// integer, or overflows `T` once scaled.
fn set_scaled<T: TryFrom<u64>>(key: &str, unit: u64, target: &mut T) -> Result<(), ConfigError> {
    if let Some(value) = env_positive(key)? {
        *target = value
            .checked_mul(unit)
            .and_then(|scaled| T::try_from(scaled).ok())
            .ok_or_else(|| ConfigError::BadEnvVar {
                key: key.to_owned(),
                message: format!("{value} overflows the limit's range"),
            })?;
    }
    Ok(())
}

/// Overwrite `target` with the positive millisecond count in `key`.
///
/// # Errors
/// Returns [`ConfigError::BadEnvVar`] when the value is empty or not a
/// positive integer.
fn set_millis(key: &str, target: &mut Duration) -> Result<(), ConfigError> {
    if let Some(millis) = env_positive(key)? {
        *target = Duration::from_millis(millis);
    }
    Ok(())
}

/// The positive integer in `key`, or `None` when unset.
///
/// # Errors
/// Returns [`ConfigError::BadEnvVar`] when the value is empty, zero, or not
/// an unsigned integer.
fn env_positive(key: &str) -> Result<Option<u64>, ConfigError> {
    let Some(value) = env_opt(key)? else {
        return Ok(None);
    };
    match value.parse::<u64>() {
        Ok(parsed) if parsed > 0 => Ok(Some(parsed)),
        _ => Err(ConfigError::BadEnvVar {
            key: key.to_owned(),
            message: format!("expected a positive integer, got {value:?}"),
        }),
    }
}

/// Shared social sign-in provider endpoints (`[social]`).
///
/// Every field is optional and defaults to the real provider. Development and
/// tests name controlled local providers; production refuses any override, so
/// a shared social client is only ever redeemed at the real provider.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SocialConfig {
    /// Google's OpenID Connect issuer; `https://accounts.google.com` when
    /// unset, and only that in production.
    #[serde(default)]
    pub google_issuer: Option<String>,
    /// GitHub's web root, serving `login/oauth/authorize` and
    /// `login/oauth/access_token`; `https://github.com` when unset, and only
    /// that in production.
    #[serde(default)]
    pub github_url: Option<String>,
    /// GitHub's API root, serving `user`; `https://api.github.com` when
    /// unset, and only that in production.
    #[serde(default)]
    pub github_api_url: Option<String>,
    /// Cloudflare Turnstile's Siteverify endpoint; Cloudflare's own when
    /// unset, and only that in production.
    #[serde(default)]
    pub turnstile_siteverify_url: Option<String>,
}

impl SocialConfig {
    /// Resolve the provider endpoints this deployment talks to.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] when an override is not an issuer URL
    /// or URL, or is set in production.
    pub fn resolve(
        &self,
        production: bool,
    ) -> Result<wyrd_auth::social::SocialEndpoints, ConfigError> {
        let invalid = |message: &str| ConfigError::Invalid {
            message: format!("social: {message}"),
        };
        let mut endpoints = wyrd_auth::social::SocialEndpoints::default();
        if let Some(issuer) = &self.google_issuer {
            if production {
                return Err(invalid("google_issuer cannot be overridden in production"));
            }
            endpoints.google_issuer = wyrd_spec::auth::IssuerUrl::new(issuer)
                .map_err(|_| invalid("google_issuer is not an issuer URL"))?;
        }
        if self.github_url.is_some() || self.github_api_url.is_some() {
            if production {
                return Err(invalid(
                    "GitHub endpoints cannot be overridden in production",
                ));
            }
            let root = |configured: &Option<String>, default: &str, field: &str| {
                url::Url::parse(configured.as_deref().unwrap_or(default))
                    .map_err(|_| invalid(&format!("{field} is not a URL")))
            };
            endpoints.github = wyrd_auth::social::GithubEndpoints::at(
                &root(&self.github_url, "https://github.com/", "github_url")?,
                &root(
                    &self.github_api_url,
                    "https://api.github.com/",
                    "github_api_url",
                )?,
            )
            .map_err(|_| invalid("GitHub endpoints do not form URLs"))?;
        }
        if let Some(siteverify) = &self.turnstile_siteverify_url {
            if production {
                return Err(invalid(
                    "turnstile_siteverify_url cannot be overridden in production",
                ));
            }
            endpoints.turnstile_siteverify = url::Url::parse(siteverify)
                .map_err(|_| invalid("turnstile_siteverify_url is not a URL"))?;
        }
        Ok(endpoints)
    }
}

/// External MCP servers the operator registers and the private destinations
/// the deployment lets them use (`[mcp]`).
///
/// A registration names a tenant and an `Mcp` Card file. Startup declares that
/// Card through the ordinary registry declaration, so it is the same Card a
/// tenant could declare at runtime and is resolved by the same connection
/// owner. No field holds a credential.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpConfig {
    /// `Mcp` Cards declared at startup (`[[mcp.registrations]]`).
    #[serde(default)]
    pub registrations: Vec<McpRegistration>,
    /// Destination policy for every external MCP connection (`[mcp.network]`).
    #[serde(default)]
    pub network: McpNetworkConfig,
}

/// One `Mcp` Card an operator registers for one tenant at startup.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpRegistration {
    /// Slug of the tenant that owns the registration.
    pub tenant_key: TenantSlug,
    /// Path of the `Mcp` Card document.
    pub card: PathBuf,
}

/// Operator-owned destination policy for external MCP connections.
///
/// Only the operator can list an origin here; no Card or runtime request can
/// add one.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpNetworkConfig {
    /// Origins on a private network that registered servers may be reached
    /// at. Metadata and link-local addresses stay refused even when listed.
    #[serde(default)]
    pub private_origins: Vec<wyrd_spec::operator_connection::HttpsOrigin>,
}

/// The deployment's GitHub App (`[github]`, `WYRD_GITHUB_*`).
///
/// Optional: when every field is unset the GitHub integration is unavailable
/// and every other surface runs unchanged. Once any field is set the section
/// must be complete and valid or startup fails. The App's private key,
/// webhook secret and OAuth client secret come only from the environment or
/// a mounted file (`WYRD_GITHUB_APP_PRIVATE_KEY_FILE` /
/// `WYRD_GITHUB_APP_PRIVATE_KEY_PEM`, `WYRD_GITHUB_WEBHOOK_SECRET_FILE` /
/// `WYRD_GITHUB_WEBHOOK_SECRET`, `WYRD_GITHUB_OAUTH_CLIENT_SECRET_FILE` /
/// `WYRD_GITHUB_OAUTH_CLIENT_SECRET`), never TOML.
#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubConfig {
    /// GitHub App id (`WYRD_GITHUB_APP_ID`).
    #[serde(default)]
    pub app_id: Option<u64>,
    /// GitHub App slug (`WYRD_GITHUB_APP_SLUG`).
    #[serde(default)]
    pub slug: Option<String>,
    /// GitHub web origin (`WYRD_GITHUB_WEB_ORIGIN`); `https://github.com`
    /// when unset, and only that in production. Development and tests name a
    /// local GitHub protocol mock.
    #[serde(default)]
    pub web_origin: Option<String>,
    /// GitHub REST API origin (`WYRD_GITHUB_API_ORIGIN`);
    /// `https://api.github.com` when unset, and only that in production.
    #[serde(default)]
    pub api_origin: Option<String>,
    /// This deployment's public base URL (`WYRD_GITHUB_PUBLIC_URL`). The App
    /// is registered with `<public_url>/v1/integrations/github/setup`,
    /// `/callback` and `/webhook`.
    #[serde(default)]
    pub public_url: Option<String>,
    /// The App's OAuth client id (`WYRD_GITHUB_OAUTH_CLIENT_ID`).
    #[serde(default)]
    pub oauth_client_id: Option<String>,
    /// App private key PEM; environment or file only.
    #[serde(skip)]
    pub private_key: Option<SecretString>,
    /// Webhook secret; environment or file only.
    #[serde(skip)]
    pub webhook_secret: Option<SecretString>,
    /// OAuth client secret; environment or file only.
    #[serde(skip)]
    pub oauth_client_secret: Option<SecretString>,
}

impl Debug for GithubConfig {
    /// Redacting debug: prints the nonsecret identity and whether each secret
    /// is present, never a secret.
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubConfig")
            .field("app_id", &self.app_id)
            .field("slug", &self.slug)
            .field("web_origin", &self.web_origin)
            .field("api_origin", &self.api_origin)
            .field("public_url", &self.public_url)
            .field("oauth_client_id", &self.oauth_client_id)
            .field("private_key", &self.private_key.is_some())
            .field("webhook_secret", &self.webhook_secret.is_some())
            .field("oauth_client_secret", &self.oauth_client_secret.is_some())
            .finish()
    }
}

/// A complete, validated GitHub App configuration.
#[derive(Clone)]
pub struct GithubAppSettings {
    /// GitHub App id.
    pub app_id: u64,
    /// GitHub App slug.
    pub slug: String,
    /// GitHub web origin, without a trailing slash.
    pub web_origin: Url,
    /// GitHub REST API base, without a trailing slash.
    pub api_origin: Url,
    /// This deployment's public base URL, without a trailing slash.
    pub public_url: Url,
    /// OAuth client id.
    pub oauth_client_id: String,
    /// OAuth client secret.
    pub oauth_client_secret: SecretString,
    /// The App JWT's RS256 signing key, proven to sign at validation.
    pub signing_key: jsonwebtoken::EncodingKey,
    /// Webhook HMAC secret.
    pub webhook_secret: SecretString,
}

impl Debug for GithubAppSettings {
    /// Redacting debug: prints the App identity and origins, never a secret.
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubAppSettings")
            .field("app_id", &self.app_id)
            .field("slug", &self.slug)
            .field("web_origin", &self.web_origin.as_str())
            .field("api_origin", &self.api_origin.as_str())
            .field("public_url", &self.public_url.as_str())
            .finish_non_exhaustive()
    }
}

impl GithubAppSettings {
    /// The configured GitHub host: the web origin's host, with its port when
    /// not the scheme default. Installation association is scoped to it.
    #[must_use]
    pub fn host(&self) -> String {
        let host = self.web_origin.host_str().unwrap_or_default();
        match self.web_origin.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        }
    }
}

impl GithubConfig {
    /// Whether any field is set, which makes the section required to be
    /// complete.
    fn is_present(&self) -> bool {
        self.app_id.is_some()
            || self.slug.is_some()
            || self.web_origin.is_some()
            || self.api_origin.is_some()
            || self.public_url.is_some()
            || self.oauth_client_id.is_some()
            || self.private_key.is_some()
            || self.webhook_secret.is_some()
            || self.oauth_client_secret.is_some()
    }

    /// Validate the section into the App it configures; `None` when the
    /// section is entirely unset.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] naming the first missing or invalid
    /// field: a zero App id, a slug that is not lowercase letters, digits and
    /// hyphens, an origin that is not a bare `http(s)` origin (`https` only
    /// in production), a production origin other than GitHub.com's
    /// (`https://github.com`, `https://api.github.com`), a public URL with a
    /// query or fragment, an empty client id or secret, or a private key that
    /// cannot sign an RS256 App JWT.
    pub fn resolve(&self, production: bool) -> Result<Option<GithubAppSettings>, ConfigError> {
        if !self.is_present() {
            return Ok(None);
        }
        let invalid = |message: &str| ConfigError::Invalid {
            message: format!("github: {message}"),
        };
        let required = |name: &str| invalid(&format!("{name} is required once [github] is set"));
        let url = |name: &str, value: &str, bare: bool| {
            let parsed = Url::parse(value).map_err(|_| invalid(&format!("{name} is not a URL")))?;
            let scheme_ok =
                parsed.scheme() == "https" || (!production && parsed.scheme() == "http");
            if !scheme_ok || parsed.host_str().is_none() {
                return Err(invalid(&format!(
                    "{name} must be an https URL (http only outside production)"
                )));
            }
            if parsed.query().is_some()
                || parsed.fragment().is_some()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
                || (bare && parsed.path() != "/")
            {
                return Err(invalid(&format!(
                    "{name} must not carry credentials, a query or a fragment{}",
                    if bare { ", or a path" } else { "" }
                )));
            }
            let trimmed = parsed.as_str().trim_end_matches('/').to_owned();
            Url::parse(&trimmed).map_err(|_| invalid(&format!("{name} is not a URL")))
        };
        let app_id = self
            .app_id
            .filter(|id| *id > 0)
            .ok_or_else(|| required("app_id (WYRD_GITHUB_APP_ID, positive)"))?;
        let slug = self
            .slug
            .clone()
            .ok_or_else(|| required("slug (WYRD_GITHUB_APP_SLUG)"))?;
        if slug.is_empty()
            || !slug
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(invalid(
                "slug must be lowercase letters, digits and hyphens",
            ));
        }
        let web_origin = url(
            "web_origin",
            self.web_origin.as_deref().unwrap_or("https://github.com"),
            true,
        )?;
        let api_origin = url(
            "api_origin",
            self.api_origin
                .as_deref()
                .unwrap_or("https://api.github.com"),
            false,
        )?;
        if production
            && (web_origin.as_str() != "https://github.com/"
                || api_origin.as_str() != "https://api.github.com/")
        {
            return Err(invalid(
                "web_origin and api_origin must be GitHub.com's \
                 (https://github.com, https://api.github.com) in production",
            ));
        }
        let public_url = url(
            "public_url",
            self.public_url
                .as_deref()
                .ok_or_else(|| required("public_url (WYRD_GITHUB_PUBLIC_URL)"))?,
            false,
        )?;
        let oauth_client_id = self
            .oauth_client_id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| required("oauth_client_id (WYRD_GITHUB_OAUTH_CLIENT_ID)"))?;
        let secret = |value: &Option<SecretString>, name: &str| {
            value
                .clone()
                .filter(|secret| !secret.expose_secret().trim().is_empty())
                .ok_or_else(|| required(name))
        };
        let oauth_client_secret = secret(
            &self.oauth_client_secret,
            "the OAuth client secret (WYRD_GITHUB_OAUTH_CLIENT_SECRET_FILE)",
        )?;
        let webhook_secret = secret(
            &self.webhook_secret,
            "the webhook secret (WYRD_GITHUB_WEBHOOK_SECRET_FILE)",
        )?;
        let private_key = secret(
            &self.private_key,
            "the App private key (WYRD_GITHUB_APP_PRIVATE_KEY_FILE)",
        )?;
        let key_invalid = || {
            invalid(
                "the App private key (WYRD_GITHUB_APP_PRIVATE_KEY_FILE) is not an RSA \
                 private key that signs RS256",
            )
        };
        let signing_key =
            jsonwebtoken::EncodingKey::from_rsa_pem(private_key.expose_secret().as_bytes())
                .map_err(|_| key_invalid())?;
        jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
            &serde_json::json!({}),
            &signing_key,
        )
        .map_err(|_| key_invalid())?;
        Ok(Some(GithubAppSettings {
            app_id,
            slug,
            web_origin,
            api_origin,
            public_url,
            oauth_client_id,
            oauth_client_secret,
            signing_key,
            webhook_secret,
        }))
    }

    /// Apply `WYRD_GITHUB_*` environment overrides and secrets.
    ///
    /// # Errors
    /// Returns [`ConfigError::BadEnvVar`] or [`ConfigError::EmptyEnvVar`] for
    /// a malformed override, [`ConfigError::ConflictingEnvVars`] when a
    /// secret is given both inline and as a file, and
    /// [`ConfigError::Invalid`] when a secret file is refused.
    fn apply_env(&mut self) -> Result<(), ConfigError> {
        if let Some(val) = env_opt("WYRD_GITHUB_APP_ID")? {
            self.app_id =
                Some(
                    val.parse()
                        .map_err(|e: std::num::ParseIntError| ConfigError::BadEnvVar {
                            key: "WYRD_GITHUB_APP_ID".to_owned(),
                            message: e.to_string(),
                        })?,
                );
        }
        for (key, field) in [
            ("WYRD_GITHUB_APP_SLUG", &mut self.slug),
            ("WYRD_GITHUB_WEB_ORIGIN", &mut self.web_origin),
            ("WYRD_GITHUB_API_ORIGIN", &mut self.api_origin),
            ("WYRD_GITHUB_PUBLIC_URL", &mut self.public_url),
            ("WYRD_GITHUB_OAUTH_CLIENT_ID", &mut self.oauth_client_id),
        ] {
            if let Some(val) = env_opt(key)? {
                *field = Some(val);
            }
        }
        for (file, inline, field) in [
            (
                "WYRD_GITHUB_APP_PRIVATE_KEY_FILE",
                "WYRD_GITHUB_APP_PRIVATE_KEY_PEM",
                &mut self.private_key,
            ),
            (
                "WYRD_GITHUB_WEBHOOK_SECRET_FILE",
                "WYRD_GITHUB_WEBHOOK_SECRET",
                &mut self.webhook_secret,
            ),
            (
                "WYRD_GITHUB_OAUTH_CLIENT_SECRET_FILE",
                "WYRD_GITHUB_OAUTH_CLIENT_SECRET",
                &mut self.oauth_client_secret,
            ),
        ] {
            if let Some(secret) = load_env_secret(file, inline)? {
                *field = Some(secret);
            }
        }
        Ok(())
    }
}

/// Load one secret from the file named by `file_key` or, failing that, the
/// inline `inline_key`; surrounding whitespace is trimmed.
///
/// # Errors
/// Returns [`ConfigError::ConflictingEnvVars`] when both are set and
/// [`ConfigError::Invalid`] naming the path, never its content, when
/// [`read_secret_file`] refuses the file.
fn load_env_secret(file_key: &str, inline_key: &str) -> Result<Option<SecretString>, ConfigError> {
    match (env_opt(file_key)?, env_opt(inline_key)?) {
        (Some(_), Some(_)) => Err(ConfigError::ConflictingEnvVars {
            keys: vec![file_key.to_owned(), inline_key.to_owned()],
        }),
        (Some(path), None) => {
            let text =
                read_secret_file(Path::new(&path)).map_err(|reason| ConfigError::Invalid {
                    message: format!("{file_key} file at {path} {reason}"),
                })?;
            Ok(Some(SecretString::from(text.trim().to_owned())))
        }
        (None, Some(inline)) => Ok(Some(SecretString::from(inline.trim().to_owned()))),
        (None, None) => Ok(None),
    }
}

impl MetricsConfig {
    /// Resolve the concrete metrics bind. When `bind` is unset, use
    /// **loopback** (`127.0.0.1`) on `http_bind`'s port + 1 — NOT `http_bind`'s
    /// IP, which may be `0.0.0.0`. Unauthenticated `/metrics` must not be
    /// public by default.
    ///
    /// Returns `None` when the auto-computed port would overflow (HTTP on port
    /// 65535 has no room for `+ 1`).
    #[must_use]
    pub fn resolved_bind(&self, http_bind: SocketAddr) -> Option<SocketAddr> {
        if let Some(bind) = self.bind {
            return Some(bind);
        }
        let port = http_bind.port().checked_add(1)?;
        Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
    }

    /// True when the resolved bind is exposed beyond loopback (public IP or the
    /// unspecified `0.0.0.0`/`::` address). Used to warn in production.
    ///
    /// Returns `false` when the bind address cannot be resolved (port overflow).
    #[must_use]
    pub fn is_public_bind(&self, http_bind: SocketAddr) -> bool {
        self.resolved_bind(http_bind)
            .is_some_and(|addr| !addr.ip().is_loopback())
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Config structs
// ──────────────────────────────────────────────────────────────────────────────

/// Top-level server configuration.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WyrdServerConfig {
    /// Active deployment profile.
    #[serde(default)]
    pub deployment_profile: DeploymentProfile,
    /// Closed process target derived from `WYRD_TARGET`.
    #[serde(default)]
    pub role: ServerTarget,
    /// HTTP server bind configuration.
    #[serde(default)]
    pub http: HttpConfig,
    /// gRPC server bind configuration.
    #[serde(default)]
    pub grpc: GrpcConfig,
    /// Telemetry and tracing configuration.
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    /// Database connection pool configuration.
    #[serde(default)]
    pub pools: PoolsConfig,
    /// Request limits and timeouts.
    #[serde(default)]
    pub limits: LimitsConfig,
    /// Graceful shutdown configuration.
    #[serde(default)]
    pub shutdown: ShutdownConfig,
    /// Transport-selection configuration.
    #[serde(default)]
    pub serve: ServeConfig,
    /// Role-aware Bifrost runtime configuration.
    #[serde(default)]
    pub bifrost: BifrostRuntimeConfig,
    /// Forge worker capacity for the `combined` and `bifrost-maintenance` targets.
    #[serde(default)]
    pub forge: ForgeRuntimeConfig,
    /// Prometheus metrics server configuration.
    #[serde(default)]
    pub metrics: MetricsConfig,
    /// The backend platform Performance reads fleet metric history from.
    #[serde(default)]
    pub platform_metrics: PlatformMetricsConfig,
    /// Readiness probe configuration.
    #[serde(default)]
    pub readiness: ReadinessConfig,
    /// Authentication gate configuration.
    #[serde(default)]
    pub auth: AuthConfig,
    /// Trusted OIDC issuers for this deployment.
    #[serde(default)]
    pub trusted_issuers: Vec<IssuerEntry>,
    /// Workload identity bindings for this deployment.
    #[serde(default)]
    pub workload_bindings: Vec<WorkloadBindingEntry>,
    /// Verification runtime configuration.
    #[serde(default)]
    pub verification: VerificationConfig,
    /// Operator-owned gateway credential sources.
    #[serde(default)]
    pub gateway: GatewayConfig,
    /// The deployment's optional GitHub App.
    #[serde(default)]
    pub github: GithubConfig,
    /// Operator-registered external MCP servers and their network policy.
    #[serde(default)]
    pub mcp: McpConfig,
    /// Shared social sign-in provider endpoints.
    #[serde(default)]
    pub social: SocialConfig,
    /// The stored-secret wrapping backend (`[kms]`, `WYRD_KMS_*`); unset
    /// leaves the deployment without recoverable stored secrets.
    #[serde(default)]
    pub kms: KmsConfig,
}

impl WyrdServerConfig {
    /// Derive internal Bifrost component ownership from the closed public role.
    ///
    /// `All` owns every Bifrost role; `Server` owns Scribe, Forge coordination,
    /// and Oracle; `Oracle` and `Scribe` select only their named role; and
    /// `ForgeWorker` owns only Forge execution. No independent environment or
    /// config field may alter this topology.
    #[must_use]
    pub fn bifrost_roles(&self) -> BifrostRoles {
        BifrostRoles::for_target(self.role)
    }
}

/// HTTP server bind configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    /// Socket address to bind the HTTP listener. Defaults to
    /// `127.0.0.1:8080`; a server reached without a same-host proxy must
    /// set a routable or wildcard address through `WYRD_SERVER_BIND`.
    #[serde(default = "default_http_bind")]
    pub bind: SocketAddr,
    /// Ingress proxies, as IP addresses or CIDR blocks, whose
    /// [`Self::client_address_header`] names the request's source
    /// (`WYRD_TRUSTED_INGRESS`, comma-separated). Empty trusts no forwarding
    /// header, so every source is the TCP peer.
    #[serde(default)]
    pub trusted_ingress: Vec<String>,
    /// The header a trusted ingress supplies the client address in, such as
    /// `CF-Connecting-IP` (`WYRD_CLIENT_ADDRESS_HEADER`). Required exactly when
    /// [`Self::trusted_ingress`] is not empty. The production UI's BFF reads the
    /// same variable and states each visitor's address in it, so a deployment
    /// whose BFF reaches the server lists the BFF's address as trusted ingress.
    #[serde(default)]
    pub client_address_header: Option<String>,
    /// The one origin browsers and CLIs reach this deployment at
    /// (`WYRD_PUBLIC_URL`), such as `https://wyrd.example.com`; defaults to
    /// [`DEFAULT_PUBLIC_URL`] for local development.
    ///
    /// Sign-in callbacks, issuer metadata, browser redirects and exact
    /// `Origin` checks all use it, and no request header overrides it. It
    /// names an origin only: it never selects a bind address or decides
    /// where TLS terminates.
    #[serde(default)]
    pub public_url: Option<String>,
    /// Directory holding the public listener's PEM `tls.crt` chain and
    /// `tls.key` (`WYRD_SERVER_TLS_DIR`).
    ///
    /// When set, [`Self::bind`] is one HTTPS listener serving HTTP and native
    /// gRPC and no plaintext public listener opens. It is independent of the
    /// Bifrost peer bundle at `WYRD_PEER_TLS_DIR`. Certificates load once at
    /// startup; renewal replaces the files and restarts the process.
    #[serde(default)]
    pub tls_dir: Option<PathBuf>,
}

/// The public origin of a deployment that sets no `WYRD_PUBLIC_URL`: the
/// local development listener.
pub const DEFAULT_PUBLIC_URL: &str = "http://localhost:8080";

/// Reports whether `origin` names this host: `localhost` or a loopback IP.
///
/// A loopback origin is local development, where a browser cookie may omit
/// `Secure` and plaintext listeners may bind any address.
#[must_use]
pub fn is_loopback_origin(origin: &Url) -> bool {
    match origin.host() {
        Some(url::Host::Domain(host)) => host == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

impl HttpConfig {
    /// The validated public origin: [`Self::public_url`], else
    /// [`DEFAULT_PUBLIC_URL`], as a URL with an empty path.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] unless the value is an absolute
    /// `http` or `https` URL naming a host, with no credentials, path, query
    /// or fragment.
    pub fn public_origin(&self) -> Result<Url, ConfigError> {
        let raw = self.public_url.as_deref().unwrap_or(DEFAULT_PUBLIC_URL);
        let invalid = || ConfigError::Invalid {
            message: format!(
                "WYRD_PUBLIC_URL must be an http or https origin such as \
                 https://wyrd.example.com, with no path, query or credentials; got {raw:?}"
            ),
        };
        let url = Url::parse(raw).map_err(|_| invalid())?;
        let origin_only = matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some_and(|host| !host.is_empty())
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none();
        origin_only.then_some(url).ok_or_else(invalid)
    }

    /// Refuse a deployed public listener that would carry bearer
    /// credentials in plaintext beyond this host.
    ///
    /// A deployment is local development only under the development profile
    /// with a loopback public origin; every other one is deployed. A
    /// deployed server without [`Self::tls_dir`] must bind its public HTTP
    /// and gRPC listeners to loopback, the sole same-host proxy exception: a
    /// private network, a Docker bridge or a Kubernetes Service is not
    /// enough. Native TLS also serves a gateway's authenticated, encrypted
    /// backend connection.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] for an invalid public origin, an
    /// empty TLS directory, or the first off-host plaintext bind of a
    /// deployed server.
    fn require_protected_uplink(
        &self,
        grpc_bind: SocketAddr,
        production: bool,
    ) -> Result<(), ConfigError> {
        let local = !production && is_loopback_origin(&self.public_origin()?);
        match self.tls_dir.as_deref() {
            Some(dir) if dir.as_os_str().is_empty() => {
                return Err(ConfigError::Invalid {
                    message: "WYRD_SERVER_TLS_DIR must name a directory".to_owned(),
                });
            }
            Some(_) => return Ok(()),
            None if local => return Ok(()),
            None => {}
        }
        for (name, bind) in [
            ("WYRD_SERVER_BIND", self.bind),
            ("WYRD_GRPC_BIND", grpc_bind),
        ] {
            if !bind.ip().is_loopback() {
                return Err(ConfigError::Invalid {
                    message: format!(
                        "{name} {bind} would serve plaintext beyond this host; set \
                         WYRD_SERVER_TLS_DIR for native TLS, or bind loopback behind the \
                         sole same-host proxy"
                    ),
                });
            }
        }
        Ok(())
    }

    /// Resolve the trusted ingress a request's source is derived through.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] for an entry that is not an IP address
    /// or CIDR block, an invalid header name, or a header without ingress or
    /// ingress without a header.
    pub fn trusted_ingress(&self) -> Result<crate::auth::source::TrustedIngress, ConfigError> {
        let invalid = |message: String| ConfigError::Invalid {
            message: format!("http: {message}"),
        };
        let proxies = self
            .trusted_ingress
            .iter()
            .map(|entry| {
                let entry = entry.trim();
                entry
                    .parse::<ipnet::IpNet>()
                    .or_else(|_| entry.parse::<std::net::IpAddr>().map(ipnet::IpNet::from))
                    .map_err(|_| {
                        invalid(format!(
                            "trusted_ingress entry {entry:?} is not an IP or CIDR"
                        ))
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let header = self
            .client_address_header
            .as_deref()
            .map(|name| {
                axum::http::HeaderName::from_bytes(name.trim().as_bytes()).map_err(|_| {
                    invalid(format!(
                        "client_address_header {name:?} is not a header name"
                    ))
                })
            })
            .transpose()?;
        match (proxies.is_empty(), header) {
            (true, None) => Ok(crate::auth::source::TrustedIngress::default()),
            (false, Some(header)) => Ok(crate::auth::source::TrustedIngress::new(proxies, header)),
            (true, Some(_)) => Err(invalid(
                "client_address_header needs trusted_ingress to name the proxies that set it"
                    .to_owned(),
            )),
            (false, None) => Err(invalid(
                "trusted_ingress needs client_address_header to name the client address".to_owned(),
            )),
        }
    }
}

/// gRPC server bind configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrpcConfig {
    /// Socket address to bind the gRPC listener.
    #[serde(default = "default_grpc_bind")]
    pub bind: SocketAddr,
    /// Whether to expose gRPC server reflection.
    #[serde(default)]
    pub reflection_enabled: bool,
}

/// Database connection pool configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolsConfig {
    /// Maximum number of pooled database connections.
    #[serde(default = "default_pool_max")]
    pub max_connections: u32,
    /// Maximum time in milliseconds to wait when acquiring a connection.
    #[serde(default = "default_pool_acquire_ms")]
    pub acquire_ms: u64,
}

/// Per-request limits and timeout configuration.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    /// Maximum request body size in bytes.
    ///
    /// The body-limit middleware buffers up to this many bytes per request;
    /// worst-case process memory is `body_bytes × concurrency`.
    #[serde(default = "default_body_bytes")]
    pub body_bytes: usize,
    /// Maximum Audio transcription or translation upload in bytes.
    ///
    /// These uploads bypass `body_bytes` buffering: file parts spool to
    /// anonymous temporary files as they arrive, so memory stays bounded by
    /// one chunk plus small text members while disk holds at most this many
    /// bytes per upload.
    #[serde(default = "default_audio_upload_bytes")]
    pub audio_upload_bytes: usize,
    /// Per-request processing timeout in milliseconds.
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// Maximum number of in-flight concurrent requests.
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
}

impl LimitsConfig {
    /// Convert to the runtime-ready [`crate::state::LimitsConfig`] representation.
    #[must_use]
    pub fn into_state(self) -> crate::state::LimitsConfig {
        crate::state::LimitsConfig {
            body_bytes: self.body_bytes,
            audio_upload_bytes: self.audio_upload_bytes,
            timeout: Duration::from_millis(self.timeout_ms),
            concurrency: self.concurrency,
        }
    }
}

/// Graceful shutdown configuration.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShutdownConfig {
    /// Time in milliseconds to wait for in-flight requests to drain.
    ///
    /// The verification runtime drains inside this budget, one second short
    /// of it, so a value below 31 seconds shortens its 30-second in-flight
    /// drain.
    #[serde(default = "default_shutdown_drain_ms")]
    pub drain_ms: u64,
}

/// Readiness probe configuration.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadinessConfig {
    /// Interval in milliseconds between readiness checks.
    #[serde(default = "default_readiness_tick_ms")]
    pub tick_ms: u64,
    /// Per-probe timeout in milliseconds.
    #[serde(default = "default_readiness_probe_timeout_ms")]
    pub probe_timeout_ms: u64,
}

/// Authentication gate configuration.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    /// Slug of the implicit tenant this self-hosted deployment serves.
    ///
    /// Boot has no request `Host` to derive the tenant from, so the operator
    /// declares it here (or via `WYRD_SERVER_TENANT_SLUG`). Required when any
    /// `[[trusted_issuers]]` or `[[workload_bindings]]` entry is configured; the
    /// slug is resolved at boot through the same `WyrdPostgres::resolve_tenant_slug`
    /// the request handlers use, so the bound tenant matches request-time lookups.
    #[serde(default)]
    pub tenant_slug: Option<TenantSlug>,
    /// Wyrd's own Ed25519 signing key PEM, used to mint and verify Wyrd JWTs.
    ///
    /// Env-injected only — never read from the TOML file. Loaded at config time
    /// from `WYRD_SIGNING_KEY_FILE` (path to a mounted secret; primary) or
    /// `WYRD_SIGNING_KEY_PEM` (inline PEM; fallback). The paired public key is
    /// derived from this private key at boot, so no public key is configured
    /// separately. `None` when unset; production boot fails closed without it.
    #[serde(skip)]
    pub signing_key: Option<SecretString>,
}

// ──────────────────────────────────────────────────────────────────────────────
// Trusted-issuer and workload-binding config DTOs
// ──────────────────────────────────────────────────────────────────────────────

/// How this deployment authenticates to an OIDC provider's token endpoint.
///
/// Maps 1:1 to `wyrd_auth_oidc::ClientAuth`. Boot converts this DTO and moves
/// secret values into the domain type. Secret-bearing variants store a redacted
/// [`SecretString`]; the value is never shown in `Debug` output.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientAuthEntry {
    /// HTTP Basic auth with a shared client secret (RFC 6749 §2.3.1).
    SecretBasic(SecretString),
    /// Secret sent in the token-endpoint POST body (RFC 6749 §2.3.1).
    SecretPost(SecretString),
    /// Private-key JWT client assertion (RFC 7523).
    PrivateKeyJwt,
    /// Public PKCE-only client — no client secret or assertion.
    Public,
}

/// Dotted claim paths for extracting normalized claims from verified tokens.
///
/// `subject` defaults to `"sub"`. No path-format validation is performed here;
/// boot wraps these strings via `wyrd_auth_oidc::ClaimPath::new`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimMappingEntry {
    /// Claim path for the external subject. Defaults to `"sub"`.
    #[serde(default = "ClaimMappingEntry::default_subject")]
    pub subject: String,
    /// Optional claim path for an email address.
    pub email: Option<String>,
    /// Optional claim path for a groups/roles array (e.g. `realm_access.roles`).
    pub groups: Option<String>,
}

impl ClaimMappingEntry {
    fn default_subject() -> String {
        "sub".to_string()
    }
}

impl Default for ClaimMappingEntry {
    fn default() -> Self {
        Self {
            subject: Self::default_subject(),
            email: None,
            groups: None,
        }
    }
}

/// Config DTO for one `[[trusted_issuers]]` entry.
///
/// Maps to `wyrd_auth_oidc::TrustedIssuer` minus boot-derived fields
/// (`jwks_uri`, `tenant_id`). Boot commit 02 converts this DTO and fills those
/// fields via OIDC discovery.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssuerEntry {
    /// OIDC issuer URL (normalized by boot; must be non-empty).
    pub issuer: String,
    /// Wyrd's OAuth 2.0 `client_id` at this IdP.
    pub client_id: String,
    /// Expected `aud` claim value in tokens from this issuer.
    pub expected_audience: String,
    /// How Wyrd authenticates to this IdP's token endpoint.
    pub client_auth: ClientAuthEntry,
    /// Claim path mapping. Defaults to `{ subject = "sub" }`.
    #[serde(default)]
    pub claim_mapping: ClaimMappingEntry,
    /// Per-issuer map from IdP group strings to Wyrd role names.
    #[serde(default)]
    pub group_role_map: HashMap<String, Vec<String>>,
    /// Baseline Wyrd role names granted to every federated user from this issuer.
    #[serde(default)]
    pub default_roles: Vec<String>,
    /// Whether tokens from this issuer represent human users or machine workloads.
    #[serde(default)]
    pub principal_kind: IssuerTokenPolicy,
    /// JWKS key-cache TTL in seconds. `None` means boot applies its default.
    pub jwks_ttl_secs: Option<u64>,
}

/// Config DTO for one `[[workload_bindings]]` entry.
///
/// Maps to `wyrd_auth_oidc::WorkloadBinding` minus the boot-derived
/// `tenant_id`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadBindingEntry {
    /// OIDC issuer URL of the issuer that signs tokens for this workload.
    pub issuer: String,
    /// Verified external subject claim value (e.g. a Kubernetes service account).
    pub subject: String,
    /// Optional audience constraint for additional lookup precision.
    pub audience: Option<String>,
    /// Active stable Service account the verified workload authenticates
    /// as; any other principal is refused at boot.
    pub principal_id: wyrd_spec::auth::PrincipalId,
    /// Optional pinned default root, used when a jwt-bearer request names
    /// none; execution context, never account identity.
    #[serde(default)]
    pub workload_uid: Option<wyrd_spec::ids::CardUid>,
}

/// `[gateway]` operator configuration for tenant provider credentials.
///
/// Tenants name only what the operator declares here: an `Environment`
/// credential selects a binding key, never a raw variable or path, and an
/// `ExternalSecret` credential selects a declared Vault backend and a path
/// inside one of its assigned prefixes. Every binding and prefix is assigned
/// to exactly one tenant and provider.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    /// Named bindings, each an environment variable or mounted secret file.
    #[serde(default)]
    pub credential_bindings: BTreeMap<CredentialBindingName, GatewayCredentialBinding>,
    /// Vault KV v2 backends tenants may reference.
    #[serde(default)]
    pub secret_backends: BTreeMap<SecretBackendName, VaultBackendConfig>,
    /// Base URL overrides of the built-in provider adapters, so a local
    /// development server reaches local provider fixtures. Every override is
    /// still screened by the deployment's endpoint policy, and production
    /// refuses any override at boot.
    #[serde(default)]
    pub endpoints: wyrd_gateway::BuiltinEndpoints,
    /// Background price catalog source and refresh interval.
    #[serde(default)]
    pub price_catalog: GatewayPriceCatalogConfig,
}

/// `[gateway.price_catalog]`: where and how often the server refreshes the
/// genai-prices catalog that prices models a tenant does not price itself.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayPriceCatalogConfig {
    /// Catalog document URL; the public genai-prices `data_slim.json` by
    /// default.
    #[serde(default = "GatewayPriceCatalogConfig::default_url")]
    pub url: Url,
    /// Seconds between refreshes; hourly by default.
    #[serde(default = "GatewayPriceCatalogConfig::default_interval")]
    pub refresh_interval_seconds: std::num::NonZeroU64,
}

impl GatewayPriceCatalogConfig {
    /// The public genai-prices v2 catalog.
    fn default_url() -> Url {
        Url::parse(
            "https://raw.githubusercontent.com/pydantic/genai-prices/main/prices/new_data/v2/data_slim.json",
        )
        .expect("the default price catalog URL parses")
    }

    /// One hour.
    const fn default_interval() -> std::num::NonZeroU64 {
        std::num::NonZeroU64::new(3_600).expect("3600 is non-zero")
    }
}

impl GatewayPriceCatalogConfig {
    /// A refresh aimed at an unreachable local address, so a test replica
    /// that runs gateway background work never reaches the public catalog.
    ///
    /// # Panics
    /// Never: the address is a literal URL.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn offline_for_test() -> Self {
        Self {
            url: Url::parse("http://127.0.0.1:1/prices.json").expect("the literal URL parses"),
            ..Self::default()
        }
    }
}

impl Default for GatewayPriceCatalogConfig {
    /// The public genai-prices `data_slim.json`, refreshed hourly in the
    /// background; calls never fetch prices themselves.
    fn default() -> Self {
        Self {
            url: Self::default_url(),
            refresh_interval_seconds: Self::default_interval(),
        }
    }
}

/// One operator Environment binding and its assignment.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayCredentialBinding {
    /// Environment variable or mounted-file source of the credential.
    pub secret: SecretRef,
    /// Tenant, provider, and optional compatible host allowed to use it.
    pub assignment: CredentialAssignment,
}

/// One operator-declared Vault KV v2 backend.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultBackendConfig {
    /// Vault base address; `https` is required in production.
    pub address: Url,
    /// KV v2 mount path; never tenant input.
    pub mount: String,
    /// Environment or mounted-file token source, re-read on every resolution.
    pub token: SecretRef,
    /// Optional Vault namespace.
    #[serde(default)]
    pub namespace: Option<String>,
    /// Optional environment or mounted-file PEM bundle replacing platform
    /// trust roots.
    #[serde(default)]
    pub ca_cert: Option<SecretRef>,
    /// Assigned path prefixes; a referenced path must fall within one.
    #[serde(default)]
    pub paths: BTreeMap<String, CredentialAssignment>,
}

impl GatewayConfig {
    /// Rejects invalid bindings and backends so the server fails boot.
    ///
    /// Production may not override built-in provider endpoints. Secrets must
    /// be non-empty env or file references; backend addresses
    /// must be base URLs using `https` (or `http` outside production); mounts
    /// and prefixes must satisfy the Vault path grammar; and no assigned
    /// prefix may contain another, so each path has one owner.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] naming the first invalid member.
    fn validate(&self, production: bool) -> Result<(), ConfigError> {
        let invalid = |field: String, reason: &str| ConfigError::Invalid {
            message: format!("{field} {reason}"),
        };
        if production && self.endpoints != wyrd_gateway::BuiltinEndpoints::default() {
            return Err(invalid(
                "gateway.endpoints".to_owned(),
                "must not override provider endpoints in production",
            ));
        }
        for (name, binding) in &self.credential_bindings {
            if !local_secret(&binding.secret) {
                return Err(invalid(
                    format!("gateway.credential_bindings.{name}.secret"),
                    "must be a non-empty env or file secret reference",
                ));
            }
        }
        for (name, backend) in &self.secret_backends {
            let field = |member: &str| format!("gateway.secret_backends.{name}.{member}");
            let scheme = backend.address.scheme();
            if backend.address.cannot_be_a_base()
                || !(scheme == "https" || (scheme == "http" && !production))
            {
                return Err(invalid(
                    field("address"),
                    "must be an https base URL (http only outside production)",
                ));
            }
            if !ExternalSecretReference::is_valid_path(&backend.mount) {
                return Err(invalid(field("mount"), "must be a valid Vault path"));
            }
            if !local_secret(&backend.token)
                || backend.ca_cert.as_ref().is_some_and(|ca| !local_secret(ca))
            {
                return Err(invalid(
                    field("token"),
                    "and ca_cert must be non-empty env or file secret references",
                ));
            }
            for prefix in backend.paths.keys() {
                let overlaps = backend
                    .paths
                    .keys()
                    .any(|other| other != prefix && within(other, prefix));
                if !ExternalSecretReference::is_valid_path(prefix) || overlaps {
                    return Err(invalid(
                        field(&format!("paths.{prefix}")),
                        "must be a valid Vault path that contains no other assigned prefix",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Operator assignment covering a credential source, if any.
    ///
    /// A binding carries its own assignment; a Vault reference is covered by
    /// the single assigned prefix of its backend that contains its path.
    #[must_use]
    pub fn assignment(
        &self,
        source: &ProviderCredentialSourceView,
    ) -> Option<&CredentialAssignment> {
        match source {
            ProviderCredentialSourceView::Environment { binding } => self
                .credential_bindings
                .get(binding)
                .map(|binding| &binding.assignment),
            ProviderCredentialSourceView::ExternalSecret { backend, reference } => self
                .secret_backends
                .get(backend)?
                .paths
                .iter()
                .find(|(prefix, _)| within(reference.path(), prefix))
                .map(|(_, assignment)| assignment),
            // A managed secret has no operator binding or path: its authority
            // is the submitting tenant, bound into the sealed payload.
            ProviderCredentialSourceView::ManagedSecret => None,
        }
    }

    /// Builds the runtime credential resolver over every declared backend.
    ///
    /// Reads each backend's CA bundle once; tokens are read per resolution.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] when a CA bundle is unreadable or does
    /// not parse, or a backend client cannot be built.
    pub fn credential_resolver(&self) -> Result<CredentialResolver, ConfigError> {
        self.secret_backends
            .iter()
            .map(|(name, backend)| {
                let failed = || ConfigError::Invalid {
                    message: format!(
                        "gateway.secret_backends.{name}.ca_cert must be a readable PEM bundle"
                    ),
                };
                let ca_cert = match &backend.ca_cert {
                    Some(SecretRef::Env { name }) => {
                        Some(env::var(name).map_err(|_| failed())?.into_bytes())
                    }
                    Some(SecretRef::File { path }) => {
                        Some(std::fs::read(path).map_err(|_| failed())?)
                    }
                    Some(_) => return Err(failed()),
                    None => None,
                };
                let vault = VaultBackend::new(
                    backend.address.clone(),
                    &backend.mount,
                    backend.token.clone(),
                    backend.namespace.clone(),
                    ca_cert.as_deref(),
                )
                .map_err(|_| failed())?;
                Ok((name.clone(), vault))
            })
            .collect::<Result<_, _>>()
            .map(CredentialResolver::new)
    }
}

/// Whether `source` is a structurally valid env or file reference.
fn local_secret(source: &SecretRef) -> bool {
    matches!(source, SecretRef::Env { .. } | SecretRef::File { .. }) && source.validate().is_ok()
}

/// Whether Vault `path` equals `prefix` or lies beneath it segment-wise.
fn within(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

// ──────────────────────────────────────────────────────────────────────────────
// Default helpers (private)
// ──────────────────────────────────────────────────────────────────────────────

/// Default HTTP listener: loopback, so an unconfigured server is reachable
/// only from its own host and a deployment opts in to wider exposure.
fn default_http_bind() -> SocketAddr {
    "127.0.0.1:8080"
        .parse()
        .expect("static HTTP bind address is valid")
}

fn default_grpc_bind() -> SocketAddr {
    "127.0.0.1:50051"
        .parse()
        .expect("static gRPC bind address is valid")
}

fn default_pool_max() -> u32 {
    32
}

fn default_pool_acquire_ms() -> u64 {
    5_000
}

fn default_body_bytes() -> usize {
    1_048_576
}

/// Default Audio upload bound: the `OpenAI` Audio per-file maximum, 25 MiB.
fn default_audio_upload_bytes() -> usize {
    26_214_400
}

fn default_timeout_ms() -> u64 {
    30_000
}

fn default_concurrency() -> usize {
    1_024
}

/// Serde default for [`ShutdownConfig::drain_ms`].
///
/// Thirty-five seconds: the verification runtime's full 30-second in-flight
/// drain plus the second it reserves for releasing leases, with headroom for
/// the rest of teardown.
fn default_shutdown_drain_ms() -> u64 {
    35_000
}

fn default_readiness_tick_ms() -> u64 {
    5_000
}

fn default_readiness_probe_timeout_ms() -> u64 {
    1_500
}

// ──────────────────────────────────────────────────────────────────────────────
// Default impls
// ──────────────────────────────────────────────────────────────────────────────

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            bind: default_http_bind(),
            trusted_ingress: Vec::new(),
            client_address_header: None,
            public_url: None,
            tls_dir: None,
        }
    }
}

impl Default for GrpcConfig {
    fn default() -> Self {
        Self {
            bind: default_grpc_bind(),
            reflection_enabled: false,
        }
    }
}

impl Default for PoolsConfig {
    fn default() -> Self {
        Self {
            max_connections: default_pool_max(),
            acquire_ms: default_pool_acquire_ms(),
        }
    }
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            body_bytes: default_body_bytes(),
            audio_upload_bytes: default_audio_upload_bytes(),
            timeout_ms: default_timeout_ms(),
            concurrency: default_concurrency(),
        }
    }
}

impl Default for ShutdownConfig {
    fn default() -> Self {
        Self {
            drain_ms: default_shutdown_drain_ms(),
        }
    }
}

impl Default for ReadinessConfig {
    fn default() -> Self {
        Self {
            tick_ms: default_readiness_tick_ms(),
            probe_timeout_ms: default_readiness_probe_timeout_ms(),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Loader
// ──────────────────────────────────────────────────────────────────────────────

impl WyrdServerConfig {
    /// Load configuration using the standard load order: env > TOML > defaults.
    ///
    /// # Errors
    /// Returns [`ConfigError`] when the TOML file cannot be read or parsed,
    /// an environment variable is malformed, or validation fails.
    pub fn load() -> Result<Self, ConfigError> {
        let mut config = match Self::pick_toml_path()? {
            Some(path) => {
                let contents =
                    std::fs::read_to_string(&path).map_err(|source| ConfigError::ReadToml {
                        path: path.clone(),
                        source,
                    })?;
                toml::from_str::<Self>(&contents)
                    .map_err(|source| ConfigError::ParseToml { path, source })?
            }
            None => Self::default(),
        };
        config.apply_env_overrides()?;
        config.validate()?;
        Ok(config)
    }

    /// Resolve the TOML config file path.
    ///
    /// Priority: `WYRD_CONFIG_PATH` env var → `/etc/wyrd/server.toml` →
    /// `~/.config/wyrd/server.toml`. Returns `None` if no file is found.
    fn pick_toml_path() -> Result<Option<PathBuf>, ConfigError> {
        if let Some(val) = env_opt("WYRD_CONFIG_PATH")? {
            let path = PathBuf::from(val);
            if !path.exists() {
                return Err(ConfigError::MissingExplicitTomlPath { path });
            }
            return Ok(Some(path));
        }

        let candidates = [
            PathBuf::from("/etc/wyrd/server.toml"),
            PathBuf::from(shellexpand::tilde("~/.config/wyrd/server.toml").as_ref()),
        ];

        for path in &candidates {
            if path.exists() {
                return Ok(Some(path.clone()));
            }
        }

        Ok(None)
    }

    /// Apply environment variable overrides to the loaded configuration.
    ///
    /// Unset variables are silently skipped. Empty variables produce
    /// [`ConfigError::EmptyEnvVar`].
    fn apply_env_overrides(&mut self) -> Result<(), ConfigError> {
        if env_opt("WYRD_BIFROST_ROLES")?.is_some() {
            return Err(ConfigError::BadEnvVar {
                key: "WYRD_BIFROST_ROLES".to_owned(),
                message: "independent Bifrost role selection was removed; use WYRD_ROLES"
                    .to_owned(),
            });
        }
        if env_opt("WYRD_ROLES")?.is_some() {
            return Err(ConfigError::BadEnvVar {
                key: "WYRD_ROLES".to_owned(),
                message: "use the single closed WYRD_TARGET process target".to_owned(),
            });
        }
        if env_opt("WYRD_SCRIBE_WAL_DIR")?.is_some() {
            return Err(ConfigError::BadEnvVar {
                key: "WYRD_SCRIBE_WAL_DIR".to_owned(),
                message: "the Scribe WAL is derived from WYRD_BIFROST_DATA_DIR".to_owned(),
            });
        }
        if let Some(value) = env_opt("WYRD_BIFROST_DATA_DIR")? {
            self.bifrost.data_dir = Some(PathBuf::from(value));
        }
        if let Some(value) = env_opt("WYRD_TARGET")? {
            self.role = ServerTarget::parse(&value).ok_or_else(|| ConfigError::BadEnvVar {
                key: "WYRD_TARGET".to_owned(),
                message: format!(
                    "expected one of {}, got {value:?}",
                    ServerTarget::NAMES
                        .map(|name| format!("'{name}'"))
                        .join(", ")
                ),
            })?;
        }
        self.bifrost.resources.process_memory_limit_bytes = parse_optional_env(
            "WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES",
            self.bifrost.resources.process_memory_limit_bytes,
        )?;
        self.bifrost.resources.memory_limit_bytes = parse_optional_env(
            "WYRD_BIFROST_MEMORY_LIMIT_BYTES",
            self.bifrost.resources.memory_limit_bytes,
        )?;
        self.bifrost.resources.server_memory_min_bytes = parse_optional_env(
            "WYRD_SERVER_MEMORY_MIN_BYTES",
            self.bifrost.resources.server_memory_min_bytes,
        )?;
        self.bifrost.resources.scratch_limit_bytes = parse_optional_env(
            "WYRD_BIFROST_SCRATCH_LIMIT_BYTES",
            self.bifrost.resources.scratch_limit_bytes,
        )?;
        self.bifrost.resources.effective_cpu = parse_optional_env(
            "WYRD_BIFROST_EFFECTIVE_CPU",
            self.bifrost.resources.effective_cpu,
        )?;
        self.bifrost.resources.oracle_query_slot_limit = parse_optional_env(
            "WYRD_BIFROST_ORACLE_QUERY_SLOT_LIMIT",
            self.bifrost.resources.oracle_query_slot_limit,
        )?;
        self.bifrost.resources.oracle_partition_scan_bytes = parse_optional_env(
            "WYRD_BIFROST_ORACLE_PARTITION_SCAN_BYTES",
            self.bifrost.resources.oracle_partition_scan_bytes,
        )?;
        self.forge.target_file_size_bytes = parse_optional_env(
            "WYRD_BIFROST_FORGE_TARGET_FILE_SIZE_BYTES",
            self.forge.target_file_size_bytes,
        )?;
        self.bifrost.oracle.max_queue_wait_ms = parse_optional_env(
            "WYRD_BIFROST_ORACLE_MAX_QUEUE_WAIT_MS",
            Some(self.bifrost.oracle.max_queue_wait_ms),
        )?
        .unwrap_or(self.bifrost.oracle.max_queue_wait_ms);
        self.bifrost.oracle.default_query_deadline_ms = parse_optional_env(
            "WYRD_BIFROST_ORACLE_DEFAULT_QUERY_DEADLINE_MS",
            Some(self.bifrost.oracle.default_query_deadline_ms),
        )?
        .unwrap_or(self.bifrost.oracle.default_query_deadline_ms);
        self.bifrost.oracle.max_query_deadline_ms = parse_optional_env(
            "WYRD_BIFROST_ORACLE_MAX_QUERY_DEADLINE_MS",
            Some(self.bifrost.oracle.max_query_deadline_ms),
        )?
        .unwrap_or(self.bifrost.oracle.max_query_deadline_ms);
        self.bifrost.oracle.query_profile_retention_days = parse_optional_env(
            "WYRD_BIFROST_ORACLE_QUERY_PROFILE_RETENTION_DAYS",
            Some(self.bifrost.oracle.query_profile_retention_days),
        )?
        .unwrap_or(self.bifrost.oracle.query_profile_retention_days);
        let scribe = &mut self.bifrost.scribe;
        scribe.shard_count =
            parse_optional_env("WYRD_SCRIBE_SHARD_COUNT", Some(scribe.shard_count))?
                .unwrap_or(scribe.shard_count);
        scribe.max_file_size_on_disk =
            parse_optional_env("WYRD_MAX_FILE_SIZE_ON_DISK", scribe.max_file_size_on_disk)?;
        scribe.max_file_size_in_memory = parse_optional_env(
            "WYRD_MAX_FILE_SIZE_IN_MEMORY",
            scribe.max_file_size_in_memory,
        )?;
        scribe.max_file_retention_time = parse_optional_env(
            "WYRD_MAX_FILE_RETENTION_TIME",
            Some(scribe.max_file_retention_time),
        )?
        .unwrap_or(scribe.max_file_retention_time);
        // deployment_profile (APP_ENV: development | staging | production).
        // staging and production both select the hardened production profile, so
        // both fail closed without a signing key; only development is lenient.
        if let Some(val) = env_opt("APP_ENV")? {
            self.deployment_profile = match val.as_str() {
                "development" => DeploymentProfile::Development,
                "staging" | "production" => DeploymentProfile::Production,
                _ => {
                    return Err(ConfigError::BadEnvVar {
                        key: "APP_ENV".to_string(),
                        message: format!(
                            "expected 'development', 'staging', or 'production', got {val:?}"
                        ),
                    });
                }
            };
        }

        // http.bind
        if let Some(val) = env_opt("WYRD_SERVER_BIND")? {
            self.http.bind = val
                .parse::<SocketAddr>()
                .map_err(|e| ConfigError::BadEnvVar {
                    key: "WYRD_SERVER_BIND".to_string(),
                    message: e.to_string(),
                })?;
        }

        if let Some(val) = env_opt("WYRD_TRUSTED_INGRESS")? {
            self.http.trusted_ingress = val
                .split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(str::to_owned)
                .collect();
        }
        if let Some(val) = env_opt("WYRD_CLIENT_ADDRESS_HEADER")? {
            self.http.client_address_header = Some(val);
        }
        if let Some(val) = env_opt("WYRD_PUBLIC_URL")? {
            self.http.public_url = Some(val);
        }
        if let Some(val) = env_opt("WYRD_SERVER_TLS_DIR")? {
            self.http.tls_dir = Some(PathBuf::from(val));
        }

        // grpc.bind
        if let Some(val) = env_opt("WYRD_GRPC_BIND")? {
            self.grpc.bind = val
                .parse::<SocketAddr>()
                .map_err(|e| ConfigError::BadEnvVar {
                    key: "WYRD_GRPC_BIND".to_string(),
                    message: e.to_string(),
                })?;
        }

        // grpc.reflection_enabled
        if let Some(val) = env_opt("WYRD_GRPC_REFLECTION")? {
            self.grpc.reflection_enabled = parse_flag(&val, "WYRD_GRPC_REFLECTION")?;
        }
        if let Some(val) = env_opt("WYRD_BIFROST_PEER_BIND_ADDR")? {
            self.bifrost.peer.bind =
                val.parse::<SocketAddr>()
                    .map_err(|error| ConfigError::Invalid {
                        message: format!(
                            "WYRD_BIFROST_PEER_BIND_ADDR must be a socket address: {error}"
                        ),
                    })?;
        }
        if let Some(val) = env_opt("WYRD_PEER_ADDRESS")? {
            self.bifrost.peer.address = Some(val);
        }
        if let Some(val) = env_opt("WYRD_PEER_TLS_DIR")? {
            self.bifrost.peer.tls_dir = Some(PathBuf::from(val));
        }

        // telemetry.endpoint
        if let Some(val) = env_opt("WYRD_OTLP_ENDPOINT")? {
            self.telemetry.endpoint = Some(val);
        }

        // telemetry.service_name
        if let Some(val) = env_opt("WYRD_SERVICE_NAME")? {
            self.telemetry.service_name = Some(val);
        }

        // telemetry.filter
        if let Some(val) = env_opt("WYRD_LOG")? {
            self.telemetry.filter = val;
        }

        // telemetry.protocol — only "grpc" is accepted from env
        if let Some(val) = env_opt("WYRD_OTLP_PROTOCOL")? {
            if val != "grpc" {
                return Err(ConfigError::BadEnvVar {
                    key: "WYRD_OTLP_PROTOCOL".to_string(),
                    message: format!(
                        "only 'grpc' is accepted via env var (use telemetry.protocol = 'http' in wyrd.toml for HTTP OTLP), got {val:?}"
                    ),
                });
            }
            self.telemetry.protocol = wyrd_telemetry::OtlpProtocol::Grpc;
        }

        // telemetry.sample_ratio
        if let Some(val) = env_opt("WYRD_OTLP_SAMPLE_RATIO")? {
            self.telemetry.sample_ratio =
                Some(val.parse::<f64>().map_err(|e| ConfigError::BadEnvVar {
                    key: "WYRD_OTLP_SAMPLE_RATIO".to_string(),
                    message: e.to_string(),
                })?);
        }

        // telemetry.self_collect_server_traces
        if let Some(val) = env_opt("WYRD_SELF_COLLECT_SERVER_TRACES")? {
            self.telemetry.self_collect_server_traces =
                parse_flag(&val, "WYRD_SELF_COLLECT_SERVER_TRACES")?;
        }

        // platform_metrics.url and its bearer token
        if let Some(val) = env_opt("WYRD_PLATFORM_METRICS_URL")? {
            self.platform_metrics.url = Some(val);
        }
        if let Some(token) = load_env_secret(
            "WYRD_PLATFORM_METRICS_BEARER_TOKEN_FILE",
            "WYRD_PLATFORM_METRICS_BEARER_TOKEN",
        )? {
            self.platform_metrics.bearer_token = Some(token);
        }

        // telemetry.export_timeout_ms
        if let Some(val) = env_opt("WYRD_OTLP_EXPORT_TIMEOUT_MS")? {
            self.telemetry.export_timeout_ms =
                Some(val.parse::<u64>().map_err(|e| ConfigError::BadEnvVar {
                    key: "WYRD_OTLP_EXPORT_TIMEOUT_MS".to_string(),
                    message: e.to_string(),
                })?);
        }

        // pools.max_connections
        if let Some(val) = env_opt("WYRD_PG_POOL_MAX")? {
            self.pools.max_connections =
                val.parse::<u32>().map_err(|e| ConfigError::BadEnvVar {
                    key: "WYRD_PG_POOL_MAX".to_string(),
                    message: e.to_string(),
                })?;
        }

        // pools.acquire_ms
        if let Some(val) = env_opt("WYRD_PG_POOL_ACQUIRE_MS")? {
            self.pools.acquire_ms = val.parse::<u64>().map_err(|e| ConfigError::BadEnvVar {
                key: "WYRD_PG_POOL_ACQUIRE_MS".to_string(),
                message: e.to_string(),
            })?;
        }

        // limits.body_bytes
        if let Some(val) = env_opt("WYRD_HTTP_BODY_LIMIT_BYTES")? {
            self.limits.body_bytes = val.parse::<usize>().map_err(|e| ConfigError::BadEnvVar {
                key: "WYRD_HTTP_BODY_LIMIT_BYTES".to_string(),
                message: e.to_string(),
            })?;
        }

        // limits.audio_upload_bytes
        if let Some(val) = env_opt("WYRD_HTTP_AUDIO_UPLOAD_LIMIT_BYTES")? {
            self.limits.audio_upload_bytes =
                val.parse::<usize>().map_err(|e| ConfigError::BadEnvVar {
                    key: "WYRD_HTTP_AUDIO_UPLOAD_LIMIT_BYTES".to_string(),
                    message: e.to_string(),
                })?;
        }

        // limits.timeout_ms
        if let Some(val) = env_opt("WYRD_HTTP_REQUEST_TIMEOUT_MS")? {
            self.limits.timeout_ms = val.parse::<u64>().map_err(|e| ConfigError::BadEnvVar {
                key: "WYRD_HTTP_REQUEST_TIMEOUT_MS".to_string(),
                message: e.to_string(),
            })?;
        }

        // limits.concurrency
        if let Some(val) = env_opt("WYRD_HTTP_CONCURRENCY_LIMIT")? {
            self.limits.concurrency = val.parse::<usize>().map_err(|e| ConfigError::BadEnvVar {
                key: "WYRD_HTTP_CONCURRENCY_LIMIT".to_string(),
                message: e.to_string(),
            })?;
        }

        // shutdown.drain_ms
        if let Some(val) = env_opt("WYRD_SHUTDOWN_DRAIN_MS")? {
            self.shutdown.drain_ms = val.parse::<u64>().map_err(|e| ConfigError::BadEnvVar {
                key: "WYRD_SHUTDOWN_DRAIN_MS".to_string(),
                message: e.to_string(),
            })?;
        }

        // serve.mode
        if let Some(val) = env_opt("WYRD_SERVE_MODE")? {
            self.serve.mode = match val.as_str() {
                "both" => ServeMode::Both,
                "http" => ServeMode::Http,
                "grpc" => ServeMode::Grpc,
                _ => {
                    return Err(ConfigError::BadEnvVar {
                        key: "WYRD_SERVE_MODE".to_string(),
                        message: format!("expected 'both', 'http', or 'grpc', got {val:?}"),
                    });
                }
            };
        }

        // metrics.enabled
        if let Some(val) = env_opt("WYRD_METRICS_ENABLED")? {
            self.metrics.enabled = parse_flag(&val, "WYRD_METRICS_ENABLED")?;
        }

        // metrics.benchmark_snapshot
        if let Some(val) = env_opt("WYRD_METRICS_BENCHMARK_SNAPSHOT")? {
            self.metrics.benchmark_snapshot = parse_flag(&val, "WYRD_METRICS_BENCHMARK_SNAPSHOT")?;
        }

        // metrics.bind
        if let Some(val) = env_opt("WYRD_METRICS_BIND")? {
            self.metrics.bind =
                Some(
                    val.parse::<SocketAddr>()
                        .map_err(|e| ConfigError::BadEnvVar {
                            key: "WYRD_METRICS_BIND".to_string(),
                            message: e.to_string(),
                        })?,
                );
        }

        // verification.enabled
        if let Some(val) = env_opt("WYRD_VERIFICATION_ENABLED")? {
            self.verification.enabled = parse_flag(&val, "WYRD_VERIFICATION_ENABLED")?;
        }

        self.verification.resolve_limits()?;

        // github (WYRD_GITHUB_*)
        self.github.apply_env()?;

        // readiness.tick_ms
        if let Some(val) = env_opt("WYRD_READINESS_TICK_MS")? {
            self.readiness.tick_ms = val.parse::<u64>().map_err(|e| ConfigError::BadEnvVar {
                key: "WYRD_READINESS_TICK_MS".to_string(),
                message: e.to_string(),
            })?;
        }

        // readiness.probe_timeout_ms
        if let Some(val) = env_opt("WYRD_READINESS_PROBE_TIMEOUT_MS")? {
            self.readiness.probe_timeout_ms =
                val.parse::<u64>().map_err(|e| ConfigError::BadEnvVar {
                    key: "WYRD_READINESS_PROBE_TIMEOUT_MS".to_string(),
                    message: e.to_string(),
                })?;
        }

        // auth.tenant_slug
        if let Some(val) = env_opt("WYRD_SERVER_TENANT_SLUG")? {
            let slug = TenantSlug::new(val).map_err(|e| ConfigError::BadEnvVar {
                key: "WYRD_SERVER_TENANT_SLUG".to_string(),
                message: e.to_string(),
            })?;
            self.auth.tenant_slug = Some(slug);
        }

        // auth.signing_key (WYRD_SIGNING_KEY_FILE primary, WYRD_SIGNING_KEY_PEM fallback)
        if let Some(key) = load_signing_key()? {
            self.auth.signing_key = Some(key);
        }

        // kms (WYRD_KMS_*)
        self.kms.apply_env()?;

        Ok(())
    }

    /// Validate the final assembled configuration.
    ///
    /// # Errors
    /// Returns [`ConfigError`] for any violated constraint.
    fn validate(&self) -> Result<(), ConfigError> {
        self.gateway
            .validate(self.deployment_profile.is_production())?;
        self.github
            .resolve(self.deployment_profile.is_production())?;
        self.social
            .resolve(self.deployment_profile.is_production())?;
        self.http.trusted_ingress()?;
        let serves_api = self.role.serves_api();
        if serves_api {
            self.http.require_protected_uplink(
                self.grpc.bind,
                self.deployment_profile.is_production(),
            )?;
        } else {
            self.http.public_origin()?;
        }
        if self.forge.per_tenant_active_cap == Some(0) {
            return Err(ConfigError::Invalid {
                message: "forge.per_tenant_active_cap must be positive".to_owned(),
            });
        }
        if self.forge.target_file_size_bytes == Some(0) {
            return Err(ConfigError::Invalid {
                message: "forge.target_file_size_bytes must be positive".to_owned(),
            });
        }
        // Queries record no reads; retention alone keeps a running query's
        // files, so no query may outlive it. Checked on every target because
        // Forge and Oracle may run on different ones from one configuration.
        if self.forge.snapshot_retention() < self.bifrost.oracle.max_query_deadline() {
            return Err(ConfigError::Invalid {
                message: "forge.snapshot_retention_secs must be at least \
                          bifrost.oracle.max_query_deadline_ms"
                    .to_owned(),
            });
        }
        // Oracle reads and Forge expires query history by the same window, so
        // every target checks it before either starts.
        if !wyrd_spec::vala::expiration::ExpirationHorizon::days(
            self.bifrost.oracle.query_profile_retention_days,
        )
        .is_valid()
        {
            return Err(ConfigError::Invalid {
                message: format!(
                    "bifrost.oracle.query_profile_retention_days must be between 1 and {}",
                    wyrd_spec::vala::expiration::ExpirationHorizon::MAX_DAYS
                ),
            });
        }
        if serves_api {
            if self.bifrost.oracle.max_workers_per_query > 63 {
                return Err(ConfigError::Invalid {
                    message: "bifrost.oracle.max_workers_per_query must be at most 63".to_owned(),
                });
            }
            if self.bifrost.oracle.file_scan_bytes_per_task == Some(0) {
                return Err(ConfigError::Invalid {
                    message: "bifrost.oracle.file_scan_bytes_per_task must be positive".to_owned(),
                });
            }
            // Both time limits share the caller `deadline_ms` range, so every
            // configured value is one a deadline can represent.
            let representable_ms = 1..=u64::from(u32::MAX);
            if self.bifrost.oracle.admission_waiters == 0
                || !representable_ms.contains(&self.bifrost.oracle.max_queue_wait_ms)
                || !representable_ms.contains(&self.bifrost.oracle.default_query_deadline_ms)
                || !representable_ms.contains(&self.bifrost.oracle.max_query_deadline_ms)
                || self.bifrost.oracle.default_query_deadline_ms
                    > self.bifrost.oracle.max_query_deadline_ms
                || self.bifrost.oracle.max_frame_bytes == 0
            {
                return Err(ConfigError::Invalid {
                    message: "bifrost.oracle bounds must be positive and finite".to_owned(),
                });
            }
            let forge_target = self.forge.target_file_size_bytes.unwrap_or(
                vala_bifrost_redux::forge::ForgeConfig::default().default_target_file_size_bytes,
            );
            self.bifrost
                .scribe
                .validate()
                .map_err(|message| ConfigError::Invalid { message })?;
            self.bifrost
                .scribe
                .scribe_geometry(forge_target, 0)
                .map_err(|error| ConfigError::Invalid {
                    message: format!("scribe geometry configuration is invalid: {error}"),
                })?;
            self.validate_oracle_calibration()?;
        }

        // Peer mode is explicit and all-or-nothing. A split target cannot
        // reach the owners it does not run in-process, so it needs peer mode.
        self.bifrost.peer.validate()?;
        if self.role.requires_peer() && !self.bifrost.peer.is_enabled() {
            return Err(ConfigError::Invalid {
                message: "every WYRD_TARGET except 'combined' requires peer mode \
                          (WYRD_PEER_ADDRESS and WYRD_PEER_TLS_DIR)"
                    .to_owned(),
            });
        }
        if self.bifrost.peer.is_enabled()
            && serves_api
            && (binds_overlap(self.bifrost.peer.bind, self.http.bind)
                || binds_overlap(self.bifrost.peer.bind, self.grpc.bind))
        {
            return Err(ConfigError::BindCollision {
                bind: self.bifrost.peer.bind,
            });
        }

        // 1. HTTP and gRPC bind addresses must not overlap.
        if serves_api && binds_overlap(self.http.bind, self.grpc.bind) {
            return Err(ConfigError::BindCollision {
                bind: self.http.bind,
            });
        }

        // 1b. Metrics bind must not collide with HTTP or gRPC when enabled.
        if self.metrics.enabled {
            let metrics_bind =
                self.metrics
                    .resolved_bind(self.http.bind)
                    .ok_or_else(|| ConfigError::Invalid {
                        message:
                            "metrics port arithmetic overflow: HTTP is on port 65535, leaving \
                              no room for the auto-computed metrics port (http_port + 1)"
                                .to_owned(),
                    })?;
            if serves_api
                && (binds_overlap(metrics_bind, self.http.bind)
                    || binds_overlap(metrics_bind, self.grpc.bind))
            {
                return Err(ConfigError::BindCollision { bind: metrics_bind });
            }
        }

        // 1c. The benchmark snapshot exists only in a `bench` build and is
        // served only on an enabled loopback metrics listener: it is an
        // unauthenticated local readout.
        if self.metrics.benchmark_snapshot && !cfg!(feature = "bench") {
            return Err(ConfigError::Invalid {
                message: "metrics.benchmark_snapshot requires a wyrd-server built with the \
                          `bench` feature"
                    .to_owned(),
            });
        }
        if self.metrics.benchmark_snapshot
            && (!self.metrics.enabled || self.metrics.is_public_bind(self.http.bind))
        {
            return Err(ConfigError::Invalid {
                message: "metrics.benchmark_snapshot requires metrics.enabled and a loopback \
                          metrics.bind"
                    .to_owned(),
            });
        }

        // 2. pools.max_connections >= 2
        if self.pools.max_connections < 2 {
            return Err(ConfigError::Invalid {
                message: format!(
                    "pools.max_connections must be >= 2, got {}",
                    self.pools.max_connections
                ),
            });
        }

        // 3. pools.acquire_ms in [100, 60_000]
        if self.pools.acquire_ms < 100 || self.pools.acquire_ms > 60_000 {
            return Err(ConfigError::Invalid {
                message: format!(
                    "pools.acquire_ms must be in [100, 60000], got {}",
                    self.pools.acquire_ms
                ),
            });
        }

        if serves_api {
            // 4. limits.body_bytes >= 1 MiB
            if self.limits.body_bytes < 1_048_576 {
                return Err(ConfigError::Invalid {
                    message: format!(
                        "limits.body_bytes must be >= 1048576 (1 MiB), got {}",
                        self.limits.body_bytes
                    ),
                });
            }

            // 4a. limits.audio_upload_bytes >= 1 MiB
            if self.limits.audio_upload_bytes < 1_048_576 {
                return Err(ConfigError::Invalid {
                    message: format!(
                        "limits.audio_upload_bytes must be >= 1048576 (1 MiB), got {}",
                        self.limits.audio_upload_bytes
                    ),
                });
            }

            // 5. limits.timeout_ms in [1_000, 600_000]
            if self.limits.timeout_ms < 1_000 || self.limits.timeout_ms > 600_000 {
                return Err(ConfigError::Invalid {
                    message: format!(
                        "limits.timeout_ms must be in [1000, 600000], got {}",
                        self.limits.timeout_ms
                    ),
                });
            }

            // 6. limits.concurrency in [1, 1_048_576]
            if self.limits.concurrency < 1 || self.limits.concurrency > 1_048_576 {
                return Err(ConfigError::Invalid {
                    message: format!(
                        "limits.concurrency must be in [1, 1048576], got {}",
                        self.limits.concurrency
                    ),
                });
            }
        }

        // 7. shutdown.drain_ms in [1_000, 60_000]
        if self.shutdown.drain_ms < 1_000 || self.shutdown.drain_ms > 60_000 {
            return Err(ConfigError::Invalid {
                message: format!(
                    "shutdown.drain_ms must be in [1000, 60000], got {}",
                    self.shutdown.drain_ms
                ),
            });
        }

        if serves_api {
            // 8. readiness.tick_ms in [500, 60_000]
            if self.readiness.tick_ms < 500 || self.readiness.tick_ms > 60_000 {
                return Err(ConfigError::Invalid {
                    message: format!(
                        "readiness.tick_ms must be in [500, 60000], got {}",
                        self.readiness.tick_ms
                    ),
                });
            }

            // 9. readiness.probe_timeout_ms in [100, 10_000]
            if self.readiness.probe_timeout_ms < 100 || self.readiness.probe_timeout_ms > 10_000 {
                return Err(ConfigError::Invalid {
                    message: format!(
                        "readiness.probe_timeout_ms must be in [100, 10000], got {}",
                        self.readiness.probe_timeout_ms
                    ),
                });
            }
        }

        // 10. Production profile hardening.
        if serves_api && self.deployment_profile.is_production() && self.grpc.reflection_enabled {
            return Err(ConfigError::Invalid {
                message: "grpc.reflection_enabled must be false in production profile".to_string(),
            });
        }

        // 13. telemetry.service_name, when Some, must be non-empty.
        if let Some(name) = &self.telemetry.service_name
            && name.is_empty()
        {
            return Err(ConfigError::Invalid {
                message: "telemetry.service_name must not be empty when set".to_string(),
            });
        }

        // 14. telemetry.endpoint, when set, must be a valid URL with an
        //     accepted scheme and no userinfo, query string, or fragment.
        if let Some(endpoint) = &self.telemetry.endpoint {
            validate_otlp_endpoint(endpoint).map_err(|msg| ConfigError::Invalid {
                message: format!("telemetry.endpoint is invalid: {msg}"),
            })?;
        }

        self.platform_metrics.endpoint()?;

        // 15. telemetry.sample_ratio, when set, must be in [0.0, 1.0].
        self.telemetry
            .operator_sample_ratio()
            .map_err(|message| ConfigError::Invalid { message })?;

        // 16. Each trusted_issuers entry must have non-empty required fields and
        //     coherent client_auth (secret present iff secret_basic/secret_post).
        if serves_api {
            for (idx, issuer) in self.trusted_issuers.iter().enumerate() {
                let loc = |field: &str| format!("trusted_issuers[{idx}].{field}");

                if issuer.issuer.is_empty() {
                    return Err(ConfigError::Invalid {
                        message: format!("{} must not be empty", loc("issuer")),
                    });
                }
                if issuer.client_id.is_empty() {
                    return Err(ConfigError::Invalid {
                        message: format!("{} must not be empty", loc("client_id")),
                    });
                }
                if issuer.expected_audience.is_empty() {
                    return Err(ConfigError::Invalid {
                        message: format!("{} must not be empty", loc("expected_audience")),
                    });
                }
                match &issuer.client_auth {
                    ClientAuthEntry::SecretBasic(s) | ClientAuthEntry::SecretPost(s) => {
                        if s.expose_secret().is_empty() {
                            return Err(ConfigError::Invalid {
                                message: format!("{} secret must not be empty", loc("client_auth")),
                            });
                        }
                    }
                    ClientAuthEntry::PrivateKeyJwt | ClientAuthEntry::Public => {}
                }
            }

            // 17. Each workload_bindings entry must name its issuer and subject.
            for (idx, binding) in self.workload_bindings.iter().enumerate() {
                let loc = |field: &str| format!("workload_bindings[{idx}].{field}");

                for (field, value) in [
                    ("issuer", binding.issuer.as_str()),
                    ("subject", binding.subject.as_str()),
                ] {
                    if value.is_empty() {
                        return Err(ConfigError::Invalid {
                            message: format!("{} must not be empty", loc(field)),
                        });
                    }
                }
            }

            // 18. Issuers/bindings require an explicit implicit-tenant slug. Boot
            //     binds every issuer/binding to this tenant via the same slug path
            //     the request handlers use; without it boot can resolve no tenant
            //     and must fail closed, so reject the config here.
            if (!self.trusted_issuers.is_empty() || !self.workload_bindings.is_empty())
                && self.auth.tenant_slug.is_none()
            {
                return Err(ConfigError::Invalid {
                    message: "[auth] tenant_slug is required when trusted_issuers or \
                          workload_bindings are configured"
                        .to_string(),
                });
            }
        }

        // Metrics endpoint is unauthenticated; warn if it is exposed beyond
        // loopback in production. Not an error — routable scrape is a valid,
        // network-policy-protected choice — but it must be deliberate.
        if self.metrics.enabled
            && self.deployment_profile.is_production()
            && self.metrics.is_public_bind(self.http.bind)
            && let Some(bind) = self.metrics.resolved_bind(self.http.bind)
        {
            tracing::warn!(
                %bind,
                "unauthenticated /metrics is bound to a non-loopback address in \
                 production; ensure a network policy restricts scrape access"
            );
        }

        Ok(())
    }

    /// Validates the optional activation profile for a configured Oracle role.
    ///
    /// No profile is the default: boot derives the admission split from the
    /// node's own resource plan, so a single `all` process starts without
    /// calibration evidence. A supplied profile must be complete schema-v1
    /// evidence; production accepts only `approved`, and development requires
    /// an explicit opt-in before it may use a candidate.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Invalid`] when a supplied profile is unreadable,
    /// malformed, unsupported, unapproved in production, or unapproved without
    /// the development opt-in.
    fn validate_oracle_calibration(&self) -> Result<(), ConfigError> {
        if !self.bifrost_roles().contains(&BifrostRuntimeRole::Oracle) {
            return Ok(());
        }
        if self
            .bifrost
            .oracle
            .calibration_profile
            .as_os_str()
            .is_empty()
        {
            return Ok(());
        }
        let path = &self.bifrost.oracle.calibration_profile;
        let contents = std::fs::read_to_string(path).map_err(|error| ConfigError::Invalid {
            message: format!(
                "failed to read Oracle calibration profile {}: {error}",
                path.display()
            ),
        })?;
        let profile: OracleCalibrationProfile =
            toml::from_str(&contents).map_err(|error| ConfigError::Invalid {
                message: format!(
                    "failed to parse Oracle calibration profile {}: {error}",
                    path.display()
                ),
            })?;
        profile
            .validate_complete()
            .map_err(|message| ConfigError::Invalid {
                message: format!(
                    "invalid Oracle calibration profile {}: {message}",
                    path.display()
                ),
            })?;
        if profile.status == OracleCalibrationStatus::Approved {
            return Ok(());
        }
        if !self.deployment_profile.is_production() && self.bifrost.oracle.allow_unapproved_profile
        {
            return Ok(());
        }
        Err(ConfigError::Invalid {
            message: "Oracle calibration profile must be approved; development may set \
                      allow_unapproved_profile=true explicitly"
                .to_owned(),
        })
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Internal helpers
// ──────────────────────────────────────────────────────────────────────────────

/// Read an environment variable, returning `None` if unset and
/// `Err(EmptyEnvVar)` if set but empty.
///
/// # Errors
/// Returns [`ConfigError::EmptyEnvVar`] for a set but empty value and
/// [`ConfigError::BadEnvVar`] for a value that is not valid UTF-8.
fn env_opt(key: &str) -> Result<Option<String>, ConfigError> {
    match env::var(key) {
        Ok(v) if v.is_empty() => Err(ConfigError::EmptyEnvVar {
            key: key.to_string(),
        }),
        Ok(v) => Ok(Some(v)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(ConfigError::BadEnvVar {
            key: key.to_string(),
            message: "value is not valid UTF-8".to_string(),
        }),
    }
}

/// Parses one optional absolute resource override while preserving file config.
///
/// # Errors
///
/// Returns [`ConfigError`] when the environment value is empty, non-Unicode,
/// or cannot be parsed into the requested numeric type.
fn parse_optional_env<T>(key: &str, current: Option<T>) -> Result<Option<T>, ConfigError>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    env_opt(key)?.map_or(Ok(current), |value| {
        value
            .parse::<T>()
            .map(Some)
            .map_err(|error| ConfigError::BadEnvVar {
                key: key.to_owned(),
                message: error.to_string(),
            })
    })
}

/// Load Wyrd's own signing-key PEM from the environment.
///
/// `WYRD_SIGNING_KEY_FILE` (a path to a mounted secret) is the primary source;
/// `WYRD_SIGNING_KEY_PEM` (inline PEM) is the fallback. The file form is
/// preferred because a k8s Secret volume keeps the PEM out of the process
/// environment and `env` dumps. Setting both is a configuration error. The
/// file is read through [`read_secret_file`], so it must be a regular, owner-only file no larger than one secret.
///
/// # Errors
/// Returns [`ConfigError::ConflictingEnvVars`] when both sources are set and
/// [`ConfigError::ReadSigningKey`] when the file is refused.
fn load_signing_key() -> Result<Option<SecretString>, ConfigError> {
    let file = env_opt("WYRD_SIGNING_KEY_FILE")?;
    let inline = env_opt("WYRD_SIGNING_KEY_PEM")?;
    match (file, inline) {
        (Some(_), Some(_)) => Err(ConfigError::ConflictingEnvVars {
            keys: vec![
                "WYRD_SIGNING_KEY_FILE".to_string(),
                "WYRD_SIGNING_KEY_PEM".to_string(),
            ],
        }),
        (Some(path), None) => {
            let path = PathBuf::from(path);
            let pem = read_secret_file(&path)
                .map_err(|reason| ConfigError::ReadSigningKey { path, reason })?;
            Ok(Some(SecretString::from(pem)))
        }
        (None, Some(pem)) => Ok(Some(SecretString::from(pem))),
        (None, None) => Ok(None),
    }
}

/// Parse a boolean flag from a `0`/`1` string.
fn parse_flag(val: &str, key: &str) -> Result<bool, ConfigError> {
    match val {
        "1" => Ok(true),
        "0" => Ok(false),
        _ => Err(ConfigError::BadEnvVar {
            key: key.to_string(),
            message: format!("expected 0 or 1, got {val:?}"),
        }),
    }
}

/// Validate an OTLP endpoint URL string.
///
/// Accepted schemes: `http`, `https`, `grpc`. Userinfo, query string, and
/// fragment are rejected.
fn validate_otlp_endpoint(url_str: &str) -> Result<(), String> {
    let url = url::Url::parse(url_str).map_err(|e| e.to_string())?;
    let scheme = url.scheme();
    if !["http", "https", "grpc"].contains(&scheme) {
        return Err(format!(
            "scheme must be http, https, or grpc; got {scheme:?}"
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("userinfo (username or password) is not permitted".to_string());
    }
    if url.query().is_some() {
        return Err("query string is not permitted".to_string());
    }
    if url.fragment().is_some() {
        return Err("fragment is not permitted".to_string());
    }
    Ok(())
}

// ──────────────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Mutex;

    use chrono::{DateTime, Utc};

    use super::*;
    use vala_bifrost_redux::resources::{
        ORACLE_PARTITION_WORKING_MEMORY_BYTES, ResourcePlan, ScribeWorkers, oracle_worker_slots,
    };

    /// Serialize env-var tests so concurrent test threads cannot interfere.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    // ── helpers ──────────────────────────────────────────────────────────────

    /// Parse a TOML test fixture and explicitly allow an unapproved development Oracle profile.
    ///
    /// Production validation is unchanged; callers testing Oracle activation policy must build
    /// an explicit production configuration and calibration profile instead.
    fn from_toml_str_with_dev_oracle_opt_in(s: &str) -> Result<WyrdServerConfig, ConfigError> {
        let mut config =
            toml::from_str::<WyrdServerConfig>(s).map_err(|source| ConfigError::ParseToml {
                path: PathBuf::from("<test-string>"),
                source,
            })?;
        config.bifrost.oracle.allow_unapproved_profile = true;
        Ok(config)
    }

    // ── 1. Default config validates ───────────────────────────────────────────

    #[test]
    fn default_config_validates() {
        let cfg = WyrdServerConfig::default();
        assert_eq!(cfg.role, ServerTarget::Combined);
        assert_eq!(cfg.bifrost_roles().len(), 4);
        cfg.validate()
            .expect("default all-in-one config validates without a calibration profile");
    }

    /// Proves each closed target parses from its one spelling and derives its
    /// Bifrost owners and Verifier work; removed targets have no alias.
    ///
    /// # Panics
    /// Panics when a closed target fails to parse, derives the wrong owners or
    /// work, or a removed target name still parses.
    #[test]
    fn targets_derive_bifrost_owners_and_verifier_work() {
        use BifrostRuntimeRole::{ForgeCoordinator, ForgeWorker, Oracle, Scribe};
        let cases = [
            (
                "combined",
                vec![Scribe, ForgeCoordinator, ForgeWorker, Oracle],
                true,
                true,
            ),
            ("direct", vec![Scribe, Oracle], true, false),
            ("worker", vec![Scribe, Oracle], false, true),
            ("bifrost-ingest", vec![Scribe], false, false),
            ("bifrost-query", vec![Oracle], false, false),
            (
                "bifrost-maintenance",
                vec![ForgeCoordinator, ForgeWorker],
                false,
                false,
            ),
        ];
        assert_eq!(cases.len(), ServerTarget::NAMES.len());
        for (name, owners, direct, queued) in cases {
            let target = ServerTarget::parse(name).expect("a closed target parses");
            assert_eq!(target.name(), name);
            let roles = BifrostRoles::for_target(target);
            assert_eq!(roles.len(), owners.len(), "{name}");
            assert!(owners.iter().all(|role| roles.contains(role)), "{name}");
            assert_eq!(target.runs_direct(), direct, "{name}");
            assert_eq!(target.runs_queued(), queued, "{name}");
            assert_eq!(target.requires_peer(), name != "combined", "{name}");
            assert_eq!(target.serves_api(), name != "bifrost-maintenance", "{name}");
        }
        for removed in ["all", "server", "oracle", "scribe", "forge-worker"] {
            assert_eq!(ServerTarget::parse(removed), None, "{removed} has no alias");
        }
    }

    /// Proves each target refuses the Verifier work it does not run with the
    /// one stable wrong-target error naming the target.
    ///
    /// # Panics
    /// Panics when a target refuses work it runs, accepts work it does not
    /// run, or refuses with another error, status or target name.
    #[test]
    fn targets_refuse_verifier_work_they_do_not_run() {
        let code = |result: Result<(), wyrd_spec::error::WyrdError>| {
            result.err().map(|error| error.code())
        };
        for target in [ServerTarget::Combined, ServerTarget::Direct] {
            assert_eq!(code(target.require_direct("verification.execute")), None);
        }
        for target in [ServerTarget::Combined, ServerTarget::Worker] {
            assert_eq!(code(target.require_queued("verification.enqueue")), None);
        }
        let refused = ServerTarget::Direct
            .require_queued("verification.enqueue")
            .expect_err("direct refuses queued work");
        assert_eq!(refused.status(), 421);
        let wyrd_spec::error::WyrdError::VerificationWrongTarget { details, .. } = refused else {
            panic!("direct refuses with the wrong-target error");
        };
        assert_eq!(details["target"], "direct", "the refusal names this target");
        for target in [
            ServerTarget::Worker,
            ServerTarget::BifrostIngest,
            ServerTarget::BifrostQuery,
            ServerTarget::BifrostMaintenance,
        ] {
            assert_eq!(
                code(target.require_direct("verification.execute")),
                Some("WYRD_VERIFICATION_421_WRONG_TARGET"),
                "{target:?}"
            );
        }
    }

    /// Proves the Forge maintenance target ignores malformed settings for
    /// services it does not own while retaining its local concurrency guard,
    /// and still bounds the query-history window Forge expires by.
    #[test]
    fn maintenance_validation_ignores_api_only_settings() {
        let mut config = WyrdServerConfig {
            deployment_profile: DeploymentProfile::Production,
            role: ServerTarget::BifrostMaintenance,
            ..WyrdServerConfig::default()
        };
        config.bifrost.peer = BifrostPeerConfig {
            address: Some("maintenance-0.peers.svc:50052".to_owned()),
            tls_dir: Some(PathBuf::from("/etc/wyrd/peer")),
            ..BifrostPeerConfig::default()
        };
        config.bifrost.scribe.coordination_threads = Some(0);
        config.bifrost.oracle.admission_waiters = 0;
        config.bifrost.oracle.calibration_profile = PathBuf::from("/\0malformed");
        config.http.bind = config.grpc.bind;
        config.grpc.reflection_enabled = true;
        config.limits.body_bytes = 0;
        config.limits.timeout_ms = 0;
        config.limits.concurrency = 0;
        config.readiness.tick_ms = 0;
        config.readiness.probe_timeout_ms = 0;
        config.metrics.enabled = false;

        config
            .validate()
            .expect("bifrost-maintenance validates only owned Forge, peer, and metrics settings");

        // Forge expires query history by this window, so maintenance checks it.
        let max = wyrd_spec::vala::expiration::ExpirationHorizon::MAX_DAYS;
        for days in [0, max + 1] {
            config.bifrost.oracle.query_profile_retention_days = days;
            let error = config
                .validate()
                .expect_err("maintenance refuses a retention outside the horizon range");
            assert!(
                matches!(&error, ConfigError::Invalid { message }
                    if message.contains("bifrost.oracle.query_profile_retention_days")),
                "{days} days: {error}"
            );
        }
        for days in [1, 2, 7, max] {
            config.bifrost.oracle.query_profile_retention_days = days;
            config
                .validate()
                .unwrap_or_else(|error| panic!("maintenance accepts {days} days: {error}"));
        }
    }

    /// Proves API-owning roles reject the same malformed service settings.
    #[test]
    fn api_roles_reject_forge_worker_only_validation_bypass() {
        for role in [ServerTarget::Combined, ServerTarget::Direct] {
            let mut config = WyrdServerConfig {
                deployment_profile: DeploymentProfile::Production,
                role,
                ..WyrdServerConfig::default()
            };
            config.bifrost.scribe.coordination_threads = Some(0);
            config.grpc.reflection_enabled = true;
            config.limits.body_bytes = 0;
            config.limits.timeout_ms = 0;
            config.limits.concurrency = 0;
            config.readiness.tick_ms = 0;
            config.readiness.probe_timeout_ms = 0;
            config.metrics.enabled = false;

            assert!(
                config.validate().is_err(),
                "{role:?} must reject malformed API-owned settings"
            );
        }
    }

    /// Proves a production peer pod validates with no public gRPC certificate:
    /// public TLS terminates at the edge, the official image's nginx speaks
    /// plaintext gRPC to the server, and peer mTLS uses `WYRD_PEER_TLS_DIR`.
    #[test]
    fn production_peer_target_needs_no_public_grpc_certificate() {
        for role in [ServerTarget::Combined, ServerTarget::BifrostQuery] {
            let mut config = WyrdServerConfig {
                deployment_profile: DeploymentProfile::Production,
                role,
                ..WyrdServerConfig::default()
            };
            config.bifrost.peer.address = Some("wyrd-core-0.wyrd-core:50052".to_owned());
            config.bifrost.peer.tls_dir = Some(PathBuf::from("/etc/wyrd/peer"));

            config
                .validate()
                .unwrap_or_else(|error| panic!("{role:?} peer pod must validate: {error}"));
        }
    }

    /// Every promoted `[forge]` operational field is optional; an omitted
    /// section leaves them all `None`, which the boot resolver maps to the
    /// compiled `ForgeConfig` defaults.
    #[test]
    fn forge_operational_fields_default_to_none_when_absent() {
        let config = from_toml_str_with_dev_oracle_opt_in("").expect("empty config parses");
        let forge = &config.forge;
        assert_eq!(forge.per_tenant_active_cap, None);
        assert_eq!(forge.orphan_gc_ttl_secs, None);
        assert_eq!(forge.orphan_gc_max_list_pages, None);
        assert_eq!(forge.orphan_gc_run_budget_secs, None);
        assert_eq!(forge.maintenance_interval_secs, None);
    }

    /// A `[forge]` section parses every promoted operational field onto
    /// `config.forge`.
    #[test]
    fn forge_operational_fields_parse_from_toml() {
        let toml = r"
[forge]
per_tenant_active_cap = 2
orphan_gc_ttl_secs = 3600
orphan_gc_max_list_pages = 64
orphan_gc_run_budget_secs = 30
maintenance_interval_secs = 45
";
        let config = from_toml_str_with_dev_oracle_opt_in(toml).expect("forge section parses");
        let forge = &config.forge;
        assert_eq!(forge.per_tenant_active_cap, Some(2));
        assert_eq!(forge.orphan_gc_ttl_secs, Some(3600));
        assert_eq!(forge.orphan_gc_max_list_pages, Some(64));
        assert_eq!(forge.orphan_gc_run_budget_secs, Some(30));
        assert_eq!(forge.maintenance_interval_secs, Some(45));
    }

    /// An unknown key under `[forge]` is rejected at parse time by
    /// `deny_unknown_fields`.
    #[test]
    fn forge_rejects_unknown_field() {
        let toml = "[forge]\nnot_a_real_forge_field = 1\n";
        assert!(from_toml_str_with_dev_oracle_opt_in(toml).is_err());
    }

    /// The server memory minimum and the shared Bifrost cap resolve to one
    /// boot plan or one boot error, and the removed settings have no alias.
    ///
    /// An 8-GiB observation yields 1-GiB server headroom and a 7-GiB cap by
    /// default; the file and `WYRD_SERVER_MEMORY_MIN_BYTES` raise the minimum,
    /// `WYRD_BIFROST_MEMORY_LIMIT_BYTES` lowers the cap, and an impossible
    /// combination refuses. The deleted unmanaged-reserve and Forge-budget
    /// settings are rejected by `deny_unknown_fields`, and their environment
    /// variables change nothing.
    ///
    /// # Panics
    ///
    /// Panics when a combination resolves differently, an impossible one is
    /// accepted, or a removed setting is still honoured.
    #[test]
    fn server_memory_minimum_rejects_impossible_plan() {
        use vala_bifrost_redux::resources::{
            BifrostResourceError, BifrostRole, BifrostRuntimeResources, ResourceSource,
            SystemResourceSnapshot,
        };
        const GIB: usize = 1024 * 1024 * 1024;
        let _guard = ENV_LOCK.lock().expect("environment test lock");
        let resolve = |config: &WyrdServerConfig| {
            BifrostRuntimeResources::from_snapshot(
                SystemResourceSnapshot {
                    memory_limit_bytes: 8 * GIB,
                    effective_cpu: 4,
                    scratch_capacity_bytes: 64 * GIB as u64,
                    scratch_available_bytes: 64 * GIB as u64,
                    memory_source: ResourceSource::Injected,
                    cpu_source: ResourceSource::Injected,
                },
                config.bifrost.resource_policy(
                    [BifrostRole::Scribe, BifrostRole::Oracle, BifrostRole::Forge]
                        .into_iter()
                        .collect(),
                    None,
                    None,
                ),
            )
            .map(|runtime| {
                let plan = runtime.plan();
                (plan.server_memory_min_bytes, plan.managed_memory_bytes)
            })
        };

        let bare = from_toml_str_with_dev_oracle_opt_in("").expect("empty config parses");
        assert_eq!(resolve(&bare).expect("default plan"), (GIB, 7 * GIB));
        let raised = from_toml_str_with_dev_oracle_opt_in(
            "[bifrost.resources]\nserver_memory_min_bytes = 2147483648\n",
        )
        .expect("the minimum parses from the resource section");
        assert_eq!(
            resolve(&raised).expect("raised minimum"),
            (2 * GIB, 6 * GIB)
        );

        temp_env::with_vars(
            [
                ("WYRD_SERVER_MEMORY_MIN_BYTES", Some("3221225472")),
                ("WYRD_BIFROST_MEMORY_LIMIT_BYTES", Some("4294967296")),
                ("WYRD_BIFROST_UNMANAGED_RESERVE_BYTES", Some("1")),
                (
                    "WYRD_BIFROST_FORGE_COMPACTION_MEMORY_LIMIT_BYTES",
                    Some("1"),
                ),
            ],
            || {
                let mut config = raised.clone();
                config
                    .apply_env_overrides()
                    .expect("the documented overrides apply and removed ones are inert");
                assert_eq!(resolve(&config).expect("env plan"), (3 * GIB, 4 * GIB));
            },
        );

        for impossible in [
            "server_memory_min_bytes = 1073741823",
            "server_memory_min_bytes = 8589934592",
            "memory_limit_bytes = 0",
            "memory_limit_bytes = 7516192769",
        ] {
            let config = from_toml_str_with_dev_oracle_opt_in(&format!(
                "[bifrost.resources]\n{impossible}\n"
            ))
            .expect("an impossible value still parses");
            assert!(
                matches!(
                    resolve(&config),
                    Err(BifrostResourceError::InvalidPlan { .. })
                ),
                "{impossible} must refuse boot"
            );
        }
        for removed in [
            "unmanaged_reserve_bytes = 268435456",
            "forge_compaction_memory_limit_bytes = 268435456",
        ] {
            assert!(
                from_toml_str_with_dev_oracle_opt_in(&format!("[bifrost.resources]\n{removed}\n"))
                    .is_err(),
                "{removed} has no alias"
            );
        }
    }

    /// The deleted per-worker executor concurrency knob stays deleted and the
    /// per-tenant fairness cap defaults directly to one.
    ///
    /// # Panics
    ///
    /// Panics when the removed executor knob is still accepted or the
    /// per-tenant cap does not default to one.
    #[test]
    fn forge_worker_concurrency_knob_stays_removed() {
        let bare = from_toml_str_with_dev_oracle_opt_in("").expect("empty config parses");
        assert_eq!(
            bare.forge.resolved_per_tenant_active_cap(),
            1,
            "the fairness cap no longer tracks a deleted executor count"
        );

        // The deleted executor knob is not silently tolerated anywhere.
        assert!(
            from_toml_str_with_dev_oracle_opt_in("[forge]\nworker_concurrency = 4\n").is_err(),
            "`deny_unknown_fields` must reject the removed executor knob"
        );

        // An explicit cap still overrides the direct default.
        let capped = ForgeRuntimeConfig {
            per_tenant_active_cap: Some(2),
            ..ForgeRuntimeConfig::default()
        };
        assert_eq!(capped.resolved_per_tenant_active_cap(), 2);
    }

    /// The Forge target and the Scribe shard and file settings take a
    /// positive environment override over the file value, and a zero or
    /// malformed value is refused at boot.
    ///
    /// # Panics
    ///
    /// Panics when an override does not win, or a zero or malformed value is
    /// accepted.
    #[test]
    fn file_target_environment_overrides_win_and_refuse_nonpositive_values() {
        let _guard = ENV_LOCK.lock().expect("environment test lock");
        let file = from_toml_str_with_dev_oracle_opt_in(
            "[forge]\ntarget_file_size_bytes = 268435456\n\n[bifrost.scribe]\nshard_count = 2\nmax_file_size_on_disk = 128\nmax_file_size_in_memory = 1024\nmax_file_retention_time = 30\n",
        )
        .expect("file targets parse");
        assert_eq!(file.forge.target_file_size_bytes, Some(268_435_456));
        let scribe = &file.bifrost.scribe;
        assert_eq!(
            (
                scribe.shard_count,
                scribe.max_file_size_on_disk,
                scribe.max_file_size_in_memory,
                scribe.max_file_retention_time,
            ),
            (2, Some(128), Some(1024), 30)
        );
        temp_env::with_vars(
            [
                (
                    "WYRD_BIFROST_FORGE_TARGET_FILE_SIZE_BYTES",
                    Some("2147483648"),
                ),
                ("WYRD_SCRIBE_SHARD_COUNT", Some("8")),
                ("WYRD_MAX_FILE_SIZE_ON_DISK", Some("256")),
                ("WYRD_MAX_FILE_SIZE_IN_MEMORY", Some("2048")),
                ("WYRD_MAX_FILE_RETENTION_TIME", Some("60")),
            ],
            || {
                let mut config = file.clone();
                config.apply_env_overrides().expect("overrides apply");
                assert_eq!(config.forge.target_file_size_bytes, Some(2_147_483_648));
                let scribe = &config.bifrost.scribe;
                assert_eq!(
                    (
                        scribe.shard_count,
                        scribe.max_file_size_on_disk,
                        scribe.max_file_size_in_memory,
                        scribe.max_file_retention_time,
                    ),
                    (8, Some(256), Some(2048), 60)
                );
                config.validate().expect("positive targets validate");
            },
        );
        for key in [
            "WYRD_BIFROST_FORGE_TARGET_FILE_SIZE_BYTES",
            "WYRD_SCRIBE_SHARD_COUNT",
            "WYRD_MAX_FILE_SIZE_ON_DISK",
            "WYRD_MAX_FILE_SIZE_IN_MEMORY",
            "WYRD_MAX_FILE_RETENTION_TIME",
        ] {
            temp_env::with_vars([(key, Some("0"))], || {
                let mut config = file.clone();
                config.apply_env_overrides().expect("zero parses as bytes");
                assert!(config.validate().is_err(), "{key}=0 is refused at boot");
            });
            temp_env::with_vars([(key, Some("1GiB"))], || {
                assert!(
                    file.clone().apply_env_overrides().is_err(),
                    "{key} must be a byte count"
                );
            });
        }
    }

    /// The server TOML file sets the process model-call capacity, the
    /// direct and queued execution slots, and the queued deadline; values it
    /// leaves out keep their defaults, and an environment variable overrides
    /// its file value alone, repairing a file value that is zero, overflows
    /// its unit, or is no representable deadline; an invalid variable refuses
    /// even over a valid file value. A winning zero, overflowing, or
    /// unrepresentable file value is refused naming its key: a count above
    /// the semaphore maximum, which itself applies, or a deadline past the
    /// latest `DateTime<Utc>` from now, while one just inside applies. A
    /// negative count, a removed per-lane model-call key, and a removed
    /// queued share key do not parse.
    ///
    /// # Panics
    /// Panics when a file value is not resolved, the environment does not
    /// win, or a bad file or environment value is accepted or refused under
    /// another name.
    #[test]
    fn verification_capacity_file_values_resolve_under_env() {
        /// Every capacity setting the file carries.
        const FILE: &str = "
            [verification]
            direct_executions = 7
            queued_executions = 9
            execution_timeout_ms = 7200000
            model_calls = 11
        ";
        let _guard = ENV_LOCK.lock().expect("environment test lock");
        let file = |contents: &str| {
            toml::from_str::<WyrdServerConfig>(contents).map(|config| config.verification)
        };
        let mut config = file(FILE).expect("the file parses");
        config.resolve_limits().expect("file values apply");
        assert_eq!(
            (
                config.limits.direct_executions,
                config.runtime.execution_slots,
                config.runtime.execution_timeout,
            ),
            (7, 9, Duration::from_hours(2))
        );
        assert_eq!(config.limits.model_calls, 11);
        assert_eq!(
            (config.limits.verify_timeout, config.runtime.lease),
            (
                HostedLimits::default().verify_timeout,
                RuntimeLimits::default().lease
            ),
            "settings the file cannot carry keep their defaults"
        );
        temp_env::with_vars(
            [
                ("WYRD_VERIFICATION_DIRECT_EXECUTIONS", Some("2")),
                ("WYRD_VERIFICATION_MODEL_CALLS", Some("23")),
            ],
            || {
                let mut config = file(FILE).expect("the file parses");
                config.resolve_limits().expect("overrides apply");
                assert_eq!(
                    (
                        config.limits.direct_executions,
                        config.limits.model_calls,
                        config.runtime.execution_slots,
                    ),
                    (2, 23, 9),
                    "the environment wins over the file, value by value"
                );
            },
        );
        // A valid environment value repairs a stale file value that is zero,
        // out of range, or is no representable deadline.
        let stale = "
            [verification]
            queued_executions = 0
            execution_timeout_ms = 9223372036854775807
        ";
        temp_env::with_vars(
            [
                ("WYRD_VERIFICATION_QUEUED_EXECUTIONS", Some("9")),
                ("WYRD_VERIFICATION_EXECUTION_TIMEOUT_MS", Some("7200000")),
            ],
            || {
                let mut config = file(stale).expect("the file parses");
                config
                    .resolve_limits()
                    .expect("the environment wins over invalid file values");
                assert_eq!(
                    (
                        config.runtime.execution_slots,
                        config.runtime.execution_timeout,
                    ),
                    (9, Duration::from_hours(2))
                );
            },
        );
        for (key, value, contents) in [
            (
                "WYRD_VERIFICATION_QUEUED_EXECUTIONS",
                "0",
                "[verification]\nqueued_executions = 9",
            ),
            (
                "WYRD_VERIFICATION_EXECUTION_TIMEOUT_MS",
                "18446744073709551615",
                "[verification]\nexecution_timeout_ms = 7200000",
            ),
        ] {
            temp_env::with_vars([(key, Some(value))], || {
                let error = file(contents)
                    .expect("the file parses")
                    .resolve_limits()
                    .expect_err("an invalid environment winner refuses");
                assert!(error.to_string().contains(key), "{key}: {error}");
            });
        }
        for (contents, named) in [
            (
                "[verification]\nqueued_executions = 0",
                "verification.queued_executions",
            ),
            (
                "[verification]\nexecution_timeout_ms = 0",
                "verification.execution_timeout_ms",
            ),
            (
                "[verification]\nmodel_calls = 0",
                "verification.model_calls",
            ),
        ] {
            let error = file(contents)
                .expect("the file parses")
                .resolve_limits()
                .expect_err("a bad file value refuses");
            assert!(error.to_string().contains(named), "{contents}: {error}");
        }
        // Every admission count must fit a semaphore, and a deadline must be a
        // timestamp from now: signed milliseconds bound as an interval of
        // signed microseconds and read back as a `DateTime<Utc>`.
        let permits = tokio::sync::Semaphore::MAX_PERMITS;
        let mut config = file(&format!("[verification]\ndirect_executions = {permits}"))
            .expect("the file parses");
        config
            .resolve_limits()
            .expect("the most permits a semaphore holds apply");
        assert_eq!(config.limits.direct_executions, permits);
        let hour = 3_600_000;
        let room = (DateTime::<Utc>::MAX_UTC - Utc::now()).num_milliseconds();
        let mut config = file(&format!(
            "[verification]\nexecution_timeout_ms = {}",
            room - hour
        ))
        .expect("the file parses");
        config
            .resolve_limits()
            .expect("a deadline inside the timestamp range applies");
        assert_eq!(
            config.runtime.execution_timeout,
            Duration::from_millis(u64::try_from(room - hour).expect("positive"))
        );
        for (contents, named) in [
            (
                "[verification]\ndirect_executions = 9223372036854775807".to_owned(),
                "verification.direct_executions",
            ),
            (
                format!("[verification]\nqueued_executions = {}", permits + 1),
                "verification.queued_executions",
            ),
            (
                format!("[verification]\nmodel_calls = {}", permits + 1),
                "verification.model_calls",
            ),
            (
                "[verification]\nexecution_timeout_ms = 9223372036854775807".to_owned(),
                "verification.execution_timeout_ms",
            ),
            (
                format!("[verification]\nexecution_timeout_ms = {}", room + hour),
                "verification.execution_timeout_ms",
            ),
        ] {
            let error = file(&contents)
                .expect("the file parses")
                .resolve_limits()
                .expect_err("an unrepresentable file value refuses");
            assert!(error.to_string().contains(named), "{contents}: {error}");
        }
        assert!(
            file("[verification]\nmodel_calls = -1").is_err(),
            "a negative count does not parse"
        );
        assert!(
            file("[verification.queued]\nmodel_calls = 2").is_err(),
            "the per-lane model-call counts are gone"
        );
        assert!(
            file("[verification]\nqueued_memory_percent = 25").is_err(),
            "the queued share percentages are gone"
        );
    }

    /// Unset Deployment limits keep the approved defaults; set ones apply
    /// in their binary units; malformed, zero, overflowing, inconsistent, and
    /// unrepresentable values refuse startup naming the variable: a count
    /// above the semaphore maximum and a queued deadline beyond signed milliseconds or the timestamp
    /// range.
    ///
    /// # Panics
    /// Panics when a limit is misparsed or a bad value is accepted.
    #[test]
    fn verification_limits_env_applies_and_refuses() {
        let _guard = ENV_LOCK.lock().expect("environment test lock");
        let mut config = VerificationConfig::default();
        config.resolve_limits().expect("defaults apply");
        assert_eq!(config.limits, HostedLimits::default());
        assert_eq!(config.runtime, RuntimeLimits::default());
        assert_eq!(config.limits.agent_tool_max_calls, 128);
        assert_eq!(config.limits.tool_argument_max_bytes, 64 * 1024);
        assert_eq!(config.limits.tool_result_max_bytes, 64 * 1024);
        temp_env::with_vars(
            [
                ("WYRD_VERIFICATION_FILE_MAX_MIB", Some("5")),
                ("WYRD_VERIFICATION_TOOL_RESULT_MAX_KIB", Some("8")),
                ("WYRD_VERIFICATION_TIMEOUT_MS", Some("1500")),
                ("WYRD_VERIFICATION_DIRECT_EXECUTIONS", Some("3")),
                ("WYRD_VERIFICATION_MODEL_CALLS", Some("9")),
                ("WYRD_VERIFICATION_QUEUED_EXECUTIONS", Some("11")),
                ("WYRD_VERIFICATION_EXECUTION_TIMEOUT_MS", Some("7200000")),
                ("WYRD_VERIFICATION_AGENT_TOOL_MAX_CALLS", Some("3")),
                ("WYRD_VERIFICATION_TOOL_ARGUMENT_MAX_KIB", Some("2")),
            ],
            || {
                let mut config = VerificationConfig::default();
                config.resolve_limits().expect("overrides apply");
                assert_eq!(config.limits.file_max_bytes, 5 * 1024 * 1024);
                assert_eq!(config.limits.tool_result_max_bytes, 8 * 1024);
                assert_eq!(config.limits.verify_timeout, Duration::from_millis(1500));
                assert_eq!(config.limits.direct_executions, 3);
                assert_eq!(config.limits.model_calls, 9);
                assert_eq!(config.runtime.execution_slots, 11);
                assert_eq!(config.runtime.execution_timeout, Duration::from_hours(2));
                assert_eq!(
                    config.runtime.lease,
                    RuntimeLimits::default().lease,
                    "only the queued slots and deadline are configurable"
                );
                assert_eq!(config.limits.agent_tool_max_calls, 3);
                assert_eq!(config.limits.tool_argument_max_bytes, 2 * 1024);
            },
        );
        for (key, value) in [
            ("WYRD_VERIFICATION_MODEL_CALLS", "-2"),
            ("WYRD_VERIFICATION_QUEUED_EXECUTIONS", "many"),
            ("WYRD_VERIFICATION_EXECUTION_TIMEOUT_MS", "0"),
            ("WYRD_VERIFICATION_CODE_TIMEOUT_MS", "ten"),
            ("WYRD_VERIFICATION_SCRATCH_MAX_MIB", "-1"),
            ("WYRD_VERIFICATION_FILES_MAX_MIB", "18446744073709551615"),
            (
                "WYRD_VERIFICATION_EXECUTION_TIMEOUT_MS",
                "18446744073709551615",
            ),
            (
                "WYRD_VERIFICATION_EXECUTION_TIMEOUT_MS",
                "9223372036854775807",
            ),
            ("WYRD_VERIFICATION_AGENT_TOOL_MAX_CALLS", ""),
            ("WYRD_VERIFICATION_AGENT_TOOL_MAX_CALLS", "0"),
            ("WYRD_VERIFICATION_AGENT_TOOL_MAX_CALLS", "-1"),
            ("WYRD_VERIFICATION_AGENT_TOOL_MAX_CALLS", "many"),
            ("WYRD_VERIFICATION_AGENT_TOOL_MAX_CALLS", "4294967296"),
            ("WYRD_VERIFICATION_TOOL_ARGUMENT_MAX_KIB", ""),
            ("WYRD_VERIFICATION_TOOL_ARGUMENT_MAX_KIB", "0"),
            ("WYRD_VERIFICATION_TOOL_ARGUMENT_MAX_KIB", "-64"),
            ("WYRD_VERIFICATION_TOOL_ARGUMENT_MAX_KIB", "64k"),
            (
                "WYRD_VERIFICATION_TOOL_ARGUMENT_MAX_KIB",
                "18446744073709551615",
            ),
        ] {
            temp_env::with_vars([(key, Some(value))], || {
                let error = VerificationConfig::default()
                    .resolve_limits()
                    .expect_err("bad value refuses");
                assert!(error.to_string().contains(key), "{key}: {error}");
            });
        }
        let over = (tokio::sync::Semaphore::MAX_PERMITS + 1).to_string();
        for key in [
            "WYRD_VERIFICATION_DIRECT_EXECUTIONS",
            "WYRD_VERIFICATION_QUEUED_EXECUTIONS",
            "WYRD_VERIFICATION_MODEL_CALLS",
        ] {
            temp_env::with_vars([(key, Some(over.as_str()))], || {
                let error = VerificationConfig::default()
                    .resolve_limits()
                    .expect_err("a count no semaphore holds refuses");
                assert!(error.to_string().contains(key), "{key}: {error}");
            });
        }
        for (vars, named) in [
            (
                [
                    ("WYRD_VERIFICATION_FILE_MAX_MIB", "200"),
                    ("WYRD_VERIFICATION_FILES_MAX_MIB", "100"),
                ],
                "WYRD_VERIFICATION_FILE_MAX_MIB",
            ),
            (
                [
                    ("WYRD_VERIFICATION_WORK_WRITE_MAX_MIB", "300"),
                    ("WYRD_VERIFICATION_SCRATCH_MAX_MIB", "250"),
                ],
                "WYRD_VERIFICATION_WORK_WRITE_MAX_MIB",
            ),
        ] {
            temp_env::with_vars(vars.map(|(key, value)| (key, Some(value))), || {
                let error = VerificationConfig::default()
                    .resolve_limits()
                    .expect_err("inconsistent limits refuse");
                assert!(error.to_string().contains(named), "{named}: {error}");
            });
        }
    }

    /// A zero `forge.per_tenant_active_cap` fails boot validation fail-closed.
    #[test]
    fn forge_zero_per_tenant_active_cap_is_rejected() {
        let mut config = WyrdServerConfig::default();
        config.bifrost.oracle.allow_unapproved_profile = true;
        config.forge.per_tenant_active_cap = Some(0);
        assert!(config.validate().is_err());
    }

    /// Proves the removed independent role environment is rejected.
    #[test]
    fn bifrost_role_env_is_rejected() {
        let _guard = ENV_LOCK.lock().expect("environment test lock");
        temp_env::with_vars([("WYRD_BIFROST_ROLES", Some("oracle"))], || {
            assert!(WyrdServerConfig::default().apply_env_overrides().is_err());
        });
    }

    /// The Bifrost data root defaults locally and follows its one environment override.
    #[test]
    fn bifrost_data_dir_defaults_and_follows_environment() {
        let _guard = ENV_LOCK.lock().expect("environment test lock");
        temp_env::with_vars(
            [
                ("WYRD_BIFROST_DATA_DIR", None::<&str>),
                ("WYRD_SCRIBE_WAL_DIR", None),
            ],
            || {
                let mut config = WyrdServerConfig::default();
                config.apply_env_overrides().expect("no data root override");
                assert_eq!(config.bifrost.data_dir(), Path::new(".wyrd/bifrost"));
            },
        );
        temp_env::with_vars(
            [("WYRD_BIFROST_DATA_DIR", Some("/var/lib/wyrd/bifrost"))],
            || {
                let mut config = WyrdServerConfig::default();
                config.apply_env_overrides().expect("data root override");
                assert_eq!(
                    config.bifrost.data_dir(),
                    Path::new("/var/lib/wyrd/bifrost")
                );
            },
        );
    }

    /// The removed independent Scribe WAL directory is rejected, never aliased.
    #[test]
    fn scribe_wal_dir_env_is_rejected() {
        let _guard = ENV_LOCK.lock().expect("environment test lock");
        temp_env::with_vars([("WYRD_SCRIBE_WAL_DIR", Some("/var/lib/wyrd/wal"))], || {
            let error = WyrdServerConfig::default()
                .apply_env_overrides()
                .expect_err("legacy WAL directory must fail");
            assert!(
                matches!(error, ConfigError::BadEnvVar { ref key, .. } if key == "WYRD_SCRIBE_WAL_DIR")
            );
        });
    }

    /// Proves both query classes default to a 1,000-place queue, a one-hour
    /// queue limit, and a two-hour total deadline; that both limits have
    /// environment overrides; and that zero or unrepresentable limits fail.
    #[test]
    fn oracle_queue_and_deadline_limits_default_override_and_validate() {
        let defaults = OracleRuntimeConfig::default();
        assert_eq!(defaults.admission_waiters, 1_000);
        assert_eq!(defaults.max_queue_wait_ms, 3_600_000);
        assert_eq!(defaults.default_query_deadline_ms, 7_200_000);

        let _guard = ENV_LOCK.lock().expect("environment test lock");
        temp_env::with_vars(
            [
                ("WYRD_BIFROST_ORACLE_MAX_QUEUE_WAIT_MS", Some("1500")),
                (
                    "WYRD_BIFROST_ORACLE_DEFAULT_QUERY_DEADLINE_MS",
                    Some("2500"),
                ),
            ],
            || {
                let mut config = WyrdServerConfig::default();
                config.apply_env_overrides().expect("valid overrides");
                assert_eq!(config.bifrost.oracle.max_queue_wait_ms, 1_500);
                assert_eq!(config.bifrost.oracle.default_query_deadline_ms, 2_500);
            },
        );
        temp_env::with_vars(
            [("WYRD_BIFROST_ORACLE_DEFAULT_QUERY_DEADLINE_MS", Some("-1"))],
            || {
                assert!(matches!(
                    WyrdServerConfig::default().apply_env_overrides(),
                    Err(ConfigError::BadEnvVar { ref key, .. })
                        if key == "WYRD_BIFROST_ORACLE_DEFAULT_QUERY_DEADLINE_MS"
                ));
            },
        );

        for (queue_ms, total_ms) in [
            (0, 7_200_000),
            (3_600_000, 0),
            (u64::from(u32::MAX) + 1, 7_200_000),
            (3_600_000, u64::from(u32::MAX) + 1),
        ] {
            let mut config = WyrdServerConfig::default();
            config.bifrost.oracle.allow_unapproved_profile = true;
            config.bifrost.oracle.max_queue_wait_ms = queue_ms;
            config.bifrost.oracle.default_query_deadline_ms = total_ms;
            assert!(
                config.validate().is_err(),
                "queue {queue_ms} ms and total {total_ms} ms must be refused"
            );
        }
    }

    /// Proves executed query profiles stay reopenable for seven days by
    /// default, that the window has an environment override, and that a zero
    /// window is refused.
    #[test]
    fn query_profile_retention_defaults_overrides_and_validates() {
        let defaults = OracleRuntimeConfig::default();
        assert_eq!(
            defaults.query_profile_retention(),
            Duration::from_hours(7 * 24)
        );

        let _guard = ENV_LOCK.lock().expect("environment test lock");
        temp_env::with_vars(
            [(
                "WYRD_BIFROST_ORACLE_QUERY_PROFILE_RETENTION_DAYS",
                Some("2"),
            )],
            || {
                let mut config = WyrdServerConfig::default();
                config.apply_env_overrides().expect("valid override");
                assert_eq!(
                    config.bifrost.oracle.query_profile_retention(),
                    Duration::from_hours(2 * 24)
                );
            },
        );

        let mut config = WyrdServerConfig::default();
        config.bifrost.oracle.allow_unapproved_profile = true;
        config.bifrost.oracle.query_profile_retention_days = 0;
        assert!(config.validate().is_err(), "a zero retention is refused");
        config.bifrost.oracle.query_profile_retention_days =
            wyrd_spec::vala::expiration::ExpirationHorizon::MAX_DAYS + 1;
        assert!(
            config.validate().is_err(),
            "a retention Forge cannot expire by is refused"
        );
    }

    /// Proves the maximum query deadline defaults to six hours, has an
    /// environment override, and must sit between the default deadline and
    /// Forge's snapshot retention.
    #[test]
    fn max_query_deadline_sits_between_default_deadline_and_retention() {
        let defaults = WyrdServerConfig::default();
        assert_eq!(defaults.bifrost.oracle.max_query_deadline_ms, 21_600_000);
        assert_eq!(
            defaults.forge.snapshot_retention(),
            defaults.bifrost.oracle.max_query_deadline()
        );

        let _guard = ENV_LOCK.lock().expect("environment test lock");
        temp_env::with_vars(
            [("WYRD_BIFROST_ORACLE_MAX_QUERY_DEADLINE_MS", Some("3500"))],
            || {
                let mut config = WyrdServerConfig::default();
                config.apply_env_overrides().expect("valid override");
                assert_eq!(config.bifrost.oracle.max_query_deadline_ms, 3_500);
            },
        );

        for (default_ms, max_ms, retention_secs, valid) in [
            (7_200_000, 21_600_000, None, true),
            (7_200_000, 7_200_000, Some(7_200), true),
            (7_200_001, 7_200_000, Some(21_600), false),
            (7_200_000, 21_600_000, Some(21_599), false),
            (7_200_000, 0, None, false),
        ] {
            let mut config = WyrdServerConfig::default();
            config.bifrost.oracle.allow_unapproved_profile = true;
            config.bifrost.oracle.default_query_deadline_ms = default_ms;
            config.bifrost.oracle.max_query_deadline_ms = max_ms;
            config.forge.snapshot_retention_secs = retention_secs;
            assert_eq!(
                config.validate().is_ok(),
                valid,
                "default {default_ms} ms, max {max_ms} ms, retention {retention_secs:?} s"
            );
        }
    }

    /// Proves Oracle's protocol and allocation bounds fail closed.
    #[test]
    fn oracle_numeric_bounds_are_validated() {
        let mut config = WyrdServerConfig::default();
        config.bifrost.oracle.allow_unapproved_profile = true;
        config.bifrost.oracle.max_workers_per_query = 64;
        assert!(config.validate().is_err());
        config.bifrost.oracle.max_workers_per_query = 2;
        config.bifrost.oracle.admission_waiters = 0;
        assert!(config.validate().is_err());
    }

    /// Builds one complete schema-v2 profile for activation-policy tests.
    fn complete_oracle_calibration(status: &str) -> String {
        use std::fmt::Write as _;
        let mut profile = format!(
            r#"schema_version = 2
status = "{status}"
generated_from = "sha256:report"
source_revision = "0123456789abcdef"

[environment]
hardware = "test-hardware"
os = "test-os"
runtime = "test-runtime"

[workload]
hashes = ["sha256:workload"]
seeds = [42]
data_volumes_bytes = [1048576]
warmup_seconds = 1
measurement_seconds = 10

[matrix]
topology = ["1", "3", "6"]
tenant = ["single", "multi"]
class = ["interactive", "analytical"]
visibility = ["live", "snapshot"]

[slot]
cpu_cores = 1.0
memory_bytes = 2147483648
headroom = 0.75

[class.interactive]
share = 0.8
minimum_slots = 1

[class.analytical]
share = 0.4
minimum_slots = 2
"#
        );
        for path in ORACLE_CALIBRATION_PROPOSALS {
            let _ = writeln!(
                profile,
                "\n[proposal.{path}]\nvalue = {}\nevidence_case_id = \"case-{path}\"",
                // The Analytical per-tenant cap is one Analytical query's slot
                // cost, which is the smallest value the class can grant.
                if *path == "distribution.max_workers_per_query"
                    || *path == "tenant.analytical_slot_limit"
                {
                    2
                } else {
                    1
                }
            );
        }
        for path in ORACLE_CALIBRATION_MEASUREMENTS {
            let _ = writeln!(
                profile,
                "\n[measurements.{path}]\nvalue = 1\nevidence_case_id = \"case-{path}\""
            );
        }
        profile
    }

    /// Proves production accepts only a complete maintainer-approved profile.
    #[test]
    fn oracle_production_calibration_requires_approved_profile() {
        let directory = tempfile::tempdir().expect("calibration temp directory");
        let path = directory.path().join("oracle-calibration.toml");
        std::fs::write(&path, complete_oracle_calibration("candidate"))
            .expect("candidate profile writes");
        let mut config = WyrdServerConfig {
            deployment_profile: DeploymentProfile::Production,
            ..WyrdServerConfig::default()
        };
        config.bifrost.oracle.calibration_profile = path.clone();
        assert!(config.validate().is_err());

        std::fs::write(&path, complete_oracle_calibration("approved"))
            .expect("approved profile writes");
        config
            .validate()
            .expect("approved production calibration validates");
    }

    /// Proves peer mode is explicit, all-or-nothing, and address-validated.
    ///
    /// The default target needs no peer input. A split target without peer
    /// mode, half of the peer inputs, a URI-shaped or portless address, a
    /// loopback gRPC bind on the wildcard peer port, and peer credentials
    /// without an address are each refused before boot. Every split target,
    /// including the Forge maintenance target, needs peer mode.
    #[test]
    fn peer_mode_is_explicit_and_validated() {
        let peer = |address: &str| BifrostPeerConfig {
            address: Some(address.to_owned()),
            tls_dir: Some(PathBuf::from("/etc/wyrd/peer")),
            ..BifrostPeerConfig::default()
        };
        let mut config = WyrdServerConfig::default();
        config
            .validate()
            .expect("the default target needs no peer mode");

        config.role = ServerTarget::BifrostQuery;
        assert!(config.validate().is_err(), "a split target needs peer mode");
        config.bifrost.peer = peer("oracle-0.peers.svc:50052");
        config.validate().expect("a complete split peer validates");
        assert_eq!(
            config.bifrost.peer.advertised_uri().as_deref(),
            Some("https://oracle-0.peers.svc:50052")
        );

        for invalid in [
            "https://oracle-0.peers.svc:50052",
            "oracle-0.peers.svc",
            "oracle-0.peers.svc:50052/path",
            "user@oracle-0.peers.svc:50052",
            "",
        ] {
            config.bifrost.peer = peer(invalid);
            assert!(config.validate().is_err(), "{invalid:?} must be refused");
        }

        config.bifrost.peer = BifrostPeerConfig {
            address: Some("oracle-0.peers.svc:50052".to_owned()),
            ..BifrostPeerConfig::default()
        };
        assert!(
            config.validate().is_err(),
            "an address without TLS is refused"
        );

        config.bifrost.peer = peer("oracle-0.peers.svc:50052");
        config.grpc.bind = SocketAddr::from(([127, 0, 0, 1], 50052));
        assert!(
            matches!(config.validate(), Err(ConfigError::BindCollision { .. })),
            "a loopback gRPC bind on the wildcard peer port collides"
        );
        config.grpc.bind = WyrdServerConfig::default().grpc.bind;

        for role in [
            ServerTarget::Direct,
            ServerTarget::Worker,
            ServerTarget::BifrostIngest,
            ServerTarget::BifrostMaintenance,
        ] {
            config.role = role;
            config.bifrost.peer = BifrostPeerConfig::default();
            assert!(config.validate().is_err(), "{role:?} needs peer mode");
            config.bifrost.peer = BifrostPeerConfig {
                tls_dir: Some(PathBuf::from("/etc/wyrd/peer")),
                ..BifrostPeerConfig::default()
            };
            assert!(
                config.validate().is_err(),
                "{role:?} needs an address with its credentials"
            );
            config.bifrost.peer = peer("pod-0.peers.svc:50052");
            config.validate().expect("a complete split peer validates");
        }
    }

    /// Proves the canonical peer environment names land on the validated fields.
    #[test]
    fn peer_environment_names_land_on_validated_fields() {
        assert_eq!(
            WyrdServerConfig::default().bifrost.peer.bind,
            std::net::SocketAddr::from(([0, 0, 0, 0], 50052)),
            "the canonical deployed peer port is 50052"
        );

        let _guard = ENV_LOCK.lock().expect("environment test lock");
        temp_env::with_vars(
            [
                ("WYRD_BIFROST_PEER_BIND_ADDR", Some("127.0.0.1:50152")),
                ("WYRD_PEER_ADDRESS", Some("oracle-0.peers.svc:50052")),
                ("WYRD_PEER_TLS_DIR", Some("/etc/wyrd/peer")),
            ],
            || {
                let mut config = WyrdServerConfig::default();
                config.apply_env_overrides().expect("peer overrides apply");
                let peer = &config.bifrost.peer;
                assert_eq!(
                    peer.bind,
                    "127.0.0.1:50152"
                        .parse::<std::net::SocketAddr>()
                        .expect("literal bind address parses")
                );
                assert_eq!(peer.address.as_deref(), Some("oracle-0.peers.svc:50052"));
                assert_eq!(peer.tls_dir.as_deref(), Some(Path::new("/etc/wyrd/peer")));
                assert!(peer.is_enabled());
            },
        );
    }

    /// Proves status alone cannot activate Oracle without benchmark evidence.
    #[test]
    fn oracle_calibration_rejects_minimal_approved_profile() {
        let directory = tempfile::tempdir().expect("calibration temp directory");
        let path = directory.path().join("oracle-calibration.toml");
        std::fs::write(&path, "schema_version = 2\nstatus = \"approved\"\n")
            .expect("minimal profile writes");
        let mut config = WyrdServerConfig {
            deployment_profile: DeploymentProfile::Production,
            ..WyrdServerConfig::default()
        };
        config.bifrost.oracle.calibration_profile = path;
        assert!(config.validate().is_err());
    }

    /// Proves every proposal must retain the benchmark case that supports it.
    #[test]
    fn oracle_calibration_rejects_empty_evidence_case() {
        let directory = tempfile::tempdir().expect("calibration temp directory");
        let path = directory.path().join("oracle-calibration.toml");
        let profile = complete_oracle_calibration("approved").replace(
            "evidence_case_id = \"case-slot.cpu_cores_per_slot\"",
            "evidence_case_id = \"\"",
        );
        std::fs::write(&path, profile).expect("invalid profile writes");
        let mut config = WyrdServerConfig {
            deployment_profile: DeploymentProfile::Production,
            ..WyrdServerConfig::default()
        };
        config.bifrost.oracle.calibration_profile = path;
        assert!(config.validate().is_err());
    }

    #[test]
    fn scribe_runtime_defaults_match_configured_ingest_contract() {
        let cfg = ScribeRuntimeConfig::default();
        assert_eq!(
            cfg.worker_overrides(),
            ScribeWorkerOverrides::default(),
            "omitted worker counts derive from the resource plan"
        );
        assert_eq!(
            cfg.ingest_request_bytes,
            vala_bifrost_redux::gate::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES
        );
        assert_eq!(cfg.shard_count, 1);
        assert_eq!(cfg.max_file_size_on_disk, None);
        assert_eq!(cfg.max_file_size_in_memory, None);
        assert_eq!(cfg.max_file_retention_time, 600);
        assert_eq!(cfg.seal_key_early_seal_bytes, None);
        assert_eq!(cfg.seal_key_max_age_secs, None);
        assert_eq!(
            cfg.ingest_limits(),
            vala_bifrost_redux::gate::limits::IngestLimits::default()
        );
        cfg.validate().expect("resolved defaults must validate");
    }

    /// The Scribe shard and file settings derive the geometry at boot.
    ///
    /// # Panics
    ///
    /// Panics when a setting does not reach its geometry field, when an unset
    /// memtable budget is not half the Bifrost cap with a 2 GiB floor, when
    /// the retained WAL cap is not one memtable budget unless set explicitly or
    /// moves with the shard count, when a segment is not a sixteenth of the cap,
    /// when the cap moves the memtable budget or the staging target, when the
    /// staging target is not the smaller of 512 MiB and Forge's target, when a
    /// budget below four hot targets is accepted, or when a per-`SealKey`
    /// control is allowed to fire after the key's own target.
    #[test]
    fn scribe_geometry_is_derived_from_independent_configured_fields() {
        const MIB: u64 = 1024 * 1024;
        let mut config = ScribeRuntimeConfig::default();
        // The smallest pod (3 GiB cap) keeps the 2 GiB floor.
        let geometry = config
            .scribe_geometry(1024 * MIB, 3072 * MIB)
            .expect("the defaults form a coherent geometry");
        assert_eq!(geometry.shard_count(), 1);
        assert_eq!(geometry.memtable_budget_bytes(), 2048 * MIB);
        assert_eq!(geometry.wal_segment_bytes(), 128 * MIB);
        assert_eq!(geometry.generation_max_age(), Duration::from_mins(10));
        assert_eq!(geometry.staging_target_file_size_bytes(), 512 * MIB);
        assert_eq!(geometry.wal_retained_bytes(), 2048 * MIB);

        // A larger cap resolves the budget, and with it the WAL cap, to half
        // the cap.
        let large = config
            .scribe_geometry(1024 * MIB, 90 * 1024 * MIB)
            .expect("a half-cap budget is coherent");
        assert_eq!(large.memtable_budget_bytes(), 45 * 1024 * MIB);
        assert_eq!(large.wal_retained_bytes(), 45 * 1024 * MIB);

        // An explicit on-disk cap replaces the derived one and sizes the
        // segments; the memtable budget and hot object target stay put.
        config.max_file_size_on_disk = Some(64);
        let capped = config
            .scribe_geometry(1024 * MIB, 3072 * MIB)
            .expect("a small WAL cap is coherent");
        assert_eq!(capped.wal_retained_bytes(), 64 * MIB);
        assert_eq!(capped.wal_segment_bytes(), 4 * MIB);
        assert_eq!(capped.memtable_budget_bytes(), 2048 * MIB);
        assert_eq!(capped.staging_target_file_size_bytes(), 512 * MIB);
        config.max_file_size_on_disk = None;

        // Staging assembles to the smaller of 512 MiB and Forge's target.
        assert_eq!(
            config
                .scribe_geometry(256 * MIB, 3072 * MIB)
                .expect("a smaller Forge target is coherent")
                .staging_target_file_size_bytes(),
            256 * MIB
        );

        // Each setting moves only its own geometry field; the derived cap and
        // its segments follow the memtable budget, not the shard count.
        config.shard_count = 4;
        config.max_file_size_in_memory = Some(4096);
        let widened = config
            .scribe_geometry(1024 * MIB, 3072 * MIB)
            .expect("a larger memtable budget is still coherent");
        assert_eq!(widened.shard_count(), 4);
        assert_eq!(widened.memtable_budget_bytes(), 4096 * MIB);
        assert_eq!(widened.wal_retained_bytes(), 4096 * MIB);
        assert_eq!(widened.wal_segment_bytes(), 256 * MIB);
        assert_eq!(widened.staging_target_file_size_bytes(), 512 * MIB);

        // Startup refuses a budget below four hot targets.
        // The floor follows the resolved target: a smaller Forge target admits
        // a smaller budget.
        config.max_file_size_in_memory = Some(2047);
        let error = config
            .scribe_geometry(1024 * MIB, 3072 * MIB)
            .expect_err("a budget below four hot targets must be refused");
        assert!(
            error.to_string().contains("memtable_budget_bytes"),
            "{error}"
        );
        config.max_file_size_in_memory = Some(1024);
        config
            .scribe_geometry(256 * MIB, 3072 * MIB)
            .expect("four 256 MiB hot targets fit a 1 GiB budget");
        config.max_file_size_in_memory = None;

        // A per-key control may only seal earlier than the key's own target.
        config.seal_key_early_seal_bytes = Some(513 * 1024 * 1024);
        let error = config
            .scribe_geometry(1024 * MIB, 3072 * MIB)
            .expect_err("an early seal above the hot target must be refused");
        assert!(
            error.to_string().contains("seal_key_early_seal_bytes"),
            "{error}"
        );
    }

    /// Omitted Scribe worker counts derive from the plan's capped effective
    /// CPU while explicit ones, even one equal to the derived default, keep
    /// their value, and invalid explicit counts keep their errors.
    ///
    /// # Panics
    ///
    /// Panics when an omitted count ignores the CPU cap, an explicit count is
    /// replaced, or an invalid count is accepted.
    #[test]
    fn scribe_worker_resolution_preserves_explicit_settings() {
        use vala_bifrost_redux::resources::{
            BifrostRole, BifrostRuntimeResources, ResourceSource, SystemResourceSnapshot,
        };
        const GIB: usize = 1024 * 1024 * 1024;
        let _guard = ENV_LOCK.lock().expect("environment test lock");
        let resolve = |toml: &str| {
            let config = from_toml_str_with_dev_oracle_opt_in(toml).expect("config parses");
            config.bifrost.scribe.validate().expect("valid workers");
            BifrostRuntimeResources::from_snapshot(
                SystemResourceSnapshot {
                    memory_limit_bytes: 8 * GIB,
                    effective_cpu: 32,
                    scratch_capacity_bytes: 64 * GIB as u64,
                    scratch_available_bytes: 64 * GIB as u64,
                    memory_source: ResourceSource::Injected,
                    cpu_source: ResourceSource::Injected,
                },
                config.bifrost.resource_policy(
                    [BifrostRole::Scribe].into_iter().collect(),
                    None,
                    None,
                ),
            )
            .expect("plan resolves")
            .plan()
        };
        let workers =
            |coordination_threads, ingress_cpu_threads, persistence_cpu_threads| ScribeWorkers {
                coordination_threads,
                ingress_cpu_threads,
                persistence_cpu_threads,
            };
        let cap = "[bifrost.resources]\neffective_cpu = 8\n";
        // C = 8: coordination max(8, 2), budget 6, ingress 2, persistence 4.
        let omitted = resolve(cap);
        assert_eq!(omitted.effective_cpu, 8);
        assert_eq!(omitted.scribe_workers, workers(8, 2, 4));
        // Uncapped, the same omission follows the observed 32 CPUs.
        assert_eq!(resolve("").scribe_workers, workers(32, 10, 20));
        // Explicit ingress leaves the persistence default's formula alone.
        let partial = resolve(&format!("{cap}[bifrost.scribe]\ningress_cpu_threads = 5\n"));
        assert_eq!(partial.scribe_workers, workers(8, 5, 4));
        // Explicit values equal to the derived defaults are still explicit and
        // survive a different CPU.
        let explicit = "[bifrost.scribe]\ncoordination_threads = 8\ningress_cpu_threads = 2\n\
                        persistence_cpu_threads = 4\n";
        assert_eq!(resolve(explicit).scribe_workers, workers(8, 2, 4));
        let config =
            from_toml_str_with_dev_oracle_opt_in("[bifrost.scribe]\npersistence_cpu_threads = 0\n")
                .expect("a zero count parses");
        let error = config
            .bifrost
            .scribe
            .validate()
            .expect_err("a zero explicit count is refused");
        assert!(error.contains("persistence_cpu_threads"), "{error}");
    }

    /// Boot runs one WAL IO worker per shard when the configured count is lower.
    #[test]
    fn wal_io_workers_cover_every_shard() {
        let mut config = ScribeRuntimeConfig {
            wal_io_threads: 4,
            shard_count: 16,
            ..ScribeRuntimeConfig::default()
        };
        assert_eq!(config.wal_io_workers(), 16);
        config.shard_count = 1;
        assert_eq!(config.wal_io_workers(), 4);
    }

    /// Rejects every independently configurable Scribe bound before boot.
    ///
    /// # Panics
    ///
    /// Panics when validation accepts an invalid value or fails to identify its
    /// owning configuration field.
    #[test]
    fn scribe_runtime_rejects_every_invalid_configured_bound() {
        macro_rules! assert_rejected {
            ($field:ident, $value:expr) => {{
                let mut config = ScribeRuntimeConfig::default();
                config.$field = $value;
                let error = config
                    .validate()
                    .expect_err(concat!(stringify!($field), " must be rejected"));
                assert!(error.contains(stringify!($field)), "{error}");
            }};
        }
        assert_rejected!(coordination_threads, Some(0));
        assert_rejected!(ingress_cpu_threads, Some(0));
        assert_rejected!(persistence_cpu_threads, Some(0));
        assert_rejected!(wal_io_threads, 0);
        assert_rejected!(shard_count, 0);
        assert_rejected!(max_file_size_on_disk, Some(0));
        assert_rejected!(max_file_size_in_memory, Some(0));
        assert_rejected!(max_file_retention_time, 0);
        assert_rejected!(max_file_size_on_disk, Some(u64::MAX));
        assert_rejected!(max_file_size_in_memory, Some(u64::MAX));
        assert_rejected!(ingest_request_bytes, 0);
        assert_rejected!(ingest_time_partitions, 0);
        assert_rejected!(ingest_wal_workspace_bytes, 0);
        assert_rejected!(ingest_time_partitions, default_ingest_time_partitions() + 1);
        assert_rejected!(
            ingest_wal_workspace_bytes,
            default_ingest_wal_workspace_bytes() + 1
        );
        assert_rejected!(ingest_request_bytes, usize::MAX);
        #[cfg(target_pointer_width = "64")]
        assert_rejected!(ingest_request_bytes, u32::MAX as usize + 1);
    }

    /// Refuses an outbox too small to finish boot and names the minimum, and
    /// accepts the minimum itself.
    ///
    /// # Panics
    ///
    /// Panics when validation accepts one slot below the minimum, omits the
    /// minimum from its message, or refuses the minimum.
    #[test]
    fn scribe_runtime_refuses_an_outbox_too_small_to_boot() {
        let minimum = ScribeRuntimeConfig::MIN_OUTBOX_CAPACITY;
        let too_small = ScribeRuntimeConfig {
            outbox_capacity: minimum - 1,
            ..ScribeRuntimeConfig::default()
        };
        let error = too_small
            .validate()
            .expect_err("an outbox below the boot minimum is refused");
        assert!(
            error.contains(&format!("outbox_capacity must be at least {minimum}")),
            "{error}"
        );
        ScribeRuntimeConfig {
            outbox_capacity: minimum,
            ..ScribeRuntimeConfig::default()
        }
        .validate()
        .expect("the boot minimum validates");
    }

    /// Proves the request value is a default rather than a hard cap, and that
    /// it is frozen exactly — with no framing allowance — as the one wire
    /// ceiling from which the 4x expanded ceiling derives.
    ///
    /// # Panics
    ///
    /// Panics when a supported value fails validation or is not propagated
    /// exactly.
    #[test]
    fn scribe_runtime_propagates_supported_request_above_default() {
        let request_bytes = default_ingest_request_bytes() + 1024 * 1024;
        let config = ScribeRuntimeConfig {
            ingest_request_bytes: request_bytes,
            ..ScribeRuntimeConfig::default()
        };
        config
            .validate()
            .expect("supported request above the default must validate");

        let limits = config.ingest_limits();
        assert_eq!(limits.max_frame_bytes, request_bytes);
        assert_eq!(limits.otlp.request_bytes, request_bytes);
        assert_eq!(limits.expanded_bytes(), 4 * request_bytes);
        assert_eq!(
            ScribeRuntimeConfig::default()
                .ingest_limits()
                .expanded_bytes(),
            64 * 1024 * 1024
        );
    }

    /// Proves one lower operator limit is frozen into the shared Gate/Scribe snapshot.
    /// Proves configured lower ingest bounds remain identical across Gate and Scribe.
    #[test]
    fn scribe_runtime_freezes_lower_ingest_limits() {
        let config = ScribeRuntimeConfig {
            ingest_request_bytes: 1024,
            ingest_time_partitions: 2,
            ingest_wal_workspace_bytes: 256,
            ..ScribeRuntimeConfig::default()
        };
        config.validate().expect("lower V1 limits validate");

        let frozen = config.ingest_limits();
        assert_eq!(frozen.max_frame_bytes, 1024);
        assert_eq!(frozen.expanded_bytes(), 4096);
        assert_eq!(
            frozen.otlp.value_depth,
            vala_bifrost_redux::gate::limits::BIFROST_OTLP_VALUE_DEPTH_LIMIT
        );
        assert_eq!(frozen.otlp.time_partitions, 2);
        assert_eq!(frozen.wal_workspace_bytes, 256);
    }

    // ── 2. TOML with unknown legacy field fails with ParseToml ────────────────

    #[test]
    fn unknown_toml_field_fails_parse_toml() {
        let toml = r"
            port = 9090
        ";
        let err = from_toml_str_with_dev_oracle_opt_in(toml).expect_err("unknown field must fail");
        assert!(
            matches!(err, ConfigError::ParseToml { .. }),
            "expected ParseToml, got {err:?}"
        );
    }

    /// Trusted ingress comes from the environment as IPs or CIDRs and needs
    /// exactly one client-address header; anything else fails validation.
    ///
    /// # Panics
    /// Panics when a valid ingress is refused or an invalid one accepted.
    #[test]
    fn trusted_ingress_needs_a_header_and_valid_entries() {
        let _guard = ENV_LOCK.lock().unwrap();
        temp_env::with_vars(
            [
                ("WYRD_TRUSTED_INGRESS", Some("10.0.0.0/8, 192.0.2.1")),
                ("WYRD_CLIENT_ADDRESS_HEADER", Some("CF-Connecting-IP")),
            ],
            || {
                let mut cfg = WyrdServerConfig::default();
                cfg.apply_env_overrides().expect("apply succeeds");
                assert_eq!(cfg.http.trusted_ingress, ["10.0.0.0/8", "192.0.2.1"]);
                cfg.http.trusted_ingress().expect("valid ingress resolves");
            },
        );
        let mut http = HttpConfig {
            trusted_ingress: vec!["10.0.0.0/8".to_owned()],
            ..HttpConfig::default()
        };
        assert!(http.trusted_ingress().is_err(), "ingress without a header");
        http.client_address_header = Some("CF-Connecting-IP".to_owned());
        http.trusted_ingress = vec!["not-a-network".to_owned()];
        assert!(http.trusted_ingress().is_err(), "an invalid entry");
        http.trusted_ingress.clear();
        assert!(http.trusted_ingress().is_err(), "a header without ingress");
    }

    /// `WYRD_PUBLIC_URL` must be a bare http or https origin; it defaults to
    /// local development and never changes a bind address.
    ///
    /// # Panics
    /// Panics when an invalid origin is accepted or a valid one refused.
    #[test]
    fn public_url_is_a_validated_origin_only() {
        let _guard = ENV_LOCK.lock().unwrap();
        temp_env::with_vars(
            [
                ("WYRD_PUBLIC_URL", Some("https://Console.Example.test:8443")),
                ("WYRD_SERVER_TLS_DIR", Some("/etc/wyrd/tls")),
            ],
            || {
                let mut cfg = WyrdServerConfig::default();
                let bind = cfg.http.bind;
                cfg.apply_env_overrides().expect("apply succeeds");
                let origin = cfg.http.public_origin().expect("valid origin");
                assert_eq!(
                    origin.origin().ascii_serialization(),
                    "https://console.example.test:8443"
                );
                assert_eq!(cfg.http.bind, bind, "the origin never moves the bind");
                assert_eq!(
                    cfg.http.tls_dir.as_deref(),
                    Some(Path::new("/etc/wyrd/tls"))
                );
            },
        );
        assert_eq!(
            HttpConfig::default()
                .public_origin()
                .expect("default")
                .as_str(),
            "http://localhost:8080/"
        );
        for refused in [
            "console.example.test",
            "ftp://console.example.test",
            "https://user@console.example.test",
            "https://console.example.test/console",
            "https://console.example.test/?next=1",
            "https://console.example.test/#top",
        ] {
            let http = HttpConfig {
                public_url: Some(refused.to_owned()),
                ..HttpConfig::default()
            };
            assert!(http.public_origin().is_err(), "{refused}");
        }
    }

    /// Only local development may serve plaintext beyond loopback; a
    /// deployed server needs native TLS or loopback binds behind its sole
    /// same-host proxy, and validation fails closed at startup.
    ///
    /// # Panics
    /// Panics when an off-host plaintext deployment is accepted or a
    /// protected one refused.
    #[test]
    fn deployed_plaintext_binds_loopback_only() {
        let any: SocketAddr = "0.0.0.0:8080".parse().unwrap();
        let loopback: SocketAddr = "127.0.0.1:8081".parse().unwrap();
        let http = |public_url: Option<&str>, bind, tls_dir: Option<&str>| HttpConfig {
            public_url: public_url.map(str::to_owned),
            bind,
            tls_dir: tls_dir.map(PathBuf::from),
            ..HttpConfig::default()
        };
        let deployed = Some("https://console.example.test");
        for (case, config, grpc, production, allowed) in [
            ("local development", http(None, any, None), any, false, true),
            (
                "deployed origin",
                http(deployed, any, None),
                loopback,
                false,
                false,
            ),
            (
                "deployed gRPC",
                http(deployed, loopback, None),
                any,
                false,
                false,
            ),
            (
                "production profile",
                http(None, any, None),
                loopback,
                true,
                false,
            ),
            (
                "behind a same-host proxy",
                http(deployed, loopback, None),
                loopback,
                true,
                true,
            ),
            (
                "native TLS",
                http(deployed, any, Some("/etc/wyrd/tls")),
                any,
                true,
                true,
            ),
            (
                "an empty TLS directory",
                http(deployed, any, Some("")),
                any,
                true,
                false,
            ),
            (
                "an invalid origin",
                http(Some("wyrd"), loopback, None),
                loopback,
                false,
                false,
            ),
        ] {
            let result = config.require_protected_uplink(grpc, production);
            assert_eq!(result.is_ok(), allowed, "{case}: {result:?}");
        }
        let cfg = WyrdServerConfig {
            http: http(deployed, any, None),
            ..WyrdServerConfig::default()
        };
        let refused = cfg
            .validate()
            .expect_err("an off-host plaintext bind fails startup");
        assert!(
            refused
                .to_string()
                .contains("would serve plaintext beyond this host"),
            "{refused}"
        );
    }

    // ── 3. WYRD_SERVER_BIND overrides HTTP bind ───────────────────────────────

    #[test]
    fn env_server_bind_overrides_http() {
        let _guard = ENV_LOCK.lock().unwrap();
        temp_env::with_vars([("WYRD_SERVER_BIND", Some("127.0.0.1:9999"))], || {
            let mut cfg = WyrdServerConfig::default();
            cfg.apply_env_overrides().expect("apply succeeds");
            assert_eq!(
                cfg.http.bind,
                "127.0.0.1:9999".parse::<SocketAddr>().unwrap()
            );
        });
    }

    /// An unconfigured HTTP listener stays on loopback, and a wildcard gRPC
    /// bind on the same port overlaps it and is refused before startup.
    ///
    /// # Panics
    ///
    /// Panics when the default is not `127.0.0.1:8080` or the overlap passes
    /// validation.
    #[test]
    fn http_bind_defaults_to_loopback_and_wildcard_overlap_collides() {
        let _guard = ENV_LOCK.lock().unwrap();
        temp_env::with_vars([("WYRD_GRPC_BIND", Some("0.0.0.0:8080"))], || {
            let mut cfg = WyrdServerConfig::default();
            assert_eq!(
                cfg.http.bind,
                "127.0.0.1:8080".parse::<SocketAddr>().unwrap()
            );
            cfg.bifrost.oracle.allow_unapproved_profile = true;
            cfg.apply_env_overrides().expect("apply succeeds");
            let err = cfg.validate().expect_err("wildcard overlap must fail");
            assert!(
                matches!(err, ConfigError::BindCollision { .. }),
                "expected BindCollision, got {err:?}"
            );
        });
    }

    // ── 4. Same-port collision triggers BindCollision ─────────────────────────

    #[test]
    fn same_port_triggers_bind_collision() {
        let _guard = ENV_LOCK.lock().unwrap();
        temp_env::with_vars(
            [
                ("WYRD_SERVER_BIND", Some("127.0.0.1:8080")),
                ("WYRD_GRPC_BIND", Some("127.0.0.1:8080")),
            ],
            || {
                let mut cfg = WyrdServerConfig::default();
                cfg.bifrost.oracle.allow_unapproved_profile = true;
                cfg.apply_env_overrides().expect("apply succeeds");
                let err = cfg.validate().expect_err("collision must fail");
                assert!(
                    matches!(err, ConfigError::BindCollision { .. }),
                    "expected BindCollision, got {err:?}"
                );
            },
        );
    }

    // ── 5. Production profile + reflection enabled → Invalid ─────────────────

    #[test]
    fn production_reflection_invalid() {
        let toml = r#"
            deployment_profile = "production"
            [grpc]
            bind = "127.0.0.1:50051"
            reflection_enabled = true
        "#;
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        let err = cfg.validate().expect_err("must fail");
        assert!(
            matches!(err, ConfigError::Invalid { .. }),
            "expected Invalid, got {err:?}"
        );
    }

    // ── 6. Delegation carries no preview setting ─────────────────────────────

    /// Proves standard token exchange is not a preview surface.
    ///
    /// The `[auth]` section denies unknown fields, so the retired
    /// `allow_preview` key is refused at parse time rather than silently
    /// honoured. That a production-valid serving target then performs the
    /// exchange is proven end to end by
    /// `pg_router_smoke::production_valid_target_serves_token_exchange_without_preview`.
    ///
    /// # Panics
    ///
    /// Panics when the retired key parses.
    #[test]
    fn production_auth_carries_no_preview_setting() {
        let retired = r#"
            deployment_profile = "production"
            [auth]
            allow_preview = true
        "#;
        from_toml_str_with_dev_oracle_opt_in(retired)
            .expect_err("the retired allow_preview key must not parse");
    }

    // ── 7. shutdown.drain_ms over 60k cap → Invalid ───────────────────────────

    #[test]
    fn shutdown_drain_ms_over_cap_invalid() {
        let toml = r"
            [shutdown]
            drain_ms = 999999
        ";
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        let err = cfg.validate().expect_err("must fail");
        assert!(
            matches!(err, ConfigError::Invalid { .. }),
            "expected Invalid, got {err:?}"
        );
    }

    // ── 8. Empty env var → EmptyEnvVar ────────────────────────────────────────

    #[test]
    fn empty_env_var_produces_error() {
        let _guard = ENV_LOCK.lock().unwrap();
        temp_env::with_vars([("WYRD_SERVER_BIND", Some(""))], || {
            let err = env_opt("WYRD_SERVER_BIND").expect_err("empty var must error");
            assert!(
                matches!(err, ConfigError::EmptyEnvVar { ref key } if key == "WYRD_SERVER_BIND"),
                "expected EmptyEnvVar, got {err:?}"
            );
        });
    }

    // ── 9. tick_ms too low → Invalid ─────────────────────────────────────────

    #[test]
    fn tick_ms_too_low_invalid() {
        let toml = r"
            [readiness]
            tick_ms = 10
        ";
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        let err = cfg.validate().expect_err("must fail");
        assert!(
            matches!(err, ConfigError::Invalid { .. }),
            "expected Invalid, got {err:?}"
        );
    }

    // ── 10. Bad APP_ENV value → BadEnvVar ────────────────────────────────────

    #[test]
    fn bad_app_env_value() {
        let _guard = ENV_LOCK.lock().unwrap();
        temp_env::with_vars([("APP_ENV", Some("qa"))], || {
            let mut cfg = WyrdServerConfig::default();
            let err = cfg
                .apply_env_overrides()
                .expect_err("bad profile must error");
            assert!(
                matches!(err, ConfigError::BadEnvVar { ref key, .. } if key == "APP_ENV"),
                "expected BadEnvVar, got {err:?}"
            );
        });
    }

    #[test]
    fn app_env_staging_selects_hardened_production_profile() {
        let _guard = ENV_LOCK.lock().unwrap();
        temp_env::with_vars([("APP_ENV", Some("staging"))], || {
            let mut cfg = WyrdServerConfig::default();
            cfg.apply_env_overrides()
                .expect("staging is a valid APP_ENV");
            assert!(
                cfg.deployment_profile.is_production(),
                "staging must map to the hardened production profile"
            );
        });
    }

    // ── 13. OTLP endpoint with userinfo → Invalid ────────────────────────────

    #[test]
    fn otlp_endpoint_userinfo_invalid() {
        let err = validate_otlp_endpoint("http://user:pass@collector.example.com:4317")
            .expect_err("userinfo must fail");
        assert!(
            err.contains("userinfo"),
            "message should mention userinfo: {err}"
        );
    }

    // ── 14. OTLP endpoint with query string → Invalid ────────────────────────

    #[test]
    fn otlp_endpoint_query_invalid() {
        let err = validate_otlp_endpoint("http://collector.example.com:4317?foo=bar")
            .expect_err("query must fail");
        assert!(err.contains("query"), "message should mention query: {err}");
    }

    // ── 15. Valid OTLP endpoint path → OK ────────────────────────────────────

    #[test]
    fn valid_otlp_endpoint_with_path() {
        validate_otlp_endpoint("http://collector.example.com:4317/v1/traces")
            .expect("endpoint with path must be valid");
        validate_otlp_endpoint("grpc://localhost:4317").expect("grpc endpoint must be valid");
        validate_otlp_endpoint("https://otel.example.com").expect("https endpoint must be valid");
    }

    // ── 16. Absent trusted_issuers defaults to empty ──────────────────────────

    #[test]
    fn trusted_issuers_absent_defaults_to_empty() {
        let cfg = WyrdServerConfig::default();
        assert!(cfg.trusted_issuers.is_empty());
    }

    // ── 17. Absent workload_bindings defaults to empty ────────────────────────

    #[test]
    fn workload_bindings_absent_defaults_to_empty() {
        let cfg = WyrdServerConfig::default();
        assert!(cfg.workload_bindings.is_empty());
    }

    // ── 18. Populated [[trusted_issuers]] round-trips through TOML ───────────

    #[test]
    fn trusted_issuer_toml_round_trip() {
        let toml = r#"
            [[trusted_issuers]]
            issuer = "https://idp.example.com/realms/acme"
            client_id = "wyrd-client"
            expected_audience = "wyrd-client"
            client_auth = { secret_post = "my-secret" }
            principal_kind = "human"
            claim_mapping = { subject = "sub", email = "email", groups = "realm_access.roles" }
        "#;
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        assert_eq!(cfg.trusted_issuers.len(), 1);
        let entry = &cfg.trusted_issuers[0];
        assert_eq!(entry.issuer, "https://idp.example.com/realms/acme");
        assert_eq!(entry.client_id, "wyrd-client");
        assert_eq!(entry.expected_audience, "wyrd-client");
        assert_eq!(entry.claim_mapping.subject, "sub");
        assert_eq!(entry.claim_mapping.email.as_deref(), Some("email"));
        assert_eq!(
            entry.claim_mapping.groups.as_deref(),
            Some("realm_access.roles")
        );
    }

    // ── 19. Populated [[workload_bindings]] round-trips through TOML ─────────

    /// A populated `[[workload_bindings]]` entry parses with every field intact.
    ///
    /// # Panics
    /// Panics when the TOML fails to parse or any parsed binding field differs
    /// from the input.
    #[test]
    fn workload_binding_toml_round_trip() {
        let toml = r#"
            [[workload_bindings]]
            issuer = "https://idp.example.com"
            subject = "system:serviceaccount:default/my-sa"
            audience = "my-audience"
            principal_id = "01890f28-7c4a-7000-98e7-4f4a3c2d1b02"
            workload_uid = "01890f28-7c4a-7000-98e7-4f4a3c2d1b03"
        "#;
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        assert_eq!(cfg.workload_bindings.len(), 1);
        let binding = &cfg.workload_bindings[0];
        assert_eq!(binding.issuer, "https://idp.example.com");
        assert_eq!(binding.subject, "system:serviceaccount:default/my-sa");
        assert_eq!(binding.audience.as_deref(), Some("my-audience"));
        assert_eq!(
            binding.principal_id.to_string(),
            "01890f28-7c4a-7000-98e7-4f4a3c2d1b02"
        );
        assert_eq!(
            binding
                .workload_uid
                .as_ref()
                .map(wyrd_spec::ids::CardUid::as_str),
            Some("01890f28-7c4a-7000-98e7-4f4a3c2d1b03")
        );
    }

    // ── 20. Unknown field in issuer entry rejected ────────────────────────────

    #[test]
    fn issuer_entry_unknown_field_rejected() {
        let toml = r#"
            [[trusted_issuers]]
            issuer = "https://idp.example.com"
            client_id = "wyrd"
            expected_audience = "wyrd"
            client_auth = "public"
            unknown_field = "oops"
        "#;
        let err = from_toml_str_with_dev_oracle_opt_in(toml).expect_err("unknown field must fail");
        assert!(
            matches!(err, ConfigError::ParseToml { .. }),
            "expected ParseToml, got {err:?}"
        );
    }

    // ── 21. Unknown field in binding entry rejected ───────────────────────────

    /// An unknown key in a `[[workload_bindings]]` entry fails TOML parsing.
    ///
    /// # Panics
    /// Panics when the TOML parses or fails with an error other than
    /// `ConfigError::ParseToml`.
    #[test]
    fn workload_binding_entry_unknown_field_rejected() {
        let toml = r#"
            [[workload_bindings]]
            issuer = "https://idp.example.com"
            subject = "system:serviceaccount:ns/sa"
            principal_id = "01890f28-7c4a-7000-98e7-4f4a3c2d1b02"
            extra_field = "bad"
        "#;
        let err = from_toml_str_with_dev_oracle_opt_in(toml).expect_err("unknown field must fail");
        assert!(
            matches!(err, ConfigError::ParseToml { .. }),
            "expected ParseToml, got {err:?}"
        );
    }

    // ── 22. ClientAuthEntry variants all parse correctly ─────────────────────

    #[test]
    fn client_auth_variants_parse() {
        let cases = [
            (r#"client_auth = "public""#, "public"),
            (r#"client_auth = "private_key_jwt""#, "private_key_jwt"),
            (r#"client_auth = { secret_post = "s" }"#, "secret_post"),
            (r#"client_auth = { secret_basic = "s" }"#, "secret_basic"),
        ];
        for (auth_str, label) in cases {
            let toml = format!(
                r#"
                    [[trusted_issuers]]
                    issuer = "https://idp.example.com"
                    client_id = "wyrd"
                    expected_audience = "wyrd"
                    {auth_str}
                "#
            );
            let cfg = from_toml_str_with_dev_oracle_opt_in(&toml)
                .unwrap_or_else(|e| panic!("{label} variant must parse: {e:?}"));
            assert_eq!(cfg.trusted_issuers.len(), 1, "{label}");
        }
    }

    // ── 23. IssuerTokenPolicy variants parse correctly ───────────────────────

    #[test]
    fn principal_kind_variants_parse() {
        for kind in ["human", "workload"] {
            let toml = format!(
                r#"
                    [[trusted_issuers]]
                    issuer = "https://idp.example.com"
                    client_id = "wyrd"
                    expected_audience = "wyrd"
                    client_auth = "public"
                    principal_kind = "{kind}"
                "#
            );
            let cfg = from_toml_str_with_dev_oracle_opt_in(&toml)
                .unwrap_or_else(|e| panic!("principal_kind = {kind:?} must parse: {e:?}"));
            assert_eq!(cfg.trusted_issuers.len(), 1);
        }
    }

    // ── 24. Empty issuer URL → Invalid ───────────────────────────────────────

    #[test]
    fn issuer_entry_empty_issuer_invalid() {
        let toml = r#"
            [[trusted_issuers]]
            issuer = ""
            client_id = "wyrd"
            expected_audience = "wyrd"
            client_auth = "public"
        "#;
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        let err = cfg.validate().expect_err("empty issuer must fail");
        assert!(
            matches!(err, ConfigError::Invalid { ref message } if message.contains("issuer")),
            "expected Invalid(issuer), got {err:?}"
        );
    }

    // ── 25. Empty client_id → Invalid ────────────────────────────────────────

    #[test]
    fn issuer_entry_empty_client_id_invalid() {
        let toml = r#"
            [[trusted_issuers]]
            issuer = "https://idp.example.com"
            client_id = ""
            expected_audience = "wyrd"
            client_auth = "public"
        "#;
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        let err = cfg.validate().expect_err("empty client_id must fail");
        assert!(
            matches!(err, ConfigError::Invalid { ref message } if message.contains("client_id")),
            "expected Invalid(client_id), got {err:?}"
        );
    }

    // ── 26. Empty expected_audience → Invalid ─────────────────────────────────

    #[test]
    fn issuer_entry_empty_expected_audience_invalid() {
        let toml = r#"
            [[trusted_issuers]]
            issuer = "https://idp.example.com"
            client_id = "wyrd"
            expected_audience = ""
            client_auth = "public"
        "#;
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        let err = cfg
            .validate()
            .expect_err("empty expected_audience must fail");
        assert!(
            matches!(err, ConfigError::Invalid { ref message } if message.contains("expected_audience")),
            "expected Invalid(expected_audience), got {err:?}"
        );
    }

    // ── 27. Empty secret in secret_post → Invalid ─────────────────────────────

    #[test]
    fn issuer_entry_empty_secret_post_invalid() {
        let toml = r#"
            [[trusted_issuers]]
            issuer = "https://idp.example.com"
            client_id = "wyrd"
            expected_audience = "wyrd"
            client_auth = { secret_post = "" }
        "#;
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        let err = cfg.validate().expect_err("empty secret must fail");
        assert!(
            matches!(err, ConfigError::Invalid { ref message } if message.contains("client_auth")),
            "expected Invalid(client_auth), got {err:?}"
        );
    }

    // ── 28. Empty issuer in workload binding → Invalid ────────────────────────

    /// A workload binding with an empty issuer parses but fails validation.
    ///
    /// # Panics
    /// Panics when the TOML fails to parse, or validation passes or fails
    /// without an `Invalid` message naming the issuer.
    #[test]
    fn binding_entry_empty_issuer_invalid() {
        let toml = r#"
            [[workload_bindings]]
            issuer = ""
            subject = "system:serviceaccount:default/my-sa"
            principal_id = "01890f28-7c4a-7000-98e7-4f4a3c2d1b02"
        "#;
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        let err = cfg.validate().expect_err("empty binding issuer must fail");
        assert!(
            matches!(err, ConfigError::Invalid { ref message } if message.contains("issuer")),
            "expected Invalid(issuer), got {err:?}"
        );
    }

    // ── 29. Empty subject in workload binding → Invalid ───────────────────────

    /// A workload binding with an empty subject parses but fails validation.
    ///
    /// # Panics
    /// Panics when the TOML fails to parse, or validation passes or fails
    /// without an `Invalid` message naming the subject.
    #[test]
    fn binding_entry_empty_subject_invalid() {
        let toml = r#"
            [[workload_bindings]]
            issuer = "https://idp.example.com"
            subject = ""
            principal_id = "01890f28-7c4a-7000-98e7-4f4a3c2d1b02"
        "#;
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        let err = cfg.validate().expect_err("empty subject must fail");
        assert!(
            matches!(err, ConfigError::Invalid { ref message } if message.contains("subject")),
            "expected Invalid(subject), got {err:?}"
        );
    }

    // ── 30. Malformed principal id in workload binding → ParseToml ────────────

    /// A workload binding whose `principal_id` is not a principal id fails TOML
    /// parsing.
    ///
    /// # Panics
    /// Panics when the TOML parses or fails with an error other than
    /// `ConfigError::ParseToml`.
    #[test]
    fn binding_entry_malformed_principal_id_rejected() {
        let toml = r#"
            [[workload_bindings]]
            issuer = "https://idp.example.com"
            subject = "system:serviceaccount:default/my-sa"
            principal_id = "not-a-principal"
        "#;
        let err = from_toml_str_with_dev_oracle_opt_in(toml)
            .expect_err("a malformed principal id must fail");
        assert!(
            matches!(err, ConfigError::ParseToml { .. }),
            "expected ParseToml, got {err:?}"
        );
    }

    // ── 31. Client secret never appears in Debug output ───────────────────────

    #[test]
    fn client_secret_not_in_debug_output() {
        let toml = r#"
            [[trusted_issuers]]
            issuer = "https://idp.example.com"
            client_id = "wyrd"
            expected_audience = "wyrd"
            client_auth = { secret_post = "super-secret-value" }
        "#;
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        let debug = format!("{cfg:?}");
        assert!(
            !debug.contains("super-secret-value"),
            "secret must be redacted in Debug output, got: {debug}"
        );
    }

    // ── 32. trusted_issuers present without tenant_slug → Invalid ─────────────

    #[test]
    fn issuers_without_tenant_slug_invalid() {
        let toml = r#"
            [[trusted_issuers]]
            issuer = "https://idp.example.com"
            client_id = "wyrd"
            expected_audience = "wyrd"
            client_auth = "public"
        "#;
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        let err = cfg.validate().expect_err("missing tenant_slug must fail");
        assert!(
            matches!(err, ConfigError::Invalid { ref message } if message.contains("tenant_slug")),
            "expected Invalid(tenant_slug), got {err:?}"
        );
    }

    // ── 33. workload_bindings present without tenant_slug → Invalid ───────────

    /// Workload bindings configured without `auth.tenant_slug` fail validation,
    /// because boot cannot resolve the tenant they bind to.
    ///
    /// # Panics
    /// Panics when the TOML fails to parse, or validation passes or fails
    /// without an `Invalid` message naming `tenant_slug`.
    #[test]
    fn bindings_without_tenant_slug_invalid() {
        let toml = r#"
            [[workload_bindings]]
            issuer = "https://idp.example.com"
            subject = "system:serviceaccount:default/my-sa"
            principal_id = "01890f28-7c4a-7000-98e7-4f4a3c2d1b02"
        "#;
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        let err = cfg.validate().expect_err("missing tenant_slug must fail");
        assert!(
            matches!(err, ConfigError::Invalid { ref message } if message.contains("tenant_slug")),
            "expected Invalid(tenant_slug), got {err:?}"
        );
    }

    // ── 34. tenant_slug present satisfies the issuer requirement ──────────────

    #[test]
    fn issuers_with_tenant_slug_valid() {
        let toml = r#"
            [auth]
            tenant_slug = "acme"

            [[trusted_issuers]]
            issuer = "https://idp.example.com"
            client_id = "wyrd"
            expected_audience = "wyrd"
            client_auth = "public"
        "#;
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        cfg.validate().expect("tenant_slug present must validate");
        assert_eq!(
            cfg.auth.tenant_slug.as_ref().map(TenantSlug::as_str),
            Some("acme")
        );
    }

    // ── 35. WYRD_SERVER_TENANT_SLUG overrides [auth] tenant_slug ──────────────

    #[test]
    fn env_tenant_slug_override() {
        let _guard = ENV_LOCK.lock().unwrap();
        temp_env::with_vars([("WYRD_SERVER_TENANT_SLUG", Some("from-env"))], || {
            let mut cfg = WyrdServerConfig::default();
            cfg.apply_env_overrides().expect("apply succeeds");
            assert_eq!(
                cfg.auth.tenant_slug.as_ref().map(TenantSlug::as_str),
                Some("from-env")
            );
        });
    }

    // ── 36. ServeMode defaults to Both ───────────────────────────────────────

    #[test]
    fn serve_mode_defaults_to_both() {
        let cfg = WyrdServerConfig::default();
        assert_eq!(cfg.serve.mode, ServeMode::Both);
    }

    // ── 37. WYRD_SERVE_MODE env override ────────────────────────────────────

    #[test]
    fn env_serve_mode_overrides() {
        let _guard = ENV_LOCK.lock().unwrap();
        temp_env::with_vars([("WYRD_SERVE_MODE", Some("grpc"))], || {
            let mut cfg = WyrdServerConfig::default();
            cfg.apply_env_overrides().expect("apply succeeds");
            assert_eq!(cfg.serve.mode, ServeMode::Grpc);
        });
        temp_env::with_vars([("WYRD_SERVE_MODE", Some("http"))], || {
            let mut cfg = WyrdServerConfig::default();
            cfg.apply_env_overrides().expect("apply succeeds");
            assert_eq!(cfg.serve.mode, ServeMode::Http);
        });
        temp_env::with_vars([("WYRD_SERVE_MODE", Some("both"))], || {
            let mut cfg = WyrdServerConfig::default();
            cfg.apply_env_overrides().expect("apply succeeds");
            assert_eq!(cfg.serve.mode, ServeMode::Both);
        });
        temp_env::with_vars([("WYRD_SERVE_MODE", Some("invalid"))], || {
            let mut cfg = WyrdServerConfig::default();
            let err = cfg.apply_env_overrides().expect_err("bad value must error");
            assert!(
                matches!(err, ConfigError::BadEnvVar { ref key, .. } if key == "WYRD_SERVE_MODE"),
                "expected BadEnvVar(WYRD_SERVE_MODE), got {err:?}"
            );
        });
    }

    // ── 38. MetricsConfig resolved_bind uses loopback + http_port+1 ──────────

    #[test]
    fn metrics_bind_defaults_to_loopback_port_plus_one() {
        let cfg = MetricsConfig::default();
        let http_bind: SocketAddr = "0.0.0.0:8080".parse().unwrap();
        let resolved = cfg
            .resolved_bind(http_bind)
            .expect("port 8080 + 1 must not overflow");
        assert_eq!(
            resolved,
            "127.0.0.1:8081".parse::<SocketAddr>().unwrap(),
            "default metrics bind must be loopback:http_port+1"
        );
    }

    #[test]
    fn metrics_bind_overflow_at_port_65535_returns_none() {
        let cfg = MetricsConfig::default();
        let http_bind: SocketAddr = "0.0.0.0:65535".parse().unwrap();
        assert!(
            cfg.resolved_bind(http_bind).is_none(),
            "port 65535 + 1 overflows u16 and must return None"
        );
    }

    // ── 39. MetricsConfig.is_public_bind correctness ─────────────────────────

    #[test]
    fn metrics_default_bind_is_not_public() {
        let http_bind: SocketAddr = "0.0.0.0:8080".parse().unwrap();
        assert!(
            !MetricsConfig::default().is_public_bind(http_bind),
            "default metrics bind must not be public"
        );
        let explicit_public = MetricsConfig {
            enabled: true,
            bind: Some("0.0.0.0:9000".parse().unwrap()),
            benchmark_snapshot: false,
        };
        assert!(
            explicit_public.is_public_bind(http_bind),
            "explicit 0.0.0.0 metrics bind must be public"
        );
    }

    // ── 40. Metrics bind collision with HTTP → BindCollision ─────────────────

    #[test]
    fn metrics_bind_collision_with_http_invalid() {
        // The default HTTP bind is 127.0.0.1:8080, gRPC is 127.0.0.1:50051.
        // A wildcard metrics bind on the HTTP port overlaps it and collides.
        let toml = r#"
            [metrics]
            bind = "0.0.0.0:8080"
        "#;
        let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
        let err = cfg
            .validate()
            .expect_err("metrics-HTTP collision must fail");
        assert!(
            matches!(err, ConfigError::BindCollision { .. }),
            "expected BindCollision, got {err:?}"
        );
    }

    // ── 40b. Benchmark snapshot requires a loopback metrics listener ────────

    /// The benchmark snapshot is refused on an exposed or disabled metrics
    /// listener and accepted on a loopback one.
    ///
    /// # Panics
    ///
    /// Panics when a configuration does not parse, or validation accepts an
    /// exposed or absent listener or refuses a loopback one.
    #[test]
    fn benchmark_snapshot_requires_a_loopback_metrics_listener() {
        for toml in [
            "[metrics]\nbenchmark_snapshot = true\nbind = \"0.0.0.0:9000\"",
            "[metrics]\nbenchmark_snapshot = true\nenabled = false",
        ] {
            let cfg = from_toml_str_with_dev_oracle_opt_in(toml).expect("parses ok");
            let err = cfg
                .validate()
                .expect_err("an exposed or absent snapshot listener must fail");
            assert!(
                err.to_string().contains("benchmark_snapshot"),
                "expected the snapshot refusal, got {err:?}"
            );
        }
        let cfg = from_toml_str_with_dev_oracle_opt_in(
            "[metrics]\nbenchmark_snapshot = true\nbind = \"127.0.0.1:9000\"",
        )
        .expect("parses ok");
        cfg.validate()
            .expect("a loopback snapshot listener is valid");
    }

    // ── 41. ServeMode truth table ─────────────────────────────────────────────

    #[test]
    fn serve_mode_truth_table() {
        assert!(ServeMode::Both.serves_http());
        assert!(ServeMode::Both.serves_grpc());
        assert!(ServeMode::Http.serves_http());
        assert!(!ServeMode::Http.serves_grpc());
        assert!(!ServeMode::Grpc.serves_http());
        assert!(ServeMode::Grpc.serves_grpc());
    }

    /// Local Oracle capacity is bounded by this pod's own CPU and memory.
    ///
    /// The derivation must consult both terms rather than sizing concurrency
    /// from memory alone, an explicit operator limit must win over it outright,
    /// and calibration must supply the fixed tenant caps while refusing a
    /// document from the superseded schema.
    ///
    /// # Panics
    ///
    /// Panics when derivation, override precedence, tenant caps, or schema
    /// acceptance does not match the local model.
    #[test]
    fn oracle_capacity_is_local_cpu_and_memory_bounded() {
        let plan = |effective_cpu: usize, oracle_bytes: usize, limit: Option<usize>| ResourcePlan {
            memory_limit_bytes: oracle_bytes * 2,
            effective_cpu,
            oracle_query_slot_limit: limit,
            oracle_partition_scan_bytes:
                vala_bifrost_redux::scan_sizing::ORACLE_PARTITION_SCAN_BYTES,
            server_memory_min_bytes: oracle_bytes,
            managed_memory_bytes: oracle_bytes,
            scribe_enabled: false,
            oracle_enabled: true,
            forge_enabled: false,
            scratch_limit_bytes: 0,
            scribe_workers: ScribeWorkers::resolve(effective_cpu, ScribeWorkerOverrides::default()),
        };
        // Memory is generous, so CPU is what bounds concurrency; the ratio is
        // two units per effective core.
        assert_eq!(
            oracle_worker_slots(plan(4, 64 * ORACLE_PARTITION_WORKING_MEMORY_BYTES, None))
                .expect("a CPU-bounded plan derives slots"),
            8
        );
        // Memory is what bounds the same CPU capacity here, so a pod that cannot
        // hold eight working sets does not advertise eight units.
        assert_eq!(
            oracle_worker_slots(plan(4, 3 * ORACLE_PARTITION_WORKING_MEMORY_BYTES, None))
                .expect("a memory-bounded plan derives slots"),
            3
        );
        // An explicit limit is a capacity decision, not a detected bound: it
        // replaces the derivation in both directions.
        assert_eq!(
            oracle_worker_slots(plan(4, 3 * ORACLE_PARTITION_WORKING_MEMORY_BYTES, Some(32)))
                .expect("an explicit limit is honored"),
            32
        );
        assert!(
            oracle_worker_slots(plan(0, 64 * ORACLE_PARTITION_WORKING_MEMORY_BYTES, None)).is_err(),
            "a plan without effective CPU cannot derive local capacity"
        );

        let directory = tempfile::tempdir().expect("calibration temp directory");
        let path = directory.path().join("oracle-calibration.toml");
        std::fs::write(&path, complete_oracle_calibration("approved"))
            .expect("calibration profile is writable");
        let mut runtime = OracleRuntimeConfig {
            calibration_profile: path.clone(),
            ..OracleRuntimeConfig::default()
        };
        let translated = load_oracle_admission_translation(&runtime, 24)
            .expect("an approved schema-v2 profile translates")
            .expect("a configured profile yields a translation");
        // Tenant caps come from the profile's own leaves and must already sit
        // inside the local class capacities they schedule against, never a
        // cluster-wide figure; an out-of-bounds leaf fails boot instead.
        assert!(translated.tenant_interactive_slots >= 1);
        assert!(
            translated.tenant_interactive_slots
                <= translated.interactive_slots + translated.analytical_slots
        );
        assert!(translated.tenant_analytical_slots <= translated.analytical_slots);
        assert_eq!(
            translated.queue_capacity,
            u32::try_from(runtime.admission_waiters).expect("queue capacity fits u32")
        );

        // Schema acceptance is boot configuration validation, which is the one
        // gate a profile passes before translation ever sees it.
        let validated = |contents: String| {
            let profile = directory.path().join("boot-calibration.toml");
            std::fs::write(&profile, contents).expect("calibration profile is writable");
            let mut config = WyrdServerConfig {
                deployment_profile: DeploymentProfile::Production,
                ..WyrdServerConfig::default()
            };
            config.bifrost.oracle.calibration_profile = profile;
            config.validate()
        };
        assert!(
            validated(complete_oracle_calibration("approved").replacen(
                "schema_version = 2",
                "schema_version = 1",
                1,
            ))
            .is_err(),
            "a superseded schema-v1 profile must fail closed"
        );
        assert!(
            validated(format!(
                "cpu_cores = 4\n{}",
                complete_oracle_calibration("approved")
            ))
            .is_err(),
            "the deleted cpu_cores key must fail closed rather than be ignored"
        );

        // No profile at all leaves boot on its derived local defaults.
        runtime.calibration_profile = PathBuf::new();
        assert!(
            load_oracle_admission_translation(&runtime, 24)
                .expect("an absent profile is not an error")
                .is_none()
        );
    }

    /// Calibration translation applies headroom, class shares, and parent caps.
    #[test]
    fn oracle_admission_config_translates_calibration() {
        let leaf = |value: i64| {
            let mut table = toml::Table::new();
            table.insert("value".to_owned(), toml::Value::Integer(value));
            table.insert(
                "evidence_case_id".to_owned(),
                toml::Value::String("test".to_owned()),
            );
            toml::Value::Table(table)
        };
        let mut proposal = toml::Table::new();
        let mut tenant = toml::Table::new();
        tenant.insert("interactive_slot_limit".to_owned(), leaf(6));
        tenant.insert("analytical_slot_limit".to_owned(), leaf(2));
        proposal.insert("tenant".to_owned(), toml::Value::Table(tenant));
        let mut memory = toml::Table::new();
        memory.insert("class_limits".to_owned(), leaf(1024));
        proposal.insert("memory".to_owned(), toml::Value::Table(memory));
        let mut spill = toml::Table::new();
        spill.insert("limit_bytes".to_owned(), leaf(4096));
        proposal.insert("spill".to_owned(), toml::Value::Table(spill));
        let mut profile = OracleCalibrationProfile {
            schema_version: 2,
            status: OracleCalibrationStatus::Candidate,
            generated_from: "test".to_owned(),
            source_revision: "test".to_owned(),
            environment: OracleCalibrationEnvironment {
                hardware: "test".to_owned(),
                os: "test".to_owned(),
                runtime: "test".to_owned(),
            },
            workload: OracleCalibrationWorkload {
                hashes: vec!["test".to_owned()],
                seeds: vec![1],
                data_volumes_bytes: vec![1],
                warmup_seconds: 1,
                measurement_seconds: 1,
            },
            matrix: OracleCalibrationMatrix {
                topology: vec!["test".to_owned()],
                tenant: vec!["test".to_owned()],
                class: vec!["test".to_owned()],
                visibility: vec!["test".to_owned()],
            },
            slot: OracleCalibrationSlot {
                cpu_cores: 1.0,
                memory_bytes: 1024,
                headroom: 0.25,
            },
            class: OracleCalibrationClasses {
                interactive: OracleCalibrationClass {
                    share: 0.5,
                    minimum_slots: 1,
                },
                analytical: OracleCalibrationClass {
                    share: 0.5,
                    minimum_slots: 1,
                },
            },
            proposal,
            measurements: toml::Table::new(),
        };
        let runtime = OracleRuntimeConfig::default();
        let translated = translate_oracle_calibration(&profile, &runtime, 8).expect("translation");
        assert_eq!(translated.interactive_slots, 3);
        assert_eq!(translated.analytical_slots, 3);
        assert_eq!(translated.tenant_interactive_slots, 6);
        assert_eq!(translated.tenant_analytical_slots, 2);

        // An out-of-bounds tenant cap is rejected, never rewritten: a clamped
        // boot would run a capacity contract the approved profile never
        // declared.
        let tenant_caps = |interactive: i64, analytical: i64| {
            let mut tenant = toml::Table::new();
            tenant.insert("interactive_slot_limit".to_owned(), leaf(interactive));
            tenant.insert("analytical_slot_limit".to_owned(), leaf(analytical));
            toml::Value::Table(tenant)
        };
        for (interactive, analytical, expected) in [
            (0, 2, "tenant.interactive_slot_limit.value must be positive"),
            (7, 2, "tenant.interactive_slot_limit 7"),
            (6, 0, "tenant.analytical_slot_limit.value must be positive"),
            (6, 4, "tenant.analytical_slot_limit 4"),
        ] {
            profile
                .proposal
                .insert("tenant".to_owned(), tenant_caps(interactive, analytical));
            assert!(
                translate_oracle_calibration(&profile, &runtime, 8)
                    .expect_err("an out-of-bounds tenant cap must fail closed")
                    .contains(expected),
                "tenant caps {interactive}/{analytical} must be rejected"
            );
        }

        profile
            .proposal
            .insert("tenant".to_owned(), tenant_caps(6, 2));

        assert!(
            translate_oracle_calibration(&profile, &runtime, 1)
                .expect_err("one usable slot must fail closed")
                .contains("at least 2")
        );
        profile.class.interactive.minimum_slots = 0;
        assert!(
            translate_oracle_calibration(&profile, &runtime, 8)
                .expect_err("zero class minimum must fail closed")
                .contains("must be positive")
        );
        profile.class.interactive.minimum_slots = u64::from(u32::MAX) + 1;
        assert!(
            translate_oracle_calibration(&profile, &runtime, 8)
                .expect_err("oversized class minimum must fail closed")
                .contains("exceeds u32")
        );
        profile.class.interactive.minimum_slots = 1;
        profile.class.analytical.minimum_slots = 1;
        profile.class.interactive.share = 1.0;
        profile.class.analytical.share = 1.0;
        assert!(
            translate_oracle_calibration(&profile, &runtime, 3)
                .expect_err("class allocations exceeding usable slots must fail closed")
                .contains("exceeds usable slots")
        );
    }
    /// Provider endpoint overrides parse and validate outside production and
    /// fail boot in production.
    ///
    /// # Panics
    /// Panics when a fixture fails to build or an assertion fails.
    #[test]
    fn gateway_endpoint_overrides_are_refused_in_production() {
        let config =
            toml::from_str::<GatewayConfig>("[endpoints]\nanthropic = \"http://127.0.0.1:9000\"\n")
                .expect("endpoint overrides parse");

        config
            .validate(false)
            .expect("overrides allowed outside production");
        assert!(config.validate(true).is_err());
    }

    /// Gateway operator config parses binding and Vault prefix assignments,
    /// rejects production `http` addresses, overlapping prefixes, and
    /// non-local tokens, and assigns Vault references by whole path segments.
    #[test]
    fn gateway_config_validates_backends_and_assigns_vault_prefixes() {
        let tenant = wyrd_spec::DataTenantId::new_v7();
        let parse = |address: &str, second: &str, token: &str| {
            toml::from_str::<GatewayConfig>(&format!(
                r#"
[credential_bindings.openai-env]
secret = {{ source = "env", name = "OPENAI_KEY" }}
assignment = {{ tenant = "{tenant}", provider = "openai" }}

[secret_backends.vault]
address = "{address}"
mount = "kv/team"
token = {token}

[secret_backends.vault.paths.openai]
tenant = "{tenant}"
provider = "openai"

[secret_backends.vault.paths."{second}"]
tenant = "{tenant}"
provider = "anthropic"
"#
            ))
            .expect("gateway config parses")
        };
        let file_token = r#"{ source = "file", path = "/run/secrets/vault-token" }"#;
        let config = parse("https://vault.example", "anthropic", file_token);
        config.validate(true).expect("https config validates");
        assert!(
            parse("http://vault.example", "anthropic", file_token)
                .validate(true)
                .is_err()
        );
        parse("http://vault.example", "anthropic", file_token)
            .validate(false)
            .expect("http allowed outside production");
        assert!(
            parse("https://vault.example", "openai/team", file_token)
                .validate(true)
                .is_err()
        );
        assert!(
            parse(
                "https://vault.example",
                "anthropic",
                r#"{ source = "env", name = "" }"#
            )
            .validate(true)
            .is_err()
        );

        let lookup = |reference: &str| {
            config
                .assignment(&ProviderCredentialSourceView::ExternalSecret {
                    backend: SecretBackendName::new("vault").expect("backend"),
                    reference: ExternalSecretReference::new(reference).expect("reference"),
                })
                .map(|assignment| assignment.provider.as_str().to_owned())
        };
        assert_eq!(lookup("openai#k").as_deref(), Some("openai"));
        assert_eq!(lookup("openai/team#k").as_deref(), Some("openai"));
        assert_eq!(lookup("openai-team#k"), None);
        assert_eq!(lookup("other#k"), None);
    }

    /// Write `contents` to `path` with Unix mode `mode`.
    ///
    /// # Panics
    /// Panics when the file cannot be created, written, or chmodded.
    fn write_key_file(path: &Path, contents: &str, mode: u32) {
        std::fs::write(path, contents).expect("key file writes");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .expect("key file mode applies");
    }

    /// The signing-key file loads through [`read_secret_file`], and its
    /// refusal quotes no key material.
    ///
    /// The PEM mints every access token, so it is read owner-only; that
    /// reader's refusal matrix is proven with the reader, so this proves only
    /// the wiring: an owner-only file
    /// loads and a permissive one is refused as [`ConfigError::ReadSigningKey`].
    ///
    /// # Panics
    /// Panics when a key file cannot be written, when the owner-only file is
    /// refused, or when the permissive file is accepted, refused with another
    /// error, or refused with text containing the key.
    #[test]
    fn the_signing_key_file_requires_a_restrictive_regular_bounded_file() {
        const PEM: &str =
            "-----BEGIN PRIVATE KEY-----\nsigning-key-body\n-----END PRIVATE KEY-----\n";
        let _guard = ENV_LOCK.lock().expect("environment test lock");
        let directory = tempfile::tempdir().expect("key temp directory");
        let owner_only = directory.path().join("owner-only.pem");
        write_key_file(&owner_only, PEM, 0o600);
        let permissive = directory.path().join("permissive.pem");
        write_key_file(&permissive, PEM, 0o644);

        temp_env::with_vars(
            [
                ("WYRD_SIGNING_KEY_FILE", Some(owner_only.as_os_str())),
                ("WYRD_SIGNING_KEY_PEM", None),
            ],
            || {
                let loaded = load_signing_key().expect("owner-only signing key loads");
                assert_eq!(
                    loaded.map(|key| key.expose_secret().to_owned()).as_deref(),
                    Some(PEM)
                );
            },
        );

        temp_env::with_vars(
            [
                ("WYRD_SIGNING_KEY_FILE", Some(permissive.as_os_str())),
                ("WYRD_SIGNING_KEY_PEM", None),
            ],
            || {
                let error = load_signing_key().expect_err("permissive file is refused");
                let message = error.to_string();
                assert!(
                    matches!(error, ConfigError::ReadSigningKey { .. }),
                    "refusal is a signing-key read error: {message}"
                );
                assert!(
                    !message.contains("signing-key-body"),
                    "refusal quotes key material: {message}"
                );
            },
        );
    }

    /// A complete GitHub App section as the environment supplies it, with
    /// the private key from a mounted file.
    fn github_env(key_file: &Path) -> Vec<(&'static str, Option<String>)> {
        vec![
            ("WYRD_GITHUB_APP_ID", Some("4242".to_owned())),
            ("WYRD_GITHUB_APP_SLUG", Some("wyrd-app".to_owned())),
            (
                "WYRD_GITHUB_WEB_ORIGIN",
                Some("http://127.0.0.1:8443/".to_owned()),
            ),
            (
                "WYRD_GITHUB_API_ORIGIN",
                Some("http://127.0.0.1:8443/api/v3".to_owned()),
            ),
            (
                "WYRD_GITHUB_PUBLIC_URL",
                Some("https://wyrd.example.com/".to_owned()),
            ),
            ("WYRD_GITHUB_OAUTH_CLIENT_ID", Some("Iv1.client".to_owned())),
            (
                "WYRD_GITHUB_APP_PRIVATE_KEY_FILE",
                Some(key_file.display().to_string()),
            ),
            (
                "WYRD_GITHUB_WEBHOOK_SECRET",
                Some("webhook-secret-value".to_owned()),
            ),
            (
                "WYRD_GITHUB_OAUTH_CLIENT_SECRET",
                Some("oauth-secret-value".to_owned()),
            ),
        ]
    }

    /// Fail unless `settings` signs an RS256 App JWT that the test App's
    /// public key verifies.
    ///
    /// # Panics
    /// Panics when signing fails or the signature does not verify.
    fn assert_signs_app_jwts(settings: &GithubAppSettings) {
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
            &serde_json::json!({ "iss": "4242" }),
            &settings.signing_key,
        )
        .expect("the validated key signs");
        let key = jsonwebtoken::DecodingKey::from_rsa_pem(
            wyrd_testing::github::APP_PUBLIC_KEY_PEM.as_bytes(),
        )
        .expect("the public half decodes");
        let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
        validation.set_required_spec_claims::<&str>(&[]);
        validation.validate_exp = false;
        jsonwebtoken::decode::<serde_json::Value>(&token, &key, &validation)
            .expect("the public half verifies the App JWT");
    }

    /// An owner-only file holding the test App key.
    ///
    /// # Panics
    /// Panics when the key cannot be written or restricted.
    fn github_key_file(dir: &Path) -> PathBuf {
        let path = dir.join("app.pem");
        std::fs::write(&path, wyrd_testing::github::APP_PRIVATE_KEY_PEM).expect("key writes");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("key is owner-only");
        path
    }

    /// Proves every GitHub App field parses from the environment and a
    /// mounted key file, a local development mock's host keeps its port, the
    /// key signs App JWTs the public half verifies, and neither Debug form
    /// prints a secret.
    ///
    /// # Panics
    /// Panics when a field differs or a secret is printed.
    #[test]
    fn github_app_config_parses_from_env_and_files_and_redacts() {
        let _guard = ENV_LOCK.lock().expect("environment test lock");
        let dir = tempfile::tempdir().expect("tempdir");
        let key_file = github_key_file(dir.path());
        temp_env::with_vars(github_env(&key_file), || {
            let mut config = WyrdServerConfig::default();
            config
                .apply_env_overrides()
                .expect("the GitHub overrides apply");
            let settings = config
                .github
                .resolve(false)
                .expect("the section validates outside production")
                .expect("the section is present");
            assert_eq!(settings.app_id, 4242);
            assert_eq!(settings.slug, "wyrd-app");
            assert_eq!(settings.host(), "127.0.0.1:8443");
            assert_eq!(settings.api_origin.as_str(), "http://127.0.0.1:8443/api/v3");
            assert_eq!(settings.public_url.as_str(), "https://wyrd.example.com/");
            assert_eq!(settings.oauth_client_id, "Iv1.client");
            assert_signs_app_jwts(&settings);
            assert_eq!(
                settings.webhook_secret.expose_secret(),
                "webhook-secret-value"
            );
            assert_eq!(
                settings.oauth_client_secret.expose_secret(),
                "oauth-secret-value"
            );
            for printed in [format!("{:?}", config.github), format!("{settings:?}")] {
                for secret in ["webhook-secret-value", "oauth-secret-value", "PRIVATE KEY"] {
                    assert!(!printed.contains(secret), "{printed}");
                }
            }
        });
    }

    /// Proves the "Connect GitHub" guide's embedded server settings,
    /// `examples/connect-github/server.sh`, run as published, placeholders
    /// included, and, with each `<...>` filled in and its secret files
    /// mounted, configure a production server for GitHub.com.
    ///
    /// # Panics
    /// Panics when the guide does not embed the script, `bash` cannot run
    /// it, or the exported settings do not resolve to GitHub.com in
    /// production.
    #[test]
    fn github_guide_settings_configure_a_production_server() {
        const GUIDE: &str =
            include_str!("../../../../docs/src/content/docs/operate/connect-github.mdx");
        let block = include_str!("../../../../examples/connect-github/server.sh");
        assert!(
            GUIDE.contains(
                r#"<CodeFromFile file="examples/connect-github/server.sh" lang="bash" />"#
            )
        );
        let _guard = ENV_LOCK.lock().expect("environment test lock");
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, value) in [
            ("github-app.pem", wyrd_testing::github::APP_PRIVATE_KEY_PEM),
            ("github-client-secret", "oauth-secret-value"),
            ("github-webhook-secret", "webhook-secret-value"),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, value).expect("secret writes");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("secret is owner-only");
        }
        let published = std::process::Command::new("bash")
            .args(["-euo", "pipefail", "-c", block])
            .env_clear()
            .output()
            .expect("bash runs the settings");
        assert!(published.status.success(), "{published:?}");
        let block = block
            .replace("<App ID>", "4242")
            .replace("<slug>", "wyrd-app")
            .replace("<Client ID>", "Iv1.client")
            .replace("/run/secrets", &dir.path().display().to_string());
        let printed = std::process::Command::new("bash")
            .args(["-euo", "pipefail", "-c", &format!("{block}\nenv")])
            .env_clear()
            .output()
            .expect("bash runs the filled-in settings");
        assert!(printed.status.success(), "{printed:?}");
        let exported: Vec<(String, Option<String>)> = String::from_utf8(printed.stdout)
            .expect("the environment prints as UTF-8")
            .lines()
            .filter_map(|line| line.split_once('='))
            .filter(|(name, _)| name.starts_with("WYRD_GITHUB_"))
            .map(|(name, value)| (name.to_owned(), Some(value.to_owned())))
            .collect();
        let unset = github_env(Path::new("unused"))
            .into_iter()
            .map(|(name, _)| (name.to_owned(), None));
        let vars: Vec<(String, Option<String>)> = unset.chain(exported).collect();
        temp_env::with_vars(vars, || {
            let mut config = WyrdServerConfig::default();
            config
                .apply_env_overrides()
                .expect("the guide's settings apply");
            let settings = config
                .github
                .resolve(true)
                .expect("the guide's settings validate in production")
                .expect("the guide configures the App");
            assert_eq!(settings.app_id, 4242);
            assert_eq!(settings.slug, "wyrd-app");
            assert_eq!(settings.host(), "github.com");
            assert_eq!(settings.web_origin.as_str(), "https://github.com/");
            assert_eq!(settings.api_origin.as_str(), "https://api.github.com/");
            assert_eq!(settings.public_url.as_str(), "https://wyrd.example.com/");
            assert_eq!(settings.oauth_client_id, "Iv1.client");
            assert_signs_app_jwts(&settings);
            assert_eq!(
                settings.webhook_secret.expose_secret(),
                "webhook-secret-value"
            );
            assert_eq!(
                settings.oauth_client_secret.expose_secret(),
                "oauth-secret-value"
            );
        });
    }

    /// Proves an unset section configures no App, the default host is
    /// `github.com`, production accepts only GitHub.com's origins, and a
    /// partial or invalid section, including a public key in place of the
    /// App's private key, refuses startup naming the field without quoting
    /// key material.
    ///
    /// # Panics
    /// Panics when an unset section configures an App, an invalid one
    /// validates, or a refusal quotes key material.
    #[test]
    fn github_app_config_is_optional_but_complete_once_present() {
        let _guard = ENV_LOCK.lock().expect("environment test lock");
        assert!(
            WyrdServerConfig::default()
                .github
                .resolve(true)
                .expect("an unset section is valid")
                .is_none()
        );
        let complete = GithubConfig {
            app_id: Some(1),
            slug: Some("app".to_owned()),
            public_url: Some("https://wyrd.example.com".to_owned()),
            oauth_client_id: Some("Iv1.client".to_owned()),
            private_key: Some(SecretString::from(
                wyrd_testing::github::APP_PRIVATE_KEY_PEM,
            )),
            webhook_secret: Some(SecretString::from("webhook")),
            oauth_client_secret: Some(SecretString::from("oauth")),
            ..GithubConfig::default()
        };
        let settings = complete
            .resolve(true)
            .expect("a complete section validates")
            .expect("present");
        assert_eq!(settings.host(), "github.com");
        assert_eq!(settings.api_origin.as_str(), "https://api.github.com/");
        assert_signs_app_jwts(&settings);

        let cases: [(&str, GithubConfig); 10] = [
            (
                "public_url",
                GithubConfig {
                    public_url: None,
                    ..complete.clone()
                },
            ),
            (
                "app_id",
                GithubConfig {
                    app_id: Some(0),
                    ..complete.clone()
                },
            ),
            (
                "slug",
                GithubConfig {
                    slug: Some("Not A Slug".to_owned()),
                    ..complete.clone()
                },
            ),
            (
                "web_origin",
                GithubConfig {
                    web_origin: Some("https://github.com/path".to_owned()),
                    ..complete.clone()
                },
            ),
            (
                "api_origin",
                GithubConfig {
                    api_origin: Some("http://api.github.com".to_owned()),
                    ..complete.clone()
                },
            ),
            (
                "webhook secret",
                GithubConfig {
                    webhook_secret: Some(SecretString::from("  ")),
                    ..complete.clone()
                },
            ),
            (
                "private key",
                GithubConfig {
                    private_key: Some(SecretString::from("not a pem")),
                    ..complete.clone()
                },
            ),
            (
                "WYRD_GITHUB_APP_PRIVATE_KEY_FILE",
                GithubConfig {
                    private_key: Some(SecretString::from(wyrd_testing::github::APP_PUBLIC_KEY_PEM)),
                    ..complete.clone()
                },
            ),
            (
                "web_origin",
                GithubConfig {
                    web_origin: Some("https://github.example.com".to_owned()),
                    ..complete.clone()
                },
            ),
            (
                "api_origin",
                GithubConfig {
                    api_origin: Some("https://github.example.com/api/v3".to_owned()),
                    ..complete.clone()
                },
            ),
        ];
        let key_body = wyrd_testing::github::APP_PUBLIC_KEY_PEM
            .lines()
            .nth(1)
            .expect("the PEM has a body");
        for (field, config) in cases {
            match config.resolve(true) {
                Err(ConfigError::Invalid { message }) => {
                    assert!(message.contains(field), "{field}: {message}");
                    assert!(
                        !message.contains("-----BEGIN") && !message.contains(key_body),
                        "{field} refusal quotes key material: {message}"
                    );
                }
                other => panic!("{field}: expected a typed refusal, got {other:?}"),
            }
        }
        match (GithubConfig {
            slug: Some("only-a-slug".to_owned()),
            ..GithubConfig::default()
        })
        .resolve(false)
        {
            Err(ConfigError::Invalid { message }) => {
                assert!(message.contains("app_id"), "{message}");
            }
            other => panic!("a partial section must refuse startup, got {other:?}"),
        }
    }

    /// Proves the nonsecret App fields parse from server TOML while every
    /// secret comes from its `_FILE` source.
    ///
    /// # Panics
    /// Panics when a field differs.
    #[test]
    fn github_app_config_reads_toml_fields_and_secret_files() {
        let _guard = ENV_LOCK.lock().expect("environment test lock");
        let dir = tempfile::tempdir().expect("tempdir");
        let key_file = github_key_file(dir.path());
        let secret_file = |name: &str, value: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, value).expect("secret writes");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("secret is owner-only");
            path.display().to_string()
        };
        let webhook = secret_file("webhook", "webhook-from-file");
        let oauth = secret_file("oauth", "oauth-from-file");
        let mut config = from_toml_str_with_dev_oracle_opt_in(
            "[github]\napp_id = 7\nslug = \"toml-app\"\n\
             public_url = \"https://wyrd.example.com\"\n\
             oauth_client_id = \"Iv1.toml\"\n\
             web_origin = \"http://127.0.0.1:8443\"\n\
             api_origin = \"http://127.0.0.1:8443/api/v3\"\n",
        )
        .expect("the section parses");
        let unset = github_env(&key_file)
            .into_iter()
            .map(|(name, _)| (name, None::<String>));
        let files = [
            (
                "WYRD_GITHUB_APP_PRIVATE_KEY_FILE",
                Some(key_file.display().to_string()),
            ),
            ("WYRD_GITHUB_WEBHOOK_SECRET_FILE", Some(webhook)),
            ("WYRD_GITHUB_OAUTH_CLIENT_SECRET_FILE", Some(oauth)),
        ];
        let vars: Vec<_> = unset
            .filter(|(name, _)| !files.iter().any(|(file, _)| file == name))
            .chain(files.clone())
            .collect();
        temp_env::with_vars(vars, || {
            config
                .apply_env_overrides()
                .expect("the secret files apply");
        });
        let settings = config
            .github
            .resolve(false)
            .expect("the section validates")
            .expect("present");
        assert_eq!(
            (
                settings.app_id,
                settings.slug.as_str(),
                settings.oauth_client_id.as_str()
            ),
            (7, "toml-app", "Iv1.toml")
        );
        assert_eq!(settings.public_url.as_str(), "https://wyrd.example.com/");
        assert_eq!(settings.host(), "127.0.0.1:8443");
        assert_eq!(settings.api_origin.as_str(), "http://127.0.0.1:8443/api/v3");
        assert_signs_app_jwts(&settings);
        assert_eq!(settings.webhook_secret.expose_secret(), "webhook-from-file");
        assert_eq!(
            settings.oauth_client_secret.expose_secret(),
            "oauth-from-file"
        );
    }

    /// Proves the TOML section carries no secret: a secret key there is an
    /// unknown field.
    ///
    /// # Panics
    /// Panics when a secret parses from TOML.
    #[test]
    fn github_secrets_never_come_from_toml() {
        for field in ["private_key", "webhook_secret", "oauth_client_secret"] {
            let parsed = from_toml_str_with_dev_oracle_opt_in(&format!(
                "[github]\napp_id = 1\n{field} = \"value\"\n"
            ));
            assert!(parsed.is_err(), "{field} parsed from TOML");
        }
    }

    /// The approved `[mcp]` section parses into registrations and the
    /// operator's private origins, and holds nothing else: a credential or
    /// any other unknown field is refused.
    #[test]
    fn mcp_section_parses_registrations_and_private_origins() {
        let config = toml::from_str::<WyrdServerConfig>(
            r#"
            [[mcp.registrations]]
            tenant_key = "retention"
            card = "/etc/wyrd/mcp/mlflow.yaml"

            [mcp.network]
            private_origins = ["https://mlflow.internal.example"]
            "#,
        )
        .expect("the approved section parses");

        let [registration] = config.mcp.registrations.as_slice() else {
            panic!("one registration parses");
        };
        assert_eq!(registration.tenant_key.to_string(), "retention");
        assert_eq!(
            registration.card,
            PathBuf::from("/etc/wyrd/mcp/mlflow.yaml")
        );
        assert_eq!(
            config
                .mcp
                .network
                .private_origins
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["https://mlflow.internal.example"],
        );
        assert!(WyrdServerConfig::default().mcp.registrations.is_empty());

        for refused in [
            "[[mcp.registrations]]\ntenant_key = \"retention\"\n",
            "[[mcp.registrations]]\ntenant_key = \"retention\"\ncard = \"a.yaml\"\ntoken = \"s\"\n",
            "[mcp.network]\nprivate_origins = [\"http://mlflow.internal.example\"]\n",
            "[mcp.network]\nprivate_origins = [\"https://mlflow.internal.example/mcp\"]\n",
            "[mcp.network]\nallow_metadata = true\n",
        ] {
            assert!(
                toml::from_str::<WyrdServerConfig>(refused).is_err(),
                "{refused} must be refused",
            );
        }
    }
}
