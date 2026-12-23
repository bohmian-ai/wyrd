//! Server-side Bifrost runtime configuration types and calibration loaders.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bifrost_oracle::resources::ScribeWorkerOverrides;
use bifrost_oracle::scribe::geometry::{ScribeGeometry, ScribeGeometryError};
use bifrost_oracle::tables::{AuditLogTable, DomainTable, SpansTable, builtin_tables};
use num_traits::ToPrimitive;
use serde::Deserialize;
use wyrd_server_foundation::{ConfigError, DEFAULT_BIFROST_DATA_DIR, ServerTarget};
use wyrd_server_outbox::{SCRIBE_BYTES, SCRIBE_CAPACITY};

/// Built-ins [`wyrd_spec::DataTenantId::SYSTEM_OWNER`] owns: audit log and spans.
pub const SYSTEM_OWNER_BUILTINS: [(&str, &str); 2] = [
    (AuditLogTable::NAMESPACE, AuditLogTable::NAME),
    (SpansTable::NAMESPACE, SpansTable::NAME),
];

/// Object inventory facts a first boot stages before any can be written.
pub const BOOT_INVENTORY_FACTS: usize = SYSTEM_OWNER_BUILTINS.len() + builtin_tables().len();

/// Forge worker capacity and operational tuning for the current process role.
///
/// Every field is optional and defaults to the
/// value compiled into `bifrost_oracle::forge::ForgeConfig::default()` (or,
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
            || bifrost_oracle::forge::ForgeConfig::default().snapshot_retention,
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

/// Boot-time bounds and execution-lane sizing for Scribe.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScribeRuntimeConfig {
    /// Tokio coordination worker count; unset derives it from effective CPU
    /// through
    /// [`bifrost_oracle::resources::ScribeWorkers::resolve`].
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

impl OracleRuntimeConfig {
    /// Validate the configured Oracle calibration profile file, when set.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] when the file cannot be read, fails
    /// TOML parsing or completeness validation, or is unapproved without
    /// development opt-in.
    pub fn validate_calibration_profile(&self, is_production: bool) -> Result<(), ConfigError> {
        if self.calibration_profile.as_os_str().is_empty() {
            return Ok(());
        }
        let path = &self.calibration_profile;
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
        if !is_production && self.allow_unapproved_profile {
            return Ok(());
        }
        Err(ConfigError::Invalid {
            message: "Oracle calibration profile must be approved; development may set \
                      allow_unapproved_profile=true explicitly"
                .to_owned(),
        })
    }
}

/// Complete benchmark-produced evidence required before Oracle activation.
///
/// The server does not select calibration values. It only verifies that the
/// benchmark owner supplied the complete schema and evidence references before
/// a maintainer may mark the profile approved.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleCalibrationProfile {
    /// Version of the calibration document schema understood by this server.
    pub schema_version: u16,
    /// Maintainer-controlled activation status.
    pub status: OracleCalibrationStatus,
    /// Content digest of the benchmark report that produced this profile.
    pub generated_from: String,
    /// Source revision exercised by the benchmark.
    pub source_revision: String,
    /// Hardware, operating-system, and runtime identity.
    pub environment: OracleCalibrationEnvironment,
    /// Reproducible workload inputs and measurement windows.
    pub workload: OracleCalibrationWorkload,
    /// Topology, tenant, class, and visibility coverage.
    pub matrix: OracleCalibrationMatrix,
    /// Measured slot shape used to derive the proposal.
    pub slot: OracleCalibrationSlot,
    /// Measured per-class allocation shape.
    pub class: OracleCalibrationClasses,
    /// Proposed runtime limits, each paired with an evidence case identifier.
    pub proposal: toml::Table,
    /// Required outcome measurements, each paired with an evidence case identifier.
    pub measurements: toml::Table,
}

/// Environment identity recorded by an Oracle calibration run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleCalibrationEnvironment {
    /// Hardware profile used by the run.
    pub hardware: String,
    /// Operating-system profile used by the run.
    pub os: String,
    /// Rust/runtime profile used by the run.
    pub runtime: String,
}

/// Reproducible workload identity recorded by an Oracle calibration run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleCalibrationWorkload {
    /// Content hashes for all workload definitions and fixtures.
    pub hashes: Vec<String>,
    /// Random seeds used by measured cases.
    pub seeds: Vec<u64>,
    /// Input data volumes exercised by measured cases.
    pub data_volumes_bytes: Vec<u64>,
    /// Warmup interval excluded from measurement.
    pub warmup_seconds: u64,
    /// Measurement interval used for reported results.
    pub measurement_seconds: u64,
}

/// Coverage matrix recorded by an Oracle calibration run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleCalibrationMatrix {
    /// Cluster topologies exercised by the run.
    pub topology: Vec<String>,
    /// Tenant modes exercised by the run.
    pub tenant: Vec<String>,
    /// Query classes exercised by the run.
    pub class: Vec<String>,
    /// Visibility modes exercised by the run.
    pub visibility: Vec<String>,
}

/// Measured slot shape recorded by an Oracle calibration run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleCalibrationSlot {
    /// CPU cores assigned to one measured slot.
    pub cpu_cores: f64,
    /// Memory bytes assigned to one measured slot.
    pub memory_bytes: u64,
    /// Fraction of capacity available after safety headroom.
    pub headroom: f64,
}

/// Per-class allocation shapes recorded by an Oracle calibration run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleCalibrationClasses {
    /// Interactive-query allocation shape.
    pub interactive: OracleCalibrationClass,
    /// Analytical-query allocation shape.
    pub analytical: OracleCalibrationClass,
}

/// Measured allocation shape for one query class.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleCalibrationClass {
    /// Fraction of measured capacity assigned to the class.
    pub share: f64,
    /// Minimum slots needed to admit the class.
    pub minimum_slots: u64,
}

/// Primitive admission values passed from server boot into Redux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OracleAdmissionTranslation {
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
pub fn load_oracle_admission_translation(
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
pub enum OracleCalibrationStatus {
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
    pub fn validate_complete(&self) -> Result<(), String> {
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
        roles: std::collections::BTreeSet<bifrost_oracle::resources::BifrostRole>,
        scratch_root: Option<PathBuf>,
        volume_roots: Option<bifrost_oracle::resources::BifrostVolumeRoots>,
    ) -> bifrost_oracle::resources::BifrostResourcePolicy {
        let resources = &self.resources;
        bifrost_oracle::resources::BifrostResourcePolicy {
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
    pub fn validate(&self) -> Result<(), ConfigError> {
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
#[must_use]
pub fn binds_overlap(left: SocketAddr, right: SocketAddr) -> bool {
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
    pub const fn to_storage_config(self) -> bifrost_oracle::storage::BifrostStorageConfig {
        bifrost_oracle::storage::BifrostStorageConfig {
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
    bifrost_oracle::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES
}

/// Returns the default for [`ScribeRuntimeConfig::outbox_capacity`].
fn default_outbox_capacity() -> usize {
    SCRIBE_CAPACITY
}

/// Returns the default for [`ScribeRuntimeConfig::outbox_bytes`].
fn default_outbox_bytes() -> usize {
    SCRIBE_BYTES
}

/// Bytes in one megabyte of the megabyte-valued Scribe size settings.
const SCRIBE_MEGABYTE: u64 = 1024 * 1024;

/// Returns the default for [`ScribeRuntimeConfig::shard_count`].
fn default_scribe_shard_count() -> usize {
    bifrost_oracle::scribe::geometry::DEFAULT_SHARD_COUNT
}

/// Returns the default for [`ScribeRuntimeConfig::max_file_retention_time`].
fn default_scribe_max_file_retention_time() -> u64 {
    bifrost_oracle::scribe::geometry::DEFAULT_GENERATION_MAX_AGE.as_secs()
}

/// Returns the immutable V1 event-day hard maximum.
fn default_ingest_time_partitions() -> usize {
    bifrost_oracle::limits::OTLP_WIRE_LIMITS.time_partitions
}

/// Returns the immutable V1 WAL-workspace hard maximum.
fn default_ingest_wal_workspace_bytes() -> usize {
    bifrost_oracle::limits::BIFROST_WAL_WORKSPACE_LIMIT_BYTES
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
    /// tables; see [`BOOT_INVENTORY_FACTS`].
    pub const MIN_OUTBOX_CAPACITY: usize = {
        let (taken, of) = wyrd_runtime::outbox::RESERVED_SHARE;
        (BOOT_INVENTORY_FACTS * of).div_ceil(taken)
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
                BOOT_INVENTORY_FACTS,
            ));
        }
        if self.outbox_bytes == 0 {
            return Err("scribe.outbox_bytes must be at least 1".to_owned());
        }
        if self
            .ingest_request_bytes
            .checked_mul(bifrost_oracle::limits::BIFROST_INGEST_EXPANSION_FACTOR)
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
        use bifrost_oracle::scribe::geometry::{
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
    pub fn ingest_limits(&self) -> bifrost_oracle::limits::IngestLimits {
        bifrost_oracle::limits::IngestLimits {
            max_frame_bytes: self.ingest_request_bytes,
            otlp: bifrost_oracle::limits::OtlpWireLimits {
                request_bytes: self.ingest_request_bytes,
                value_depth: bifrost_oracle::limits::BIFROST_OTLP_VALUE_DEPTH_LIMIT,
                time_partitions: self.ingest_time_partitions,
            },
            wal_workspace_bytes: self.ingest_wal_workspace_bytes,
        }
    }
}

/// A complete schema-v2 calibration profile document in `status`, for tests of
/// calibration policy here and at boot.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn complete_oracle_calibration(status: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolved Scribe defaults equal the shared ingest limits and validate.
    ///
    /// # Panics
    /// Panics when a default differs from its owner.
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
            bifrost_oracle::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES
        );
        assert_eq!(cfg.shard_count, 1);
        assert_eq!(cfg.max_file_size_on_disk, None);
        assert_eq!(cfg.max_file_size_in_memory, None);
        assert_eq!(cfg.max_file_retention_time, 600);
        assert_eq!(cfg.seal_key_early_seal_bytes, None);
        assert_eq!(cfg.seal_key_max_age_secs, None);
        assert_eq!(
            cfg.ingest_limits(),
            bifrost_oracle::limits::IngestLimits::default()
        );
        cfg.validate().expect("resolved defaults must validate");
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
}
