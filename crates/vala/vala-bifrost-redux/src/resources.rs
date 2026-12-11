//! Portable pod resource detection and cross-role Bifrost admission.
//!
//! [`BifrostResourceGovernor`] is the single process-local authority for the
//! memory and disposable scratch resources shared by Scribe, Oracle, Forge,
//! and in-flight Bifrost transport bodies. It owns one shared Bifrost memory
//! cap — the detected process limit minus the configured server headroom,
//! optionally lowered by an operator — and one serialized total of held bytes.
//! Every fallible charge checks `held + new <= cap`; per-holder figures are
//! attribution for diagnostics only, so an idle role holds no share.
//! Detection uses only process-visible operating-system interfaces.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

#[cfg(test)]
use datafusion::config::ConfigOptions;
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::MemoryLimit;
use datafusion::execution::memory_pool::{
    FairSpillPool, MemoryConsumer, MemoryPool, MemoryReservation, TrackConsumersPool,
};
use datafusion::execution::runtime_env::RuntimeEnv;
use num_traits::ToPrimitive;
use rustix::fs::statvfs;
use sysinfo::{MemoryRefreshKind, RefreshKind, System};
use tokio::sync::Notify;
use wyrd_spec::vala::api::QueryClass;

use crate::oracle::session::OracleSessionTemplate;
use crate::oracle::spill::{LazySpillDisk, OracleSpillRuntime, build_query_runtime};
use crate::scan_sizing::{ORACLE_PARTITION_SCAN_BYTES, OraclePartitioning};

/// One mebibyte in bytes.
const MIB: usize = 1024 * 1024;
/// Default and smallest server memory headroom Bifrost never governs.
///
/// Headroom is accounting, not physically reserved RAM: server work outside
/// Bifrost may use any memory Bifrost has not consumed, and this figure only
/// bounds how high the shared Bifrost cap may rise.
pub const DEFAULT_SERVER_MEMORY_MIN_BYTES: usize = 1024 * MIB;
/// Smallest process memory limit any Wyrd pod may run under.
///
/// A hard deployment requirement, enforced when live boot detects the pod's
/// memory: less leaves the Bifrost budget too small for one Oracle query to
/// sort and spill beside the server minimum.
pub const MIN_POD_MEMORY_BYTES: usize = 4 * 1024 * MIB;
/// Filesystem free space that disposable query spill never consumes.
pub const MIN_SCRATCH_FREE_BYTES: u64 = 256 * MIB as u64;
/// Smallest `DataFusion` memory limit an Oracle query is granted, and the fixed
/// envelope of single-cut fragments such as a Scribe hot-tail follower.
///
/// [`oracle_query_memory_limit`] never grants less unless the pod's whole managed budget is smaller. It is a
/// limit, not a reservation; governed bytes are charged only as a query's
/// `DataFusion` consumers grow through the shared memory pool. See
/// [`ORACLE_PARTITION_WORKING_MEMORY_BYTES`] for the smaller quantum that sizes
/// concurrency.
pub const ORACLE_PARTITION_MEMORY_BYTES: usize = 256 * MIB;
/// Memory one Oracle slot unit is *sized* against, in bytes.
///
/// This is a planning quantum, never a charge: no admission path debits it from
/// the shared Bifrost cap. It serves two distinct jobs that happen to want the
/// same number.
///
/// It is a nominal per-partition working set: dividing the Oracle budget by it
/// yields how many slot units this pod can realistically run at once. It never
/// sets partition count or a query's memory limit; see
/// [`oracle_target_partitions`](crate::scan_sizing::oracle_target_partitions) and [`oracle_query_memory_limit`].
///
/// The first governed memory charge happens later and elsewhere: when a query's
/// shared-pool consumer grows through [`GovernedMemoryRoot`].
///
/// It is deliberately far smaller than [`ORACLE_PARTITION_MEMORY_BYTES`], which
/// caps a whole query's memory envelope.
pub const ORACLE_PARTITION_WORKING_MEMORY_BYTES: usize = 32 * MIB;
/// Retry delays for exact-prefix scratch cleanup before fail-stop poisoning.
const SCRATCH_CLEANUP_BACKOFFS: [Duration; 3] = [
    Duration::from_millis(10),
    Duration::from_millis(50),
    Duration::from_millis(250),
];

/// Resolves how many Oracle slot units this node admits concurrently.
///
/// Concurrency is an explicit local capacity decision. It is taken from
/// [`ResourcePlan::oracle_query_slot_limit`] when the deployment configured one,
/// and otherwise from the tighter of this pod's memory and CPU bounds:
///
/// ```text
/// memory units = max(1, Bifrost cap / ORACLE_PARTITION_WORKING_MEMORY_BYTES)
/// CPU units    = max(1, 2 * effective CPU)
/// raw units    = min(memory units, CPU units)
/// ```
///
/// The memory divisor is [`ORACLE_PARTITION_WORKING_MEMORY_BYTES`] — the working
/// set one slot unit is sized for — not [`ORACLE_PARTITION_MEMORY_BYTES`], which
/// is the ceiling a query may grow into. Dividing by the ceiling made
/// concurrency a side effect of per-query generosity: raising the ceiling so one
/// query could use more memory silently reduced how many queries the node would
/// accept. Neither value is debited at admission; a slot unit is concurrency
/// ownership, and governed memory is charged only as a query's pools grow.
///
/// The CPU term restores the documented two-units-per-core default. A slot unit
/// is an admission unit rather than a thread, but a pod that admits far more
/// concurrent queries than it has cores to run them converts latency into queue
/// time inside execution, where no admission signal can see it. Deployments that
/// want a different ratio set an explicit limit.
///
/// Effective CPU is the sole CPU source; there is no separate configured core
/// count to disagree with it.
///
/// This value sizes both leader admission and follower participation, which
/// matters because one node is usually both: it leads its own queries while
/// serving graphs for queries other nodes lead.
///
/// # Errors
///
/// Returns an invalid-plan error when effective CPU is zero, and an overflow
/// error when checked Oracle capacity arithmetic cannot complete.
pub fn oracle_worker_slots(plan: ResourcePlan) -> Result<usize, BifrostResourceError> {
    if let Some(configured) = plan.oracle_query_slot_limit {
        return Ok(configured.max(1));
    }
    if plan.effective_cpu == 0 {
        return Err(BifrostResourceError::InvalidPlan {
            detail: "Oracle slot derivation requires positive effective CPU".to_owned(),
        });
    }
    let memory_units = (plan.managed_memory_bytes / ORACLE_PARTITION_WORKING_MEMORY_BYTES).max(1);
    let cpu_units = plan
        .effective_cpu
        .checked_mul(ORACLE_SLOT_UNITS_PER_CPU)
        .ok_or_else(accounting_overflow)?
        .max(1);
    Ok(memory_units.min(cpu_units))
}

/// Slot units one effective CPU contributes to derived Oracle concurrency.
const ORACLE_SLOT_UNITS_PER_CPU: usize = 2;

/// Immutable pod-local split of Oracle slot units between the two classes.
///
/// The split is the whole local capacity contract:
///
/// ```text
/// total units             = interactive_floor_units + analytical_max_units
/// protected Interactive   = interactive_floor_units
/// maximum Analytical      = analytical_max_units
/// maximum Interactive     = total units
/// ```
///
/// Every query charges one unit on each node it runs on, whatever its class.
/// Analytical work can never enter the protected floor, while Interactive work
/// may borrow whatever Analytical is not using. `analytical_max_units` of zero
/// is a valid state on a single-unit pod; its Analytical admission is refused
/// immediately rather than queued forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OracleClassSplit {
    /// Slot units reserved for Interactive work alone.
    pub interactive_floor_units: u32,
    /// Largest number of slot units Analytical work may hold at once.
    pub analytical_max_units: u32,
}

impl OracleClassSplit {
    /// Derives the default split from a pod's raw local slot units.
    ///
    /// One unit is preserved for Interactive and the remainder becomes the
    /// Analytical maximum, so a single-unit pod runs Interactive work only.
    #[must_use]
    pub fn derive(raw_units: u32) -> Self {
        Self {
            interactive_floor_units: 1,
            analytical_max_units: raw_units.max(1) - 1,
        }
    }

    /// Returns the total slot units this pod admits across both classes.
    #[must_use]
    pub const fn total_units(self) -> u32 {
        self.interactive_floor_units
            .saturating_add(self.analytical_max_units)
    }

    /// Reports whether this pod can ever admit one Analytical query.
    #[must_use]
    pub const fn admits_analytical(self) -> bool {
        self.analytical_max_units > 0
    }
}

/// Bifrost roles whose capabilities a composition issues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BifrostRole {
    /// Durable ingest, WAL, and persistence work.
    Scribe,
    /// Query planning and execution.
    Oracle,
    /// Background compaction and rewrite work.
    Forge,
}

/// Source that supplied one resolved portable resource bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceSource {
    /// Explicit absolute operator override.
    Override,
    /// Host or process-visible operating-system fallback.
    Host,
    /// Filesystem containing the disposable scratch root.
    Filesystem,
    /// Deterministic injected test snapshot.
    Injected,
}

/// Optional absolute caps and active roles used to derive one resource plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BifrostResourcePolicy {
    /// Roles activated in this process.
    pub roles: BTreeSet<BifrostRole>,
    /// Optional absolute process memory ceiling; it may only lower the
    /// detected host memory. Co-located processes sharing one host receive
    /// non-overlapping ceilings here, because host memory alone cannot
    /// assign them disjoint budgets.
    pub process_memory_limit_bytes: Option<usize>,
    /// Optional server headroom; `None` selects
    /// [`DEFAULT_SERVER_MEMORY_MIN_BYTES`], and a value below it is refused.
    pub server_memory_min_bytes: Option<usize>,
    /// Optional lower shared Bifrost memory cap.
    ///
    /// It may only lower the cap below `process limit - server minimum`; a
    /// value above that is an impossible plan and refuses boot.
    pub bifrost_memory_limit_bytes: Option<usize>,
    /// Optional absolute disposable scratch cap; it may only reduce detection.
    pub scratch_limit_bytes: Option<u64>,
    /// Optional effective CPU cap; it may only reduce detection.
    pub effective_cpu: Option<usize>,
    /// Explicit Scribe worker counts; omitted ones derive from effective CPU.
    pub scribe_workers: ScribeWorkerOverrides,
    /// Optional explicit Oracle query slot-unit concurrency limit.
    ///
    /// `None` derives the limit from this pod's own memory and CPU through
    /// [`oracle_worker_slots`]. Unlike the memory and CPU caps this one may
    /// raise as well as reduce the derived value: it is a deliberate capacity
    /// decision by the deployment, not a detected process bound.
    pub oracle_query_slot_limit: Option<usize>,
    /// Optional scanned bytes that earn one Oracle execution partition.
    ///
    /// `None` keeps [`ORACLE_PARTITION_SCAN_BYTES`]; zero is refused. It is a
    /// deployment tuning decision, resolved once into
    /// [`ResourcePlan::oracle_partition_scan_bytes`].
    pub oracle_partition_scan_bytes: Option<u64>,
    /// Server-composed Oracle scratch root.
    ///
    /// Live detection measures the scratch filesystem here, and an Oracle pod
    /// creates its one spill owner beneath it at composition. `None` composes
    /// Oracle without spill: every query runtime has a disabled disk manager,
    /// so an operator that would spill fails instead of writing ungoverned
    /// files. Live detection requires a root.
    pub scratch_root: Option<PathBuf>,
    /// Optional explicit physical roots registered together during live boot.
    pub volume_roots: Option<BifrostVolumeRoots>,
}

/// Immutable process-visible inputs used to calculate a resource plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemResourceSnapshot {
    /// Tightest positive process-visible memory bound.
    pub memory_limit_bytes: usize,
    /// Tightest positive process-visible CPU bound.
    pub effective_cpu: usize,
    /// Total capacity of the scratch filesystem.
    pub scratch_capacity_bytes: u64,
    /// Currently available bytes on the scratch filesystem.
    pub scratch_available_bytes: u64,
    /// Source of the resolved memory bound.
    pub memory_source: ResourceSource,
    /// Source of the resolved CPU bound.
    pub cpu_source: ResourceSource,
}

/// Explicit physical roots registered once during Bifrost boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BifrostVolumeRoots {
    /// Durable Scribe WAL base.
    pub wal: PathBuf,
    /// Durable Scribe staged-member base.
    ///
    /// This namespace is never cleared at boot: the records under it are what
    /// authorized retiring the WAL segments behind their rows.
    pub scribe_stage: PathBuf,
    /// Process-owned Scribe output scratch namespace.
    pub scribe_output_scratch: PathBuf,
}

/// Publishes one closed role-memory lifecycle transition.
fn record_memory_transition(role: &'static str, result: &'static str, current_bytes: usize) {
    metrics::counter!(
        "bifrost_resource_acquisitions_total",
        "role" => role,
        "resource" => "memory",
        "result" => result
    )
    .increment(1);
    metrics::gauge!(
        "bifrost_resource_current_bytes",
        "role" => role,
        "resource" => "memory"
    )
    .set(current_bytes.to_f64().unwrap_or(f64::MAX));
}

/// Emits the four pod-local Oracle capacity gauges from one locked ledger read.
///
/// `memory_limit` is the governed Oracle budget, `memory_used` is Oracle query
/// memory (see [`record_oracle_memory`]), and the slot series are the aggregate
/// slot ledger's limit and occupancy. Labels come from a closed `kind` domain
/// and never carry tenant, query, node, or table identity, and nothing here
/// claims a cluster-wide quota. It is called wherever an Oracle owner is
/// admitted or released, so an Oracle-only pod that never runs the Scribe tick
/// still exports live occupancy. Per-growth reservations and releases call
/// only [`record_oracle_memory`], because the limit and slot series cannot
/// change there.
fn record_oracle_capacity(state: &ResourceState, plan: &ResourcePlan, split: OracleClassSplit) {
    metrics::gauge!("bifrost_oracle_local_bytes", "kind" => "memory_limit")
        .set(plan.managed_memory_bytes.to_f64().unwrap_or(f64::MAX));
    record_oracle_memory(state);
    metrics::gauge!("bifrost_oracle_local_slot_units", "kind" => "limit")
        .set(f64::from(split.total_units()));
    metrics::gauge!("bifrost_oracle_local_slot_units", "kind" => "used")
        .set(f64::from(state.oracle_active_queries()));
}

/// Emits `memory_used`, the one capacity series a query's growth changes.
///
/// The value is Oracle query memory, not pod RAM: governed query bytes plus
/// the infallible bytes `DataFusion` grew past what the root could govern,
/// both read from the same locked state. Because the infallible share is real
/// memory the process holds, `memory_used` may exceed `memory_limit`.
fn record_oracle_memory(state: &ResourceState) {
    record_oracle_memory_used(state.oracle_memory_used());
}

/// Sets `memory_used` to `bytes` read from [`ResourceState::oracle_memory_used`].
///
/// The per-growth pool path reads the value under the state lock and emits it
/// here after releasing that lock, so the metrics registry lookup is never
/// inside the governor's critical section. Two racing growths may set the
/// gauge out of order; the next growth or release corrects it.
fn record_oracle_memory_used(bytes: usize) {
    metrics::gauge!("bifrost_oracle_local_bytes", "kind" => "memory_used")
        .set(bytes.to_f64().unwrap_or(f64::MAX));
}

/// Publishes what [`BifrostResourceGovernor::charge_locked`] records for one
/// charge outcome: `acquired` with the new held bytes, `refused` with the
/// unchanged held bytes on a cap refusal, and nothing for a poison error.
fn record_charge_outcome(
    holder: MemoryHolder,
    charged: &Result<usize, BifrostResourceError>,
    held: usize,
) {
    match charged {
        Ok(next) => record_memory_transition(holder.label(), "acquired", *next),
        Err(BifrostResourceError::Occupied { .. }) => {
            record_memory_transition(holder.label(), "refused", held);
        }
        Err(_) => {}
    }
}

/// Name prefix of the scratch directory one assembly claim merges into.
const CLAIM_SCRATCH_PREFIX: &str = "scribe-claim-";

/// Reports whether one directory name is a scratch directory this capability
/// created and may therefore delete.
///
/// Deletion is gated on the same prefixes creation stamps, so a directory this
/// process does not own — anything else sharing the registered namespace — is
/// never a cleanup or reconciliation target.
fn is_owned_scratch_name(name: &str) -> bool {
    name.starts_with(CLAIM_SCRATCH_PREFIX)
}

/// Clears only process-owned Scribe runtime directories before readiness.
///
/// # Errors
///
/// Returns unavailable when the registered namespace cannot be listed or an
/// exact runtime child cannot be removed and parent-directory fsync confirmed.
fn reconcile_scribe_scratch_namespace(root: &Path) -> Result<(), BifrostResourceError> {
    let entries = fs::read_dir(root).map_err(|error| BifrostResourceError::Unavailable {
        detail: format!("cannot reconcile Scribe scratch namespace: {error}"),
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| BifrostResourceError::Unavailable {
            detail: format!("cannot inspect Scribe scratch namespace entry: {error}"),
        })?;
        let name = entry.file_name();
        if name.to_str().is_some_and(is_owned_scratch_name) {
            retry_scratch_cleanup(|| remove_exact_scratch_prefix(root, &entry.path())).map_err(
                |error| BifrostResourceError::Unavailable {
                    detail: format!("cannot remove retained Scribe scratch namespace: {error}"),
                },
            )?;
        }
    }
    Ok(())
}

/// Scribe output scratch namespace where assembly claims write their Parquet.
///
/// Not capacity-governed: a full device surfaces as the writer's own IO error.
/// Registration clears only claim directories this process family created, so
/// residue from an interrupted claim never outlives a restart.
#[derive(Debug, Clone)]
pub struct ScratchVolume {
    /// Registered Scribe output namespace.
    root: PathBuf,
}

impl ScratchVolume {
    /// Clears retained claim directories and binds the namespace.
    ///
    /// # Errors
    ///
    /// Returns unavailable when the namespace cannot be listed or a retained
    /// claim directory cannot be removed and its parent fsynced.
    pub fn register(root: PathBuf) -> Result<Self, BifrostResourceError> {
        reconcile_scribe_scratch_namespace(&root)?;
        Ok(Self { root })
    }

    /// Creates the exact owned output directory one assembly claim merges into.
    ///
    /// A claim spans several shard generations, so its directory is named after
    /// the claim rather than after any one of them; restart reconciliation then
    /// attributes surviving residue to the publication that was interrupted.
    ///
    /// # Errors
    ///
    /// Returns a typed plan error for an unsafe stream or claim component, or
    /// an unavailable error when the exact owned directory cannot be created.
    pub fn create_scribe_claim(
        &self,
        stream: &str,
        claim: &str,
    ) -> Result<ScribeClaimScratch, BifrostResourceError> {
        let component = safe_scratch_component(stream)?;
        let claim = safe_scratch_component(claim)?;
        let suffix = SCRATCH_NAMESPACE_SEQUENCE.fetch_add(1, AtomicOrdering::Relaxed);
        let path = self.root.join(format!(
            "{CLAIM_SCRATCH_PREFIX}{component}-{claim}-{suffix}"
        ));
        fs::create_dir(&path).map_err(|error| BifrostResourceError::Unavailable {
            detail: format!("cannot create Scribe claim scratch: {error}"),
        })?;
        Ok(ScribeClaimScratch {
            path,
            namespace_root: self.root.clone(),
        })
    }
}

/// Process-local suffix preventing generation-directory collisions.
static SCRATCH_NAMESPACE_SEQUENCE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Validates a stream identity for use as one filesystem path component.
///
/// # Errors
///
/// Returns an invalid-plan error when the identity is empty or contains a
/// character outside the stable ASCII identifier alphabet.
fn safe_scratch_component(stream: &str) -> Result<&str, BifrostResourceError> {
    if stream.is_empty()
        || !stream
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(BifrostResourceError::InvalidPlan {
            detail: "Scribe scratch stream identity is not a safe path component".to_owned(),
        });
    }
    Ok(stream)
}

/// Claim-owned Scribe output directory.
///
/// Dropping it without [`Self::cleanup`] leaves the directory for the next
/// registration's reconciliation to remove.
#[derive(Debug)]
pub struct ScribeClaimScratch {
    /// Exact directory created for this claim.
    path: PathBuf,
    /// Registered parent used to prove cleanup containment and fsync completion.
    namespace_root: PathBuf,
}

impl ScribeClaimScratch {
    /// Returns the exact directory available to the claim writer.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Removes the exact claim directory with bounded retries.
    ///
    /// # Errors
    ///
    /// Returns unavailable after all bounded cleanup attempts fail; the
    /// directory is then left for restart reconciliation.
    pub fn cleanup(self) -> Result<(), BifrostResourceError> {
        retry_scratch_cleanup(|| remove_exact_scratch_prefix(&self.namespace_root, &self.path))
            .map_err(|error| BifrostResourceError::Unavailable {
                detail: format!("Scribe claim scratch cleanup exhausted bounded retries: {error}"),
            })
    }
}

/// Retries one exact cleanup operation at the constitution's bounded delays.
fn retry_scratch_cleanup(mut cleanup: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    let mut final_error = match cleanup() {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    for delay in SCRATCH_CLEANUP_BACKOFFS {
        std::thread::sleep(delay);
        match cleanup() {
            Ok(()) => return Ok(()),
            Err(error) => final_error = error,
        }
    }
    Err(final_error)
}

/// Deletes one proven child directory and fsyncs its registered parent.
fn remove_exact_scratch_prefix(root: &Path, owned: &Path) -> std::io::Result<()> {
    if owned.parent() != Some(root)
        || !owned
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_owned_scratch_name)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "scratch cleanup target escaped its registered namespace",
        ));
    }
    match fs::remove_dir_all(owned) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::File::open(root)?.sync_all()
}

/// Exact immutable capacity calculation shared by boot, telemetry, and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourcePlan {
    /// Detected process memory limit.
    pub memory_limit_bytes: usize,
    /// Effective CPU capacity used for query parallelism.
    pub effective_cpu: usize,
    /// Configured Oracle query slot-unit limit, or `None` to derive from CPU.
    ///
    /// Resolved through [`oracle_worker_slots`] rather than read directly, so
    /// the configured and derived paths cannot diverge.
    pub oracle_query_slot_limit: Option<usize>,
    /// Scanned bytes that earn one Oracle execution partition.
    ///
    /// Read through [`ResourcePlan::oracle_partitioning`], the one owner of
    /// Oracle partition sizing, never directly.
    pub oracle_partition_scan_bytes: u64,
    /// Server headroom the Bifrost cap leaves below the process limit.
    ///
    /// Accounting only: server work has no application cap and may use any
    /// memory Bifrost has not consumed.
    pub server_memory_min_bytes: usize,
    /// The one shared Bifrost memory cap every governed holder charges.
    pub managed_memory_bytes: usize,
    /// Whether this process composes a Scribe capability.
    pub scribe_enabled: bool,
    /// Whether this process composes an Oracle capability.
    pub oracle_enabled: bool,
    /// Whether this process composes a Forge capability.
    pub forge_enabled: bool,
    /// Disposable scratch bytes available after the filesystem floor.
    pub scratch_limit_bytes: u64,
    /// Scribe worker counts: explicit overrides, else derived from
    /// [`Self::effective_cpu`].
    pub scribe_workers: ScribeWorkers,
}

/// Scribe worker counts an operator set explicitly.
///
/// `None` derives the count from the plan's effective CPU, so an omitted
/// setting and an explicit one equal to its default stay distinguishable
/// until the plan resolves them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScribeWorkerOverrides {
    /// Explicit coordination-runtime worker count.
    pub coordination_threads: Option<usize>,
    /// Explicit ingress CPU worker count.
    pub ingress_cpu_threads: Option<usize>,
    /// Explicit persistence CPU worker count.
    pub persistence_cpu_threads: Option<usize>,
}

/// Resolved Scribe worker counts for one process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScribeWorkers {
    /// Coordination-runtime workers hosting the shard owners and loops.
    pub coordination_threads: usize,
    /// Ingress CPU workers for pre-ACK decode, validation, and projection.
    pub ingress_cpu_threads: usize,
    /// Persistence CPU workers for splitting, serialization, and replay.
    pub persistence_cpu_threads: usize,
}

impl ScribeWorkers {
    /// Applies `overrides` over the CPU-derived defaults.
    ///
    /// Coordination defaults to `max(C, 2)`, since each shard owner blocks in
    /// memtable insertion and `COMMIT`. Ingress and persistence split the
    /// budget `B = max(C - 2, 2)`: ingress takes `max(B / 3, 1)` and
    /// persistence the rest, at least one. An explicit ingress count does not
    /// change the persistence default.
    #[must_use]
    pub fn resolve(effective_cpu: usize, overrides: ScribeWorkerOverrides) -> Self {
        let budget = effective_cpu.saturating_sub(2).max(2);
        let ingress = (budget / 3).max(1);
        Self {
            coordination_threads: overrides
                .coordination_threads
                .unwrap_or(effective_cpu.max(2)),
            ingress_cpu_threads: overrides.ingress_cpu_threads.unwrap_or(ingress),
            persistence_cpu_threads: overrides
                .persistence_cpu_threads
                .unwrap_or(budget.saturating_sub(ingress).max(1)),
        }
    }
}

/// Portable source selected for each resolved resource dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedResourceSources {
    /// Source of the memory bound after applying any reducing override.
    pub memory: ResourceSource,
    /// Source of the effective CPU bound after applying any reducing override.
    pub cpu: ResourceSource,
    /// Source of the disposable scratch bound after applying any reducing override.
    pub scratch: ResourceSource,
}

/// Typed failure from portable resource detection or checked accounting.
#[derive(Debug, thiserror::Error)]
pub enum BifrostResourceError {
    /// No safe positive bound could be resolved for a required resource.
    #[error("Bifrost resource is unavailable: {detail}")]
    Unavailable {
        /// Bounded operator-facing reason.
        detail: String,
    },
    /// A configured or derived resource plan violates the minimum floors.
    #[error("Bifrost resource plan is invalid: {detail}")]
    InvalidPlan {
        /// Exact failed calculation.
        detail: String,
    },
    /// A live request cannot fit without violating another owner's capacity.
    #[error("Bifrost resource capacity is occupied: {detail}")]
    Occupied {
        /// Exact bounded capacity reason.
        detail: String,
    },
    /// Shared accounting no longer has a trustworthy ownership state.
    #[error("Bifrost resource accounting is poisoned: {detail}")]
    Poisoned {
        /// First observed accounting failure.
        detail: String,
    },
}

/// Closed first-failure reason for process-wide resource health.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BifrostResourcePoisonReason {
    /// Exact counter ownership diverged or underflowed.
    Accounting = 1,
    /// A physical-volume observation contradicted retained ownership.
    Volume = 2,
    /// An invariant-bearing runtime owner survived its finalizer.
    RuntimeOwner = 3,
}

/// Cloneable process lifecycle signal shared by synchronous RAII owners.
#[derive(Debug, Clone)]
pub struct BifrostResourceHealth {
    /// Zero while healthy, otherwise the first closed poison reason.
    state: Arc<AtomicU8>,
    /// Wakeup for the single supervised lifecycle future.
    notify: Arc<Notify>,
}

impl Default for BifrostResourceHealth {
    fn default() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(0)),
            notify: Arc::new(Notify::new()),
        }
    }
}

impl BifrostResourceHealth {
    /// Records only the first poison reason and wakes the process supervisor.
    pub fn poison(&self, reason: BifrostResourcePoisonReason) {
        if self
            .state
            .compare_exchange(
                0,
                reason as u8,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            )
            .is_ok()
        {
            let reason_label = match reason {
                BifrostResourcePoisonReason::Accounting => "accounting",
                BifrostResourcePoisonReason::Volume => "volume",
                BifrostResourcePoisonReason::RuntimeOwner => "runtime_owner",
            };
            metrics::counter!(
                "bifrost_resource_poisons_total",
                "resource" => "root",
                "reason" => reason_label
            )
            .increment(1);
            // ERROR because this is terminal: the supervised health watcher
            // observes it and ends the serving process. A metric alone leaves
            // an operator with a server that stopped and no log saying why.
            tracing::error!(
                reason = reason_label,
                "Bifrost resource accounting poisoned; this wyrd-server process will terminate"
            );
            self.notify.notify_waiters();
        }
    }

    /// Returns the first closed poison reason, or `None` while healthy.
    #[must_use]
    pub fn reason(&self) -> Option<BifrostResourcePoisonReason> {
        match self.state.load(AtomicOrdering::Acquire) {
            1 => Some(BifrostResourcePoisonReason::Accounting),
            2 => Some(BifrostResourcePoisonReason::Volume),
            3 => Some(BifrostResourcePoisonReason::RuntimeOwner),
            _ => None,
        }
    }

    /// Waits until the first poison and returns its stable lifecycle error.
    ///
    /// # Errors
    ///
    /// Always returns [`BifrostResourceError::Poisoned`] after notification;
    /// the async result shape lets application supervision treat it as a
    /// terminal role future without a second signaling mechanism.
    pub async fn wait_for_poison(&self) -> Result<(), BifrostResourceError> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register before sampling the reason. `notify_waiters` reaches only
            // already-registered waiters and `notified()` does not register until
            // first polled, so a poison published between the sample and the await
            // would otherwise be dropped and this watcher would sleep through the
            // fail-closed signal it exists to observe.
            notified.as_mut().enable();
            if let Some(reason) = self.reason() {
                return Err(BifrostResourceError::Poisoned {
                    detail: format!("resource health entered {reason:?}"),
                });
            }
            notified.await;
        }
    }
}

/// Point-in-time live resource ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceSnapshot {
    /// Immutable boot calculation.
    pub plan: ResourcePlan,
    /// Every byte currently charged against the shared cap, including
    /// infallible headroom.
    pub governed_memory_used_bytes: usize,
    /// Bytes Scribe currently holds (attribution only).
    pub scribe_memory_used_bytes: usize,
    /// Bytes Oracle currently holds (attribution only).
    pub oracle_memory_used_bytes: usize,
    /// Bytes Forge rewrites currently hold (attribution only).
    pub forge_memory_used_bytes: usize,
    /// Encoded transport-body bytes currently held (attribution only).
    pub transport_memory_used_bytes: usize,
    /// Aggregate number of live Oracle query owners.
    pub oracle_active_queries: u32,
    /// Live interactive Oracle query owners.
    pub oracle_interactive_queries: u32,
    /// Live analytical Oracle query owners.
    pub oracle_analytical_queries: u32,
    /// Aggregate memory retained specifically by Oracle query owners.
    pub oracle_query_memory_used_bytes: usize,
    /// Bytes `DataFusion`'s infallible growth path holds above the shared cap.
    ///
    /// These are real, retained bytes accounted as server headroom rather than
    /// governed capacity. They count toward the held total, so they suppress
    /// later fallible growth until the owning consumer shrinks or drops.
    pub infallible_headroom_bytes: usize,
    /// Whether at least one Oracle query owner is active.
    pub oracle_query_active: bool,
}

/// Closed Scribe lifecycle attribution attached to one root-owned memory lease.
pub(crate) type ScribeMemoryCategory = crate::scribe::memory::MemoryCategory;

/// One checked Scribe memory request admitted by the process root.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScribeMemoryRequest {
    /// Exact bytes that become owned on successful admission.
    pub bytes: usize,
    /// Lifecycle category charged by this owner.
    pub category: ScribeMemoryCategory,
    /// Optional bounded shard attribution.
    pub shard: Option<usize>,
}

/// Closed Scribe attribution exported only for production-equivalent tests.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceAttributionSnapshot {
    /// Exact category totals indexed by [`ScribeMemoryCategory`] discriminant.
    pub category_bytes: [usize; crate::scribe::memory::MEMORY_CATEGORY_COUNT],
    /// Exact shard totals for shards that currently own bytes.
    pub shard_bytes: BTreeMap<usize, usize>,
}

/// One complete Oracle query request.
///
/// Every query charges exactly one slot unit on the node that admits it, so
/// the request carries no demand of its own: its class selects which capacity
/// rules apply, and the partitions its physical plan was built with shape the
/// grant's sessions, so execution runs the plan's own shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OracleResourceRequest {
    /// Scheduling class whose protected-capacity rules apply to the query.
    pub query_class: QueryClass,
    /// Target partitions the query's retained plan was built with.
    pub target_partitions: usize,
}

impl OracleResourceRequest {
    /// Builds the admission request for one query of `query_class` planned at
    /// `target_partitions`.
    #[must_use]
    pub fn for_class(query_class: QueryClass, target_partitions: usize) -> Self {
        Self {
            query_class,
            target_partitions,
        }
    }
}

/// Closed holders whose bytes the shared cap attributes for diagnostics.
///
/// Attribution never partitions capacity: every holder charges the same total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemoryHolder {
    /// Scribe ingress, memtable, and staged leases.
    Scribe = 0,
    /// Oracle metadata owners and query `DataFusion` consumers.
    Oracle = 1,
    /// Forge rewrite `DataFusion` consumers.
    Forge = 2,
    /// Encoded HTTP and gRPC transport bodies.
    Transport = 3,
    /// Synchronous streaming bulk-load IPC, batch queue, and writer buffers.
    Bulk = 4,
}

/// Number of [`MemoryHolder`] attribution slots.
const MEMORY_HOLDER_COUNT: usize = 5;

impl MemoryHolder {
    /// Returns the closed metric label for this holder.
    const fn label(self) -> &'static str {
        match self {
            Self::Scribe => "scribe",
            Self::Oracle => "oracle",
            Self::Forge => "forge",
            Self::Transport => "transport",
            Self::Bulk => "bulk",
        }
    }
}

#[derive(Debug)]
struct ResourceState {
    /// This root's one charge on the process memory ledger, always equal to
    /// [`Self::governed_total`], attributed to one settled Bifrost operation
    /// so the process workload manager counts it once as Bifrost usage, and
    /// as Bifrost demand while it holds bytes.
    process_charge: wyrd_runtime::resources::ByteCharge,
    /// Held bytes attributed to each [`MemoryHolder`].
    held_bytes: [usize; MEMORY_HOLDER_COUNT],
    /// Governed capacity reserved for the shared [`DecodeBufferDepot`] while
    /// active (`0` while suspended, trimmed, or dropped).
    decode_depot_reserved_bytes: usize,
    /// Infallible `DataFusion` overshoot above the cap, released on shrink.
    infallible_headroom_bytes: usize,
    /// Live Interactive queries; each holds one local slot unit.
    oracle_interactive_queries: u32,
    /// Live Analytical queries and follower graphs; each holds one slot unit.
    oracle_analytical_queries: u32,
    oracle_query_memory_used_bytes: usize,
    scribe_category_bytes: [usize; crate::scribe::memory::MEMORY_CATEGORY_COUNT],
    scribe_shard_bytes: BTreeMap<usize, usize>,
    /// Advances only when Oracle slot units return to the ledger.
    ///
    /// Oracle admission refuses on slots alone, so its waiters follow this
    /// epoch and are not woken by query-memory grows and shrinks.
    oracle_capacity_epoch: u64,
    poisoned: bool,
}

impl ResourceState {
    /// An empty ledger whose charges are also promised from `process`'s
    /// memory ledger and attributed there to Bifrost work.
    fn charging(process: &wyrd_runtime::resources::ProcessResources) -> Self {
        let mut process_charge = process.memory().empty_charge();
        // The operation settles at once: the charge keeps its attribution,
        // so Bifrost demands a share exactly while it holds governed bytes.
        process_charge.attribute(&process.workloads().begin(
            wyrd_runtime::resources::Workload::Bifrost,
            None,
            None,
        ));
        Self {
            process_charge,
            held_bytes: [0; MEMORY_HOLDER_COUNT],
            decode_depot_reserved_bytes: 0,
            infallible_headroom_bytes: 0,
            oracle_interactive_queries: 0,
            oracle_analytical_queries: 0,
            oracle_query_memory_used_bytes: 0,
            scribe_category_bytes: [0; crate::scribe::memory::MEMORY_CATEGORY_COUNT],
            scribe_shard_bytes: BTreeMap::new(),
            oracle_capacity_epoch: 0,
            poisoned: false,
        }
    }

    /// Returns the live Oracle slot units: one per query of either class.
    const fn oracle_active_queries(&self) -> u32 {
        self.oracle_interactive_queries
            .saturating_add(self.oracle_analytical_queries)
    }

    /// Returns Oracle query memory: governed query bytes plus infallible
    /// headroom, the value the `memory_used` gauge reports.
    const fn oracle_memory_used(&self) -> usize {
        self.oracle_query_memory_used_bytes
            .saturating_add(self.infallible_headroom_bytes)
    }

    /// Returns bytes held by one holder.
    const fn held(&self, holder: MemoryHolder) -> usize {
        self.held_bytes[holder as usize]
    }

    /// Returns every byte charged against the shared cap, headroom included.
    ///
    /// Each component is individually bounded by the cap or by recorded
    /// infallible growth, so the saturating sum only saturates on a ledger the
    /// reconciliation check already rejects.
    fn governed_total(&self) -> usize {
        self.held_bytes.iter().fold(
            self.infallible_headroom_bytes
                .saturating_add(self.decode_depot_reserved_bytes),
            |total, bytes| total.saturating_add(*bytes),
        )
    }
}

/// Single concrete process-local owner for Bifrost memory and scratch.
///
/// This root ledger is crate-private by design. External production and
/// production-equivalent callers reach it only through the narrow role
/// capabilities issued by [`BifrostRuntimeResources::compose_roles`], so no
/// caller outside this module can construct or clone a sibling root.
#[derive(Debug, Clone)]
pub(crate) struct BifrostResourceGovernor {
    inner: Arc<ResourceGovernorInner>,
}

/// Complete process-local Bifrost resource composition.
///
/// This is the sole production-equivalent bootstrap for Scribe, Oracle, and
/// Forge. Live detection and deterministic test observations converge here so
/// every role derives its accounting handles from one root governor.
#[derive(Debug, Clone)]
pub struct BifrostRuntimeResources {
    /// Root authority for process memory and disposable scratch ownership.
    governor: BifrostResourceGovernor,
    /// Process-wide encoded transport-body admission charging the shared cap.
    transport: crate::gate::limits::BifrostTransportAdmission,
    /// Registered Scribe stage and output roots, present on live boot.
    volumes: Option<BifrostVolumeRoots>,
    /// The one `DataFusion` memory pool every Oracle, Forge, and Scribe
    /// follower consumer on this pod grows through.
    memory_root: Arc<GovernedMemoryRoot>,
    /// The pod's one Oracle spill owner, present on an Oracle pod with a
    /// scratch root; every Oracle grant's runtime spills beneath it.
    oracle_spill: Option<Arc<OracleSpillRuntime>>,
}

impl BifrostRuntimeResources {
    /// Returns the sole process resource-health lifecycle signal.
    #[must_use]
    pub fn health(&self) -> BifrostResourceHealth {
        self.governor.inner.health.clone()
    }
    /// Detects process-visible resources and constructs the shared role graph.
    ///
    /// The transport message maximum is the default ingest request ceiling.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError`] when detection or checked root-policy
    /// validation fails.
    pub fn detect(policy: BifrostResourcePolicy) -> Result<Self, BifrostResourceError> {
        Self::detect_with_transport_message_limit(
            policy,
            crate::gate::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES,
        )
    }

    /// Detects resources while freezing an operator-selected transport message maximum.
    ///
    /// Refuses a pod whose memory budget, the detected memory lowered by any
    /// process ceiling, is below [`MIN_POD_MEMORY_BYTES`], the hard
    /// deployment floor for any Wyrd pod.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::InvalidPlan`] when the policy names no
    /// scratch root or the pod memory budget is below
    /// [`MIN_POD_MEMORY_BYTES`], and [`BifrostResourceError`]
    /// when detection, root-policy validation, or the selected
    /// message-to-aggregate relationship is invalid.
    pub fn detect_with_transport_message_limit(
        policy: BifrostResourcePolicy,
        transport_message_limit_bytes: usize,
    ) -> Result<Self, BifrostResourceError> {
        let fallback_memory = policy.process_memory_limit_bytes;
        let scratch_root =
            policy
                .scratch_root
                .as_deref()
                .ok_or_else(|| BifrostResourceError::InvalidPlan {
                    detail: "live resource detection requires a scratch root".to_owned(),
                })?;
        let snapshot = detect_snapshot(scratch_root, fallback_memory)?;
        // The floor is on the assigned budget, which a ceiling may lower.
        require_pod_memory_floor(
            policy
                .process_memory_limit_bytes
                .map_or(snapshot.memory_limit_bytes, |ceiling| {
                    ceiling.min(snapshot.memory_limit_bytes)
                }),
        )?;
        Self::from_snapshot_with_transport_message_limit(
            snapshot,
            policy,
            transport_message_limit_bytes,
        )
    }

    /// Constructs the shared role graph from a complete resource observation.
    ///
    /// The injected path runs exactly the same policy and role-composition
    /// stage as live boot; callers may vary observations but cannot request a
    /// derived grant or construct a sibling governor.
    ///
    /// The transport message maximum is the default ingest request ceiling.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError`] when the observation cannot satisfy the
    /// checked root policy.
    pub fn from_snapshot(
        snapshot: SystemResourceSnapshot,
        policy: BifrostResourcePolicy,
    ) -> Result<Self, BifrostResourceError> {
        Self::from_snapshot_with_transport_message_limit(
            snapshot,
            policy,
            crate::gate::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES,
        )
    }

    /// Constructs the shared graph with an operator-selected message maximum.
    ///
    /// An Oracle pod with a scratch root also creates its one
    /// [`OracleSpillRuntime`] here, which clears stale children of a previous
    /// process beneath that root.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError`] when the observation, root policy, or
    /// selected message-to-aggregate relationship is invalid, and
    /// [`BifrostResourceError::Unavailable`] when the Oracle spill directory
    /// cannot be prepared.
    pub fn from_snapshot_with_transport_message_limit(
        snapshot: SystemResourceSnapshot,
        mut policy: BifrostResourcePolicy,
        transport_message_limit_bytes: usize,
    ) -> Result<Self, BifrostResourceError> {
        let volumes = policy.volume_roots.clone();
        if let Some(roots) = &volumes {
            ScratchVolume::register(roots.scribe_output_scratch.clone())?;
        }
        let scratch_root = policy.scratch_root.take();
        let root = BifrostResourceGovernor::from_snapshot(snapshot, policy)?;
        let oracle_spill = match scratch_root {
            Some(scratch_root) if root.plan().oracle_enabled => Some(Arc::new(
                OracleSpillRuntime::new(&scratch_root, root.inner.process.scratch().clone())
                    .map_err(|error| BifrostResourceError::Unavailable {
                        detail: error.to_string(),
                    })?,
            )),
            _ => None,
        };
        let transport = crate::gate::limits::BifrostTransportAdmission::new(
            root.clone(),
            transport_message_limit_bytes,
        )?;
        Ok(Self {
            transport,
            memory_root: Arc::new(GovernedMemoryRoot::new(root.clone())),
            governor: root,
            volumes,
            oracle_spill,
        })
    }

    /// Composes role capabilities from one deterministic injected observation.
    ///
    /// Inline unit tests elsewhere in this crate need a live capability without
    /// restating a policy literal. This helper only supplies raw observations:
    /// it runs the same [`Self::from_snapshot`] policy stage and the same
    /// [`Self::compose_roles`] operation production boot runs, so no test can
    /// request a derived grant or build a sibling root through it.
    ///
    /// `memory_limit_bytes` is the shared Bifrost cap the test wants; the
    /// injected process observation adds the default server headroom to it.
    ///
    /// # Panics
    ///
    /// Panics when the supplied observation cannot satisfy the policy, which in
    /// a unit test is an authoring error rather than a runtime condition.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub(crate) fn composed_for_test(
        memory_limit_bytes: usize,
        scratch_limit_bytes: u64,
        roles: impl IntoIterator<Item = BifrostRole>,
    ) -> BifrostRoleResources {
        let roles: BTreeSet<BifrostRole> = roles.into_iter().collect();
        let scratch_available_bytes = scratch_limit_bytes
            .checked_add(MIN_SCRATCH_FREE_BYTES)
            .expect("injected scratch observation must not overflow");
        Self::from_snapshot(
            SystemResourceSnapshot {
                memory_limit_bytes: memory_limit_bytes
                    .checked_add(DEFAULT_SERVER_MEMORY_MIN_BYTES)
                    .expect("injected memory observation must not overflow"),
                effective_cpu: 4,
                scratch_capacity_bytes: scratch_available_bytes,
                scratch_available_bytes,
                memory_source: ResourceSource::Injected,
                cpu_source: ResourceSource::Injected,
            },
            BifrostResourcePolicy {
                roles,
                process_memory_limit_bytes: None,
                server_memory_min_bytes: None,
                bifrost_memory_limit_bytes: None,
                scratch_limit_bytes: Some(scratch_limit_bytes),
                effective_cpu: None,
                scribe_workers: ScribeWorkerOverrides::default(),
                oracle_query_slot_limit: None,
                oracle_partition_scan_bytes: None,
                scratch_root: None,
                volume_roots: None,
            },
        )
        .expect("injected observation must satisfy the resource policy")
        .compose_roles()
        .expect("composed roles must be issued from an unpoisoned root")
    }

    /// Issues every enabled role capability from this one retained root.
    ///
    /// This is the sole composition operation for live boot, test servers,
    /// cluster nodes, journeys, Forge fixtures, and benchmarks. Callers select
    /// roles, paths, and observations; they never derive a grant, clone the
    /// root ledger, or build a generic process-equivalent pool.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when the root ledger cannot
    /// be inspected while determining which capabilities are enabled.
    pub fn compose_roles(&self) -> Result<BifrostRoleResources, BifrostResourceError> {
        let plan = self.governor.plan();
        let scribe = plan.scribe_enabled.then(|| ScribeResources {
            governor: self.governor.clone(),
            volumes: self.volumes.clone(),
            memory_root: Arc::clone(&self.memory_root),
            variant_layouts: Arc::default(),
        });
        Ok(BifrostRoleResources {
            scribe,
            oracle: plan.oracle_enabled.then(|| OracleResources {
                governor: self.governor.clone(),
                memory_root: Arc::clone(&self.memory_root),
                spill: self.oracle_spill.clone(),
                #[cfg(feature = "test-support")]
                memory_hold: Arc::new(OracleQueryMemoryHold::default()),
            }),
            forge: plan.forge_enabled.then(|| ForgeResources {
                memory_root: Arc::clone(&self.memory_root),
                scratch: self.governor.inner.process.scratch().clone(),
                workloads: self.governor.inner.process.workloads().clone(),
            }),
            governor: self.governor.clone(),
            transport: self.transport.clone(),
            memory_root: Arc::clone(&self.memory_root),
        })
    }

    /// Returns the immutable checked resource plan.
    #[must_use]
    pub fn plan(&self) -> ResourcePlan {
        self.governor.plan()
    }

    /// The process memory and scratch ledgers this root also charges, for
    /// the server to compose its other capabilities from.
    #[must_use]
    pub fn process(&self) -> wyrd_runtime::resources::ProcessResources {
        self.governor.inner.process.clone()
    }

    /// Returns the resolved source for every resource dimension.
    #[must_use]
    pub fn sources(&self) -> ResolvedResourceSources {
        self.governor.sources()
    }

    /// Reports whether a composition references this exact process owner.
    ///
    /// This supports lifecycle inspection without exposing the allocator's
    /// internal synchronization or permitting construction of a second root.
    #[must_use]
    pub fn shares_root_with(&self, other: &BifrostRoleResources) -> bool {
        Arc::ptr_eq(&self.governor.inner, &other.governor.inner)
    }
}

/// Enabled narrow role capabilities issued from one composition operation.
///
/// The result retains only the capabilities the checked policy activated. It
/// deliberately exposes no raw-root accessor and no generic pool factory, so a
/// production-equivalent caller cannot construct or clone a sibling root.
#[derive(Debug, Clone)]
pub struct BifrostRoleResources {
    scribe: Option<ScribeResources>,
    oracle: Option<OracleResources>,
    /// Forge capability, present only when the policy activated Forge; its
    /// rewrites charge the same governor as Scribe and Oracle.
    forge: Option<ForgeResources>,
    governor: BifrostResourceGovernor,
    /// Process-wide encoded body owner shared by HTTP and tonic surfaces.
    transport: crate::gate::limits::BifrostTransportAdmission,
    /// Shared Bifrost memory root used by bulk-load memory pool views.
    memory_root: Arc<GovernedMemoryRoot>,
}

impl BifrostRoleResources {
    /// Returns the sole process resource-health lifecycle signal.
    #[must_use]
    pub fn health(&self) -> BifrostResourceHealth {
        self.governor.inner.health.clone()
    }
    /// Returns the shared byte-weighted encoded-body admission handle.
    #[must_use]
    pub fn transport_admission(&self) -> crate::gate::limits::BifrostTransportAdmission {
        self.transport.clone()
    }
    /// Issues a shared `DataFusion` [`MemoryPool`] view for bulk ingest over
    /// the process-wide Bifrost memory root.
    #[must_use]
    pub fn bulk_memory_pool(&self) -> Arc<dyn MemoryPool> {
        self.memory_root.query_view(
            MemoryHolder::Bulk,
            self.memory_root.limit_bytes(),
            &Arc::new(AtomicUsize::new(0)),
        )
    }
    /// Returns the Scribe capability when the role is enabled.
    #[must_use]
    pub fn scribe(&self) -> Option<ScribeResources> {
        self.scribe.clone()
    }

    /// Returns the Oracle capability when the role is enabled.
    #[must_use]
    pub fn oracle(&self) -> Option<OracleResources> {
        self.oracle.clone()
    }

    /// Returns the Forge capability when the role is enabled.
    #[must_use]
    pub fn forge(&self) -> Option<ForgeResources> {
        self.forge.clone()
    }

    /// Returns the immutable checked plan shared by every issued capability.
    #[must_use]
    pub fn plan(&self) -> ResourcePlan {
        self.governor.plan()
    }

    /// The process memory and scratch ledgers every issued capability also
    /// charges, for the server to compose its other capabilities from.
    #[must_use]
    pub fn process(&self) -> wyrd_runtime::resources::ProcessResources {
        self.governor.inner.process.clone()
    }

    /// Returns which observation source resolved each bound in this plan.
    ///
    /// Owner-inspection journeys assert that an injected test observation and a
    /// live detection reach the same composition through the same policy stage,
    /// which requires reading the resolved sources from the composition itself.
    #[must_use]
    pub fn sources(&self) -> ResolvedResourceSources {
        self.governor.sources()
    }

    /// Captures exact live ownership across every role sharing this root.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when a trustworthy live
    /// snapshot is unavailable.
    pub fn snapshot(&self) -> Result<ResourceSnapshot, BifrostResourceError> {
        self.governor.snapshot()
    }
}

/// Protected Scribe memory capability backed by the shared process root.
#[derive(Debug, Clone)]
pub struct ScribeResources {
    governor: BifrostResourceGovernor,
    /// Registered Scribe stage and output roots, present on live boot.
    volumes: Option<BifrostVolumeRoots>,
    /// The pod's one governed pool, which live-tail followers grow through.
    ///
    /// A follower charges only the bytes its `DataFusion` consumers actually
    /// hold. It is query execution, so those bytes are attributed to the
    /// query holder like every other query view, leaving Scribe attribution
    /// to its categorized ingest and memtable leases. The leader stream that
    /// dispatched it owns its lifetime, so it takes no slot or permit here.
    memory_root: Arc<GovernedMemoryRoot>,
    /// Process-local advisory Variant layouts learned by this process's claims.
    ///
    /// Shared by every clone, so the claim lane that learns a layout and the
    /// shards that open later generations see one cache.
    variant_layouts: Arc<crate::scribe::layout_cache::VariantLayoutCache>,
}

impl ScribeResources {
    /// The process workload manager whose CPU lanes Scribe's CPU pools
    /// run their jobs on, and a remote fragment the server executes for a
    /// verified tenant polls on.
    #[must_use]
    pub fn workloads(&self) -> &wyrd_runtime::resources::WorkloadManager {
        self.governor.inner.process.workloads()
    }

    /// Returns the process's advisory cache of learned Variant layouts.
    pub(crate) fn variant_layouts(&self) -> &Arc<crate::scribe::layout_cache::VariantLayoutCache> {
        &self.variant_layouts
    }

    /// Returns the pod's effective CPU count from its checked resource plan.
    ///
    /// Persistence sizes its claim-merge lane by it, so concurrent merges never
    /// ask for more threads than the pod's CPU quota grants.
    #[must_use]
    pub(crate) fn effective_cpu(&self) -> usize {
        self.governor.plan().effective_cpu
    }

    /// Returns the Scribe worker counts this pod's plan resolved.
    #[must_use]
    pub(crate) fn scribe_workers(&self) -> ScribeWorkers {
        self.governor.plan().scribe_workers
    }

    /// Returns this pod's Oracle partition sizing, the same one its Oracle
    /// leaders plan with.
    ///
    /// A live follower deals its memtable batches by it, so a fragment's
    /// partitions follow the same bytes-per-partition as the query that
    /// dispatched it.
    #[must_use]
    pub fn oracle_partitioning(&self) -> OraclePartitioning {
        self.governor.plan().oracle_partitioning()
    }

    /// Returns the pod's shared, pool-governed cross-query Vortex decode buffer
    /// depot (`managed_memory_bytes / 32`), shared with Oracle hot scans and
    /// trimmed automatically under memory pressure.
    #[must_use]
    pub fn decode_depot(&self) -> DecodeBufferDepot {
        self.governor.decode_depot()
    }

    /// Builds an isolated Scribe capability over a production-floor test root.
    ///
    /// Writer and assembly tests charge their materialized buffers against it.
    ///
    /// # Panics
    ///
    /// Panics when the fixed test root does not compose a Scribe role, which
    /// would mean the production resource plan regressed.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        BifrostRuntimeResources::composed_for_test(
            768 * MIB,
            512 * MIB as u64,
            [BifrostRole::Scribe],
        )
        .scribe()
        .expect("test root composes a Scribe capability")
    }

    /// Returns the shared process resource-health lifecycle signal.
    #[must_use]
    pub fn health(&self) -> BifrostResourceHealth {
        self.governor.inner.health.clone()
    }
    /// Issues the governed execution for one Scribe-role physical follower.
    ///
    /// The runtime holds no bytes and no concurrency slot when issued. Its
    /// pool is a private view over the pod's one governed pool: each
    /// reservation charges the shared Bifrost cap as it grows, is refused only
    /// when the shared cap or `ceiling_bytes` would be exceeded, and returns
    /// its bytes on shrink or drop. It never spills, because a Scribe node
    /// owns no Oracle spill directory. The peer's response stream owns the
    /// runtime, so closing the leader's stream drops the work and its bytes.
    ///
    /// Its session runs [`OraclePartitioning::target_partitions`] for fully
    /// local input: a Scribe follower reads only its own memtable and staged
    /// runs.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::InvalidPlan`] when the pod plan has no
    /// CPU, and [`BifrostResourceError::Unavailable`] when `DataFusion` cannot
    /// build the runtime.
    pub fn follower_execution(
        &self,
        ceiling_bytes: usize,
    ) -> Result<OracleExecution, BifrostResourceError> {
        let target_partitions = self.oracle_partitioning().target_partitions(1.0)?;
        let memory_pool = self.memory_root.query_view(
            MemoryHolder::Oracle,
            ceiling_bytes,
            &Arc::new(AtomicUsize::new(0)),
        );
        OracleExecution::issue(None, memory_pool, ceiling_bytes, target_partitions, 0)
    }

    /// Bytes one Scribe memory category holds now.
    ///
    /// # Panics
    ///
    /// Panics when the root state lock is poisoned, as every root reader does.
    pub(crate) fn category_bytes(&self, category: crate::scribe::memory::MemoryCategory) -> usize {
        self.governor
            .inner
            .state
            .lock()
            .expect("Scribe root state lock")
            .scribe_category_bytes[category as usize]
    }

    /// Captures the Scribe-compatible projection of authoritative root state.
    pub(crate) fn memory_snapshot(&self) -> crate::scribe::memory::MemorySnapshot {
        let state = self
            .governor
            .inner
            .state
            .lock()
            .expect("Scribe root state lock");
        let plan = self.governor.plan();
        crate::scribe::memory::MemorySnapshot {
            pod_limit_bytes: plan.memory_limit_bytes,
            bifrost_limit_bytes: plan.managed_memory_bytes,
            bifrost_total_bytes: state.governed_total(),
            scribe_total_bytes: state.held(MemoryHolder::Scribe),
            scribe_limit_bytes: self.limit_bytes(),
            oracle_total_bytes: state.held(MemoryHolder::Oracle),
            oracle_limit_bytes: plan.managed_memory_bytes,
            categories: state.scribe_category_bytes,
            process_used_bytes: usize::try_from(self.governor.inner.process.memory().used())
                .unwrap_or(usize::MAX),
            process_limit_bytes: usize::try_from(self.governor.inner.process.memory().limit())
                .unwrap_or(usize::MAX),
            ingress_occupancy_bytes: state.held(MemoryHolder::Scribe),
            ingress_limit_bytes: self.ingress_limit_bytes(),
            ingress_high_water_bytes: 0,
            ingress_low_water_bytes: 0,
        }
    }

    /// Returns root-attributed bytes for each of `shard_count` shards.
    ///
    /// # Panics
    ///
    /// Panics when the root state lock is poisoned.
    #[must_use]
    pub(crate) fn shard_snapshot(&self, shard_count: usize) -> Vec<usize> {
        let state = self
            .governor
            .inner
            .state
            .lock()
            .expect("Scribe root state lock");
        (0..shard_count)
            .map(|shard| {
                state
                    .scribe_shard_bytes
                    .get(&shard)
                    .copied()
                    .unwrap_or_default()
            })
            .collect()
    }

    /// Emits only the root-owned closed resource gauge family.
    pub(crate) fn emit_root_resource_gauges(&self) {
        if let Err(error) = self.governor.emit_metrics() {
            tracing::error!(%error, "Scribe root resource gauges unavailable");
        }
    }

    /// Poisons the sole root after an ownership invariant failure.
    pub(crate) fn poison(&self) {
        self.governor.poison("Scribe ownership invariant failed");
    }

    /// Reports whether the sole root has entered fail-stop health.
    #[must_use]
    pub(crate) fn is_poisoned(&self) -> bool {
        self.governor.inner.health.reason().is_some()
    }

    /// Captures reconciled attribution for focused owner rollback tests.
    #[cfg(test)]
    pub(crate) fn accounting_snapshot_for_test(&self) -> ResourceAttributionSnapshot {
        let state = self
            .governor
            .inner
            .state
            .lock()
            .expect("test root state lock");
        ResourceAttributionSnapshot {
            category_bytes: state.scribe_category_bytes,
            shard_bytes: state.scribe_shard_bytes.clone(),
        }
    }

    /// Exercises ordinary ingress refusal after test-owned poison.
    #[cfg(test)]
    pub(crate) fn try_reserve(
        &self,
        category: ScribeMemoryCategory,
        bytes: usize,
    ) -> Result<ScribeMemoryLease, crate::contracts::ScribeError> {
        self.try_reserve_ingress(category, bytes)
    }

    /// Reports whether capabilities outside Bifrost hold process memory and
    /// the process ledger has no room left for `bytes`: a Scribe pressure
    /// seal cannot relieve memory other capabilities hold.
    #[must_use]
    pub(crate) fn process_memory_exhausted(&self, bytes: usize) -> bool {
        let process = self.governor.inner.process.memory();
        let Ok(state) = self.governor.inner.state.lock() else {
            return false;
        };
        let bifrost = u64::try_from(state.governed_total()).unwrap_or(u64::MAX);
        drop(state);
        process.used() > bifrost
            && u64::try_from(bytes).map_or(true, |bytes| process.available() < bytes)
    }
    /// Returns the registered durable Scribe staging root.
    #[must_use]
    pub fn stage_root(&self) -> Option<&Path> {
        self.volumes
            .as_ref()
            .map(|volumes| volumes.scribe_stage.as_path())
    }

    /// Returns the Scribe output scratch namespace reconciled at registration.
    #[must_use]
    pub fn output_scratch(&self) -> Option<ScratchVolume> {
        self.volumes.as_ref().map(|volumes| ScratchVolume {
            root: volumes.scribe_output_scratch.clone(),
        })
    }
    /// Acquires one exact root-owned Scribe lease with lifecycle attribution.
    ///
    /// # Errors
    ///
    /// Returns a typed root refusal without changing capacity or attribution.
    pub(crate) fn try_acquire_memory(
        &self,
        request: ScribeMemoryRequest,
    ) -> Result<ScribeMemoryLease, BifrostResourceError> {
        self.governor.try_acquire_scribe_memory(request, None)
    }

    /// Returns the shared Bifrost cap, the most Scribe can ever hold.
    #[must_use]
    pub(crate) fn limit_bytes(&self) -> usize {
        self.governor.plan().managed_memory_bytes
    }

    /// Returns the full checked Scribe ceiling for ingress ownership.
    ///
    /// This maximum envelope is distinct from per-bucket rotation targets and
    /// bounds a whole accepted request under the shared process-root governor.
    /// It is the shared cap: Scribe holds no private partition.
    #[must_use]
    pub(crate) fn ingress_limit_bytes(&self) -> usize {
        self.limit_bytes()
    }

    /// Returns the maximum intrinsic Scribe envelope available at server boot.
    ///
    /// This public projection exposes capacity only, never mutable accounting,
    /// so the server can reject an unreplayable configured request shape before
    /// it starts a Scribe role. Runtime admission remains owned by this capability.
    #[must_use]
    pub fn maximum_ingress_envelope_bytes(&self) -> usize {
        self.ingress_limit_bytes()
    }

    /// Acquires ingress ownership directly from the root capability.
    ///
    /// # Errors
    ///
    /// Returns the stable Scribe busy/internal projection when root admission
    /// refuses or cannot account the request.
    pub(crate) fn try_reserve_ingress(
        &self,
        category: ScribeMemoryCategory,
        bytes: usize,
    ) -> Result<ScribeMemoryLease, crate::contracts::ScribeError> {
        self.governor
            .try_acquire_scribe_memory(
                ScribeMemoryRequest {
                    bytes,
                    category,
                    shard: None,
                },
                Some(self.ingress_limit_bytes()),
            )
            .map_err(scribe_resource_error)
    }

    /// Reports whether one rejected request exceeded Scribe's ingress sublimit.
    ///
    /// The ingress owner uses this after a failed root acquisition to preserve
    /// the closed rejection metric vocabulary without exposing root-ledger
    /// internals or creating a second capacity owner.
    #[must_use]
    pub(crate) fn ingress_sublimit_exceeded(&self, bytes: usize) -> bool {
        self.governor.snapshot().map_or(true, |snapshot| {
            snapshot
                .scribe_memory_used_bytes
                .checked_add(bytes)
                .is_none_or(|next| next > self.ingress_limit_bytes())
        })
    }

    /// Acquires maintenance ownership directly from the root capability.
    ///
    /// # Errors
    ///
    /// Returns the stable Scribe busy/internal projection when root admission
    /// refuses or cannot account the request.
    pub(crate) fn try_reserve_maintenance(
        &self,
        category: ScribeMemoryCategory,
        bytes: usize,
    ) -> Result<ScribeMemoryLease, crate::contracts::ScribeError> {
        self.try_acquire_memory(ScribeMemoryRequest {
            bytes,
            category,
            shard: None,
        })
        .map_err(scribe_resource_error)
    }

    /// Captures the authoritative root Scribe projection.
    pub fn snapshot(&self) -> Result<ResourceSnapshot, BifrostResourceError> {
        self.governor.snapshot()
    }

    /// Reports whether `other` was issued from this exact process root.
    ///
    /// This is lifecycle observation for tests and inspection; it grants no
    /// ability to construct a root.
    #[must_use]
    pub fn shares_root_with(&self, other: &BifrostRoleResources) -> bool {
        Arc::ptr_eq(&self.governor.inner, &other.governor.inner)
    }
}

/// Sole issuer of Oracle query leases against the shared process root.
#[derive(Debug, Clone)]
pub struct OracleResources {
    governor: BifrostResourceGovernor,
    /// The one governed `DataFusion` root every query on this pod shares.
    ///
    /// Cloning this capability shares the same root, which is the point: two
    /// clones must not be able to hand out two independent memory envelopes.
    memory_root: Arc<GovernedMemoryRoot>,
    /// The pod's one spill owner every issued grant's runtime spills beneath;
    /// `None` issues memory-only runtimes.
    spill: Option<Arc<OracleSpillRuntime>>,
    /// Test-tier controller that makes one real query hold governed memory.
    ///
    /// It lives beside the root rather than inside it because it is not part of
    /// the governed accounting: it only borrows the next query's own view, so
    /// the bytes it holds are charged exactly as that query's own consumers
    /// would be.
    #[cfg(feature = "test-support")]
    memory_hold: Arc<OracleQueryMemoryHold>,
}

/// Test-tier controller that parks governed memory inside one real query view.
///
/// Journeys need a pod whose shared memory pool is genuinely occupied while a
/// second query arrives. Faking that with a counter would prove nothing about
/// the root, so this arms a byte count, and the next admitted query grows a
/// named reservation for it through the query view `DataFusion` itself would
/// use. Nothing here bypasses the governor.
#[cfg(feature = "test-support")]
#[derive(Debug, Default)]
pub struct OracleQueryMemoryHold {
    /// Bytes the next admitted query must reserve, taken when it engages.
    armed: Mutex<Option<usize>>,
    /// Every engaged reservation, retained until the journey releases them.
    held: Mutex<Vec<MemoryReservation>>,
    /// Wakes a waiter once the reservation is live.
    reached: Notify,
    /// Set with `reached` so a waiter arriving afterwards still observes it.
    engaged: std::sync::atomic::AtomicBool,
    /// Parks the next admitted queries claim, in admission order.
    parks: Mutex<std::collections::VecDeque<Arc<OracleQueryPark>>>,
}

/// Test-tier park that holds one admitted query after its first batch frame.
///
/// Journeys need admitted queries that are provably running, having already
/// streamed rows, while a sibling fails and a third query waits. The query's
/// own frame loop parks here after emitting its first batch and, once the
/// journey resolves the park, either resumes or fails through a real refused
/// growth of its own admitted `DataFusion` pool. Nothing here bypasses the
/// governor or synthesizes the failure's error.
#[cfg(feature = "test-support")]
#[derive(Debug, Default)]
pub struct OracleQueryPark {
    /// Set once the query has emitted its first batch and parked.
    entered: std::sync::atomic::AtomicBool,
    /// Wakes a waiter once the query parks.
    entered_signal: Notify,
    /// The journey's resolution: `Some(true)` exhausts, `Some(false)` resumes.
    resolution: Mutex<Option<bool>>,
    /// Wakes the parked query once a resolution is set.
    resolved: Notify,
}

#[cfg(feature = "test-support")]
impl OracleQueryPark {
    /// Waits until the claiming query has emitted rows and parked.
    pub async fn wait_entered(&self) {
        loop {
            let entered = self.entered_signal.notified();
            if self.entered.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            entered.await;
        }
    }

    /// Resumes the parked query so it drains to its ordinary terminal.
    pub fn resume(&self) {
        self.resolve(false);
    }

    /// Fails the parked query's next allocation against its own admitted pool.
    pub fn exhaust(&self) {
        self.resolve(true);
    }

    /// Records one resolution and wakes the parked query.
    fn resolve(&self, exhaust: bool) {
        if let Ok(mut resolution) = self.resolution.lock() {
            *resolution = Some(exhaust);
        }
        self.resolved.notify_waiters();
    }

    /// Parks the calling query until resolved and returns whether to exhaust.
    ///
    /// Called once by the query's frame loop after its first batch frame.
    /// A poisoned resolution lock resumes the query rather than parking it
    /// forever.
    pub(crate) async fn park(&self) -> bool {
        self.entered
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.entered_signal.notify_waiters();
        loop {
            let resolved = self.resolved.notified();
            match self.resolution.lock().map(|resolution| *resolution) {
                Ok(Some(exhaust)) => return exhaust,
                Ok(None) => {}
                Err(_) => return false,
            }
            resolved.await;
        }
    }
}

#[cfg(feature = "test-support")]
impl OracleQueryMemoryHold {
    /// Arms the next admitted query to hold exactly `bytes` of governed memory.
    pub fn arm(&self, bytes: usize) {
        self.engaged
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut armed) = self.armed.lock() {
            *armed = Some(bytes);
        }
    }

    /// Grows and retains the armed reservation through one query's own view.
    ///
    /// Called once from admission with the view that query will execute
    /// against. A refusal leaves the hold disarmed and unsignalled, so a
    /// journey that armed more than the root can cover fails at its wait rather
    /// than silently proceeding against an unoccupied root.
    fn engage(&self, pool: &Arc<dyn MemoryPool>) {
        let Ok(mut armed) = self.armed.lock() else {
            return;
        };
        let Some(bytes) = armed.take() else {
            return;
        };
        drop(armed);
        let reservation = MemoryConsumer::new("oracle-test-memory-hold").register(pool);
        if reservation.try_grow(bytes).is_err() {
            return;
        }
        if let Ok(mut held) = self.held.lock() {
            held.push(reservation);
        }
        self.engaged
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.reached.notify_waiters();
    }

    /// Arms the next admitted query without a park to park after its first batch.
    ///
    /// Parks are claimed in admission order, so arming two parks the next two
    /// admitted queries in the order they are admitted.
    pub fn park_next_after_rows(&self) -> Arc<OracleQueryPark> {
        let park = Arc::new(OracleQueryPark::default());
        if let Ok(mut parks) = self.parks.lock() {
            parks.push_back(Arc::clone(&park));
        }
        park
    }

    /// Claims the oldest armed park for the query being admitted, if any.
    fn claim_park(&self) -> Option<Arc<OracleQueryPark>> {
        self.parks.lock().ok()?.pop_front()
    }

    /// Waits until an admitted query is holding the armed reservation.
    pub async fn wait_engaged(&self) {
        while !self.engaged.load(std::sync::atomic::Ordering::SeqCst) {
            self.reached.notified().await;
        }
    }

    /// Drops every retained reservation, returning their bytes to the shared root.
    pub fn release(&self) {
        if let Ok(mut held) = self.held.lock() {
            held.clear();
        }
        self.engaged
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl OracleResources {
    /// The process workload manager every query is admitted through and
    /// whose CPU lanes it executes on.
    pub(crate) fn workloads(&self) -> &wyrd_runtime::resources::WorkloadManager {
        self.governor.inner.process.workloads()
    }

    /// The Oracle capability of a test composition with 1 GiB of memory and
    /// scratch, shared by the cache and spill unit tests.
    ///
    /// # Panics
    ///
    /// Panics when the composition omits Oracle, which cannot happen for the
    /// fixed role set it requests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn for_test() -> Self {
        BifrostRuntimeResources::composed_for_test(1 << 30, 1 << 30, [BifrostRole::Oracle])
            .oracle()
            .expect("the composed test roles include Oracle")
    }

    /// Returns this pod's Oracle partition sizing.
    ///
    /// Planning caps a query by [`OraclePartitioning::target_partitions`],
    /// narrows it to what the query scans with
    /// [`OraclePartitioning::scan_partitions`], and hands the result to
    /// admission, so planning and execution agree without a second derivation.
    #[must_use]
    pub fn oracle_partitioning(&self) -> OraclePartitioning {
        self.governor.plan().oracle_partitioning()
    }

    /// Returns the shared process resource-health lifecycle signal.
    #[must_use]
    pub fn health(&self) -> BifrostResourceHealth {
        self.governor.inner.health.clone()
    }
    /// Returns the aggregate bytes every consumer holds in the pod's one pool.
    ///
    /// This is the shared figure, not one query's: it proves concurrent
    /// consumers compete beneath one envelope rather than beside it, and it
    /// includes infallible overshoot, so it reads zero only once every Oracle,
    /// Forge, and Scribe follower reservation has been released.
    #[must_use]
    pub fn shared_memory_reserved(&self) -> usize {
        self.memory_root.reserved()
    }

    /// Returns the cooperative maximum the shared memory pool arbitrates.
    #[must_use]
    pub fn shared_memory_limit(&self) -> usize {
        self.memory_root.limit_bytes()
    }

    /// Captures the Oracle slot-and-scratch epoch before an admission attempt.
    #[must_use]
    pub fn capacity_epoch(&self) -> u64 {
        self.governor.oracle_capacity_epoch()
    }

    /// Waits until a slot or scratch return, or poison, advances the Oracle capacity epoch.
    ///
    /// Waiting never grants capacity. A queued Oracle leader uses this to learn
    /// that a follower or sibling query returned slot units or scratch, then
    /// re-runs its own scheduler; it must never treat a wake as an admission.
    /// Query-memory growth and shrink do not advance this epoch because Oracle
    /// admission never refuses on resident query memory.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when root accounting becomes
    /// untrustworthy before or during the wait.
    pub async fn wait_for_capacity_change(
        &self,
        observed_epoch: u64,
    ) -> Result<u64, BifrostResourceError> {
        self.governor
            .wait_for_oracle_capacity_change(observed_epoch)
            .await
    }

    /// Returns aggregate slot units currently held across leaders and followers.
    ///
    /// Reports zero when the shared ledger is poisoned, which is the same
    /// degradation admission already applies: a poisoned ledger refuses every
    /// acquisition, so an optimistic reading cannot admit work.
    #[must_use]
    pub fn live_slot_units(&self) -> u64 {
        self.governor
            .lock_state()
            .map_or(0, |state| u64::from(state.oracle_active_queries()))
    }

    /// Returns the immutable pod-local class split this capability admits under.
    #[must_use]
    pub fn class_split(&self) -> OracleClassSplit {
        self.governor.oracle_class_split()
    }

    /// Publishes the boot-derived class split for every capability on this root.
    ///
    /// Boot calls this once after local configuration and any approved
    /// calibration profile have resolved. A second call is a no-op and returns
    /// the already published split, so composition can never install two
    /// competing local capacities.
    pub fn install_class_split(&self, split: OracleClassSplit) -> OracleClassSplit {
        self.governor.install_oracle_class_split(split)
    }

    /// Returns the fixed-purpose Oracle metadata admission capability.
    #[must_use]
    pub fn metadata(&self) -> OracleMetadataResources {
        OracleMetadataResources {
            governor: self.governor.clone(),
        }
    }

    /// Atomically acquires one exact query envelope alongside compatible owners.
    ///
    /// Slot units are additive and analytical admission preserves one
    /// interactive quantum. The returned query owns a bounded `DataFusion`
    /// pool and a spill limit; it charges no disk.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Occupied`] when slot units or the
    /// protected interactive reserve cannot cover the exact request. Returns
    /// [`BifrostResourceError::InvalidPlan`] for zero, overflowing, inactive,
    /// or invalid partition demand, and a poison error for divergent root
    /// accounting. No root counter changes on refusal.
    pub fn try_acquire_query(
        &self,
        request: OracleResourceRequest,
    ) -> Result<OracleQueryResources, BifrostResourceError> {
        let resources =
            self.governor
                .try_acquire_oracle(request, &self.memory_root, self.spill.as_deref())?;
        #[cfg(feature = "test-support")]
        let resources = {
            let mut resources = resources;
            self.memory_hold.engage(resources.execution().memory_pool());
            resources.park = self.memory_hold.claim_park();
            resources
        };
        Ok(resources)
    }

    /// Returns this pod's active Oracle spill child, when it can spill.
    ///
    /// Spill evidence asserts that a query's temporary files landed inside
    /// this node's own disposable child and nowhere else.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn spill_path(&self) -> Option<&Path> {
        self.spill.as_deref().map(OracleSpillRuntime::spill_path)
    }

    /// Returns the test-tier controller that parks memory in one query view.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn memory_hold(&self) -> Arc<OracleQueryMemoryHold> {
        Arc::clone(&self.memory_hold)
    }

    /// Captures exact live ownership for inspection and cleanup assertions.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when a trustworthy live
    /// snapshot is unavailable.
    pub fn snapshot(&self) -> Result<ResourceSnapshot, BifrostResourceError> {
        self.governor.snapshot()
    }

    /// Reports whether `other` was issued from this exact process root.
    #[must_use]
    pub fn shares_root_with(&self, other: &BifrostRoleResources) -> bool {
        Arc::ptr_eq(&self.governor.inner, &other.governor.inner)
    }
}

/// Forge rewrite memory capability backed by the shared process root.
///
/// Every managed rewrite attempt draws its `DataFusion` pool from here, so
/// Forge competes for the same shared cap Scribe, Oracle, and transport hold
/// instead of reserving an estimated share in advance.
#[derive(Debug, Clone)]
pub struct ForgeResources {
    /// The pod's one governed pool every Forge rewrite grows through.
    memory_root: Arc<GovernedMemoryRoot>,
    /// The process scratch ledger every written Forge spill byte is charged
    /// to, shared with Oracle spill and hosted verification workspaces.
    scratch: wyrd_runtime::resources::ByteLedger,
    /// The process workload manager every rewrite is admitted through and
    /// whose CPU lanes it executes on.
    workloads: wyrd_runtime::resources::WorkloadManager,
}

impl ForgeResources {
    /// The process workload manager every rewrite is admitted through and
    /// whose CPU lanes it executes on.
    #[must_use]
    pub const fn workloads(&self) -> &wyrd_runtime::resources::WorkloadManager {
        &self.workloads
    }

    /// The process scratch ledger Forge spill is charged to.
    #[must_use]
    pub fn scratch(&self) -> &wyrd_runtime::resources::ByteLedger {
        &self.scratch
    }

    /// Issues one rewrite attempt's pool over the shared memory pool.
    ///
    /// The view's ceiling is the shared cap itself: Forge has no independent
    /// finite budget. Fallible growth refuses when the shared cap is full, so
    /// spillable operators spill and non-spillable ones fail only this
    /// attempt. Infallible growth above the cap is accounted as headroom and
    /// returned when the consumer shrinks or drops.
    #[must_use]
    pub fn rewrite_memory_pool(&self) -> Arc<dyn MemoryPool> {
        self.memory_root.query_view(
            MemoryHolder::Forge,
            self.memory_root.limit_bytes(),
            &Arc::new(AtomicUsize::new(0)),
        )
    }

    /// Captures exact live ownership across every role sharing this root.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when a trustworthy live
    /// snapshot is unavailable.
    pub fn snapshot(&self) -> Result<ResourceSnapshot, BifrostResourceError> {
        self.memory_root.governor.snapshot()
    }

    /// Fills every free byte of the shared root through one Forge view.
    ///
    /// Test-tier pressure for journeys proving a refused Forge growth fails
    /// only its attempt: the reservation is grown fallibly in halving chunks
    /// until one byte more is refused, so the root is exactly full and every
    /// later fallible growth on any role sharing it is refused. Dropping the
    /// returned reservation returns the bytes.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn occupy_root_for_test(&self) -> MemoryReservation {
        let reservation =
            MemoryConsumer::new("forge-test-root-occupant").register(&self.rewrite_memory_pool());
        let mut chunk = self.memory_root.limit_bytes();
        while chunk > 0 {
            if reservation.try_grow(chunk).is_err() {
                chunk /= 2;
            }
        }
        reservation
    }
}

#[derive(Debug)]
struct ResourceGovernorInner {
    plan: ResourcePlan,
    /// Immutable pod-local Oracle class split, installed once during boot.
    ///
    /// Boot installs the split derived from configuration or an approved
    /// calibration profile; every capability cloned from this root therefore
    /// reads one value. Callers that never install fall back to the plan's own
    /// derivation so focused tests and inspection paths stay consistent.
    oracle_class_split: OnceLock<OracleClassSplit>,
    sources: ResolvedResourceSources,
    state: Mutex<ResourceState>,
    /// Lost-wakeup-safe notification paired with `ResourceState::oracle_capacity_epoch`.
    oracle_capacity_changed: Notify,
    /// The process plan every non-Bifrost capability charges too; the
    /// governor's whole governed total is one charge on its memory ledger.
    process: wyrd_runtime::resources::ProcessResources,
    /// Lock-free first-poison signal observed by application supervision.
    health: BifrostResourceHealth,
    /// Lazily initialized shared cross-query decode buffer depot governed by
    /// this root's memory cap and automatically trimmed on pool pressure.
    decode_depot: OnceLock<DecodeBufferDepot>,
    /// Atomic mirror of `ResourceState::decode_depot_reserved_bytes` for
    /// lock-free `DecodeBufferDepot::reserved_bytes()` and fast-path
    /// activation checks (zero strong back-reference, preventing `Arc` cycles).
    decode_depot_reserved_bytes: AtomicUsize,
}

impl Drop for ResourceGovernorInner {
    fn drop(&mut self) {
        if let Some(depot) = self.decode_depot.get() {
            depot.inner.recycler.set_max_retained_bytes(0);
        }
    }
}

/// Resolves the server headroom and the one shared Bifrost cap.
///
/// The cap is `process limit - server minimum`, optionally lowered by an
/// operator. The server minimum may only rise above
/// [`DEFAULT_SERVER_MEMORY_MIN_BYTES`] and the operator cap may only fall, so
/// neither setting can raise the cap above what the process limit leaves.
///
/// # Errors
///
/// Returns [`BifrostResourceError::InvalidPlan`] when the server minimum is
/// below the default, when it leaves no Bifrost memory, or when the operator
/// cap is zero or exceeds `process limit - server minimum`. Nothing clamps: a
/// setting the pod cannot honour refuses boot.
fn shared_memory_cap(
    memory_limit_bytes: usize,
    server_memory_min_bytes: Option<usize>,
    bifrost_memory_limit_bytes: Option<usize>,
) -> Result<(usize, usize), BifrostResourceError> {
    let server_min = server_memory_min_bytes.unwrap_or(DEFAULT_SERVER_MEMORY_MIN_BYTES);
    if server_min < DEFAULT_SERVER_MEMORY_MIN_BYTES {
        return Err(BifrostResourceError::InvalidPlan {
            detail: format!(
                "server memory minimum {server_min} is below {DEFAULT_SERVER_MEMORY_MIN_BYTES}"
            ),
        });
    }
    let available = memory_limit_bytes
        .checked_sub(server_min)
        .filter(|available| *available > 0)
        .ok_or_else(|| BifrostResourceError::InvalidPlan {
            detail: format!(
                "process memory {memory_limit_bytes} leaves no Bifrost memory above the \
                 {server_min}-byte server minimum"
            ),
        })?;
    let cap = match bifrost_memory_limit_bytes {
        None => available,
        Some(cap) if cap > 0 && cap <= available => cap,
        Some(cap) => {
            return Err(BifrostResourceError::InvalidPlan {
                detail: format!(
                    "Bifrost memory limit {cap} must be positive and at most the {available} \
                     bytes process memory {memory_limit_bytes} leaves above the \
                     {server_min}-byte server minimum"
                ),
            });
        }
    };
    Ok((server_min, cap))
}

/// Resolves the disposable scratch budget and the availability it was cut from.
///
/// The configured limit never raises detected capacity, and the filesystem
/// floor is reserved before anything is offered, so a full disk yields zero
/// rather than a negative figure. Oracle cannot plan against zero disposable
/// scratch, so that combination refuses the plan here instead of failing at
/// the first spill. The second returned figure is the post-floor availability
/// the caller records as the plan's scratch source evidence.
///
/// # Errors
///
/// Returns [`BifrostResourceError::InvalidPlan`] when availability cannot
/// preserve the filesystem floor, or when Oracle is enabled and no disposable
/// scratch remains after it.
fn scratch_budget(
    snapshot: &SystemResourceSnapshot,
    policy: &BifrostResourcePolicy,
) -> Result<(u64, u64), BifrostResourceError> {
    let configured_scratch = policy
        .scratch_limit_bytes
        .map_or(snapshot.scratch_capacity_bytes, |limit| {
            limit.min(snapshot.scratch_capacity_bytes)
        });
    let available_after_floor = snapshot
        .scratch_available_bytes
        .checked_sub(MIN_SCRATCH_FREE_BYTES)
        .ok_or_else(|| BifrostResourceError::InvalidPlan {
            detail: format!(
                "scratch availability {} cannot preserve filesystem floor {MIN_SCRATCH_FREE_BYTES}",
                snapshot.scratch_available_bytes
            ),
        })?;
    let scratch_limit_bytes = configured_scratch.min(available_after_floor);
    if policy.roles.contains(&BifrostRole::Oracle) && scratch_limit_bytes == 0 {
        return Err(BifrostResourceError::InvalidPlan {
            detail: "Oracle requires positive disposable scratch after the filesystem floor"
                .to_owned(),
        });
    }
    Ok((scratch_limit_bytes, available_after_floor))
}

impl BifrostResourceGovernor {
    /// Constructs the governor from deterministic inputs and checked policy.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::InvalidPlan`] when an override inflates a
    /// detected resource, weakens a minimum floor, or checked plan arithmetic
    /// cannot fit every enabled role.
    pub(crate) fn from_snapshot(
        snapshot: SystemResourceSnapshot,
        policy: BifrostResourcePolicy,
    ) -> Result<Self, BifrostResourceError> {
        if snapshot.memory_limit_bytes == 0 {
            return Err(BifrostResourceError::Unavailable {
                detail: "no positive memory bound was detected".to_owned(),
            });
        }
        let memory_limit_bytes = cap_positive(
            snapshot.memory_limit_bytes,
            policy.process_memory_limit_bytes,
            "process memory",
        )?;
        let effective_cpu = cap_positive(snapshot.effective_cpu, policy.effective_cpu, "CPU")?;
        let scribe_workers = ScribeWorkers::resolve(effective_cpu, policy.scribe_workers);
        let oracle_query_slot_limit = policy.oracle_query_slot_limit;
        let oracle_partition_scan_bytes = match policy.oracle_partition_scan_bytes {
            Some(0) => {
                return Err(BifrostResourceError::InvalidPlan {
                    detail: "Oracle partition scan bytes must be positive".to_owned(),
                });
            }
            configured => configured.unwrap_or(ORACLE_PARTITION_SCAN_BYTES),
        };
        let (server_memory_min_bytes, managed_memory_bytes) = shared_memory_cap(
            memory_limit_bytes,
            policy.server_memory_min_bytes,
            policy.bifrost_memory_limit_bytes,
        )?;
        let (scratch_limit_bytes, available_after_floor) = scratch_budget(&snapshot, &policy)?;
        drop(policy.scratch_root);
        // The process ceiling is the detected memory limit; the process
        // ledger is everything above the measured server baseline, which is
        // the headroom pressure never charges. The Bifrost cap equals the
        // ledger unless an operator lowered it.
        let process = wyrd_runtime::resources::ProcessResources::with_ceiling(
            NonZeroUsize::new(effective_cpu).ok_or_else(accounting_overflow)?,
            u64::try_from(memory_limit_bytes).map_err(|_| accounting_overflow())?,
            u64::try_from(memory_limit_bytes - server_memory_min_bytes)
                .map_err(|_| accounting_overflow())?,
            scratch_limit_bytes,
        );
        process.workloads().set_local_cap(
            wyrd_runtime::resources::Workload::Bifrost,
            u64::try_from(managed_memory_bytes).map_err(|_| accounting_overflow())?,
        );
        let root = Self {
            inner: Arc::new(ResourceGovernorInner {
                plan: ResourcePlan {
                    memory_limit_bytes,
                    effective_cpu,
                    oracle_query_slot_limit,
                    oracle_partition_scan_bytes,
                    server_memory_min_bytes,
                    managed_memory_bytes,
                    scribe_enabled: policy.roles.contains(&BifrostRole::Scribe),
                    oracle_enabled: policy.roles.contains(&BifrostRole::Oracle),
                    forge_enabled: policy.roles.contains(&BifrostRole::Forge),
                    scratch_limit_bytes,
                    scribe_workers,
                },
                sources: ResolvedResourceSources {
                    memory: if policy
                        .process_memory_limit_bytes
                        .is_some_and(|limit| limit <= snapshot.memory_limit_bytes)
                    {
                        ResourceSource::Override
                    } else {
                        snapshot.memory_source
                    },
                    cpu: if policy
                        .effective_cpu
                        .is_some_and(|limit| limit <= snapshot.effective_cpu)
                    {
                        ResourceSource::Override
                    } else {
                        snapshot.cpu_source
                    },
                    scratch: if policy.scratch_limit_bytes.is_some_and(|limit| {
                        limit <= snapshot.scratch_capacity_bytes && limit <= available_after_floor
                    }) {
                        ResourceSource::Override
                    } else {
                        ResourceSource::Filesystem
                    },
                },
                oracle_class_split: OnceLock::new(),
                state: Mutex::new(ResourceState::charging(&process)),
                oracle_capacity_changed: Notify::new(),
                process,
                health: BifrostResourceHealth::default(),
                decode_depot: OnceLock::new(),
                decode_depot_reserved_bytes: AtomicUsize::new(0),
            }),
        };
        root.record_plan_metrics();
        Ok(root)
    }

    /// Publishes immutable server-headroom, shared-cap, and scratch gauges.
    fn record_plan_metrics(&self) {
        let plan = self.plan();
        let planned = [
            ("server", "memory", plan.server_memory_min_bytes),
            ("bifrost", "memory", plan.managed_memory_bytes),
        ];
        for (role, resource, bytes) in planned {
            metrics::gauge!(
                "bifrost_resource_planned_bytes",
                "role" => role,
                "resource" => resource
            )
            .set(bytes.to_f64().unwrap_or(f64::MAX));
        }
        metrics::gauge!(
            "bifrost_resource_planned_bytes",
            "role" => "shared",
            "resource" => "scratch"
        )
        .set(plan.scratch_limit_bytes.to_f64().unwrap_or(f64::MAX));
    }

    /// Returns the immutable boot resource calculation.
    #[must_use]
    pub(crate) fn plan(&self) -> ResourcePlan {
        self.inner.plan
    }

    /// Returns the portable source selected for each resource dimension.
    #[must_use]
    pub(crate) fn sources(&self) -> ResolvedResourceSources {
        self.inner.sources
    }

    /// Captures exact live shared-cap ownership and its attribution.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when the shared lock or prior
    /// accounting failure makes a trustworthy snapshot unavailable.
    pub(crate) fn snapshot(&self) -> Result<ResourceSnapshot, BifrostResourceError> {
        let state = self.lock_state()?;
        self.validate_scribe_reconciliation(&state)?;
        let plan = self.plan();
        Ok(ResourceSnapshot {
            plan,
            governed_memory_used_bytes: state.governed_total(),
            scribe_memory_used_bytes: state.held(MemoryHolder::Scribe),
            oracle_memory_used_bytes: if plan.oracle_enabled {
                state
                    .held(MemoryHolder::Oracle)
                    .saturating_add(state.decode_depot_reserved_bytes)
            } else {
                state.held(MemoryHolder::Oracle)
            },
            forge_memory_used_bytes: state.held(MemoryHolder::Forge),
            transport_memory_used_bytes: state.held(MemoryHolder::Transport),
            oracle_active_queries: state.oracle_active_queries(),
            oracle_interactive_queries: state.oracle_interactive_queries,
            oracle_analytical_queries: state.oracle_analytical_queries,
            oracle_query_memory_used_bytes: state.oracle_query_memory_used_bytes,
            infallible_headroom_bytes: state.infallible_headroom_bytes,
            oracle_query_active: state.oracle_active_queries() > 0,
        })
    }

    /// Captures closed Scribe attribution after validating it against role use.
    ///
    /// # Errors
    ///
    /// Returns a poison error when category, shard, or generation attribution
    /// does not reconcile exactly to live Scribe ownership.
    #[cfg(test)]
    pub(crate) fn attribution_snapshot(
        &self,
    ) -> Result<ResourceAttributionSnapshot, BifrostResourceError> {
        let state = self.lock_state()?;
        self.validate_scribe_reconciliation(&state)?;
        Ok(ResourceAttributionSnapshot {
            category_bytes: state.scribe_category_bytes,
            shard_bytes: state.scribe_shard_bytes.clone(),
        })
    }

    /// Validates every Scribe attribution projection against root role use.
    ///
    /// # Errors
    ///
    /// Returns a poison error when checked totals overflow or any attribution
    /// projection diverges from the authoritative role counters.
    fn validate_scribe_reconciliation(
        &self,
        state: &ResourceState,
    ) -> Result<(), BifrostResourceError> {
        let category_total = state
            .scribe_category_bytes
            .iter()
            .try_fold(0usize, |total, bytes| {
                total.checked_add(*bytes).ok_or_else(accounting_overflow)
            })?;
        let shard_total = state
            .scribe_shard_bytes
            .values()
            .try_fold(0usize, |total, bytes| {
                total.checked_add(*bytes).ok_or_else(accounting_overflow)
            })?;
        let held_total = state
            .held_bytes
            .iter()
            .try_fold(state.decode_depot_reserved_bytes, |total, bytes| {
                total.checked_add(*bytes).ok_or_else(accounting_overflow)
            })?;
        let plan = self.plan();
        let scribe = state.held(MemoryHolder::Scribe);
        if category_total != scribe
            || shard_total > scribe
            || held_total > plan.managed_memory_bytes
        {
            // Emit the operands: which of the identities broke is the whole
            // diagnosis, and it is unrecoverable from the error string.
            tracing::error!(
                category_total,
                shard_total,
                held_total,
                scribe_memory_used_bytes = scribe,
                managed_memory_bytes = plan.managed_memory_bytes,
                "Scribe root attribution does not reconcile to live ownership"
            );
            self.inner
                .health
                .poison(BifrostResourcePoisonReason::Accounting);
            self.notify_oracle_capacity();
            return Err(BifrostResourceError::Poisoned {
                detail: "Scribe root attribution does not reconcile to live ownership".to_owned(),
            });
        }
        Ok(())
    }

    /// Emits the single allocator's bounded plan and live-ownership gauges.
    ///
    /// Labels use closed resource/role domains and never include tenant,
    /// table, query, path, or deployment identity.
    ///
    /// # Errors
    ///
    /// Returns a poison error when a trustworthy live snapshot is unavailable.
    pub(crate) fn emit_metrics(&self) -> Result<(), BifrostResourceError> {
        let snapshot = self.snapshot()?;
        let as_f64 = |bytes: usize| bytes.to_f64().unwrap_or(f64::MAX);
        metrics::gauge!("bifrost_resource_memory_bytes", "kind" => "managed")
            .set(as_f64(snapshot.plan.managed_memory_bytes));
        metrics::gauge!("bifrost_resource_memory_bytes", "kind" => "governed_used")
            .set(as_f64(snapshot.governed_memory_used_bytes));
        metrics::gauge!("bifrost_resource_memory_bytes", "kind" => "scribe_used")
            .set(as_f64(snapshot.scribe_memory_used_bytes));
        metrics::gauge!("bifrost_resource_memory_bytes", "kind" => "oracle_used")
            .set(as_f64(snapshot.oracle_memory_used_bytes));
        metrics::gauge!("bifrost_resource_memory_bytes", "kind" => "forge_used")
            .set(as_f64(snapshot.forge_memory_used_bytes));
        metrics::gauge!("bifrost_resource_memory_bytes", "kind" => "transport_used")
            .set(as_f64(snapshot.transport_memory_used_bytes));
        metrics::gauge!("bifrost_resource_memory_bytes", "kind" => "infallible_headroom")
            .set(as_f64(snapshot.infallible_headroom_bytes));
        metrics::gauge!("bifrost_resource_scratch_bytes", "kind" => "total").set(
            snapshot
                .plan
                .scratch_limit_bytes
                .to_f64()
                .unwrap_or(f64::MAX),
        );
        Ok(())
    }

    /// Atomically admits one Scribe owner and its complete attribution tuple.
    ///
    /// # Errors
    ///
    /// Returns a typed root refusal with no mutation when capacity or checked
    /// attribution arithmetic cannot accept the request.
    fn try_acquire_scribe_memory(
        &self,
        request: ScribeMemoryRequest,
        ingress_limit_bytes: Option<usize>,
    ) -> Result<ScribeMemoryLease, BifrostResourceError> {
        let mut state = self.lock_state()?;
        let plan = self.plan();
        if !plan.scribe_enabled {
            return Err(BifrostResourceError::InvalidPlan {
                detail: "Scribe resources requested while the role is inactive".to_owned(),
            });
        }
        let next = state
            .held(MemoryHolder::Scribe)
            .checked_add(request.bytes)
            .ok_or_else(accounting_overflow)?;
        let category_index = request.category as usize;
        let next_category = state.scribe_category_bytes[category_index]
            .checked_add(request.bytes)
            .ok_or_else(accounting_overflow)?;
        let next_shard = request
            .shard
            .map(|shard| {
                state
                    .scribe_shard_bytes
                    .get(&shard)
                    .copied()
                    .unwrap_or_default()
                    .checked_add(request.bytes)
                    .ok_or_else(accounting_overflow)
            })
            .transpose()?;
        if ingress_limit_bytes.is_some_and(|limit| next > limit) {
            record_memory_transition("scribe", "refused", state.held(MemoryHolder::Scribe));
            return Err(BifrostResourceError::Occupied {
                detail: "Scribe request exceeds the ingress sublimit".to_owned(),
            });
        }
        self.charge_locked(&mut state, MemoryHolder::Scribe, request.bytes)?;
        state.scribe_category_bytes[category_index] = next_category;
        if let (Some(shard), Some(bytes)) = (request.shard, next_shard) {
            state.scribe_shard_bytes.insert(shard, bytes);
        }
        record_memory_transition("scribe", "acquired", next);
        Ok(ScribeMemoryLease {
            root: self.clone(),
            bytes: request.bytes,
            category: request.category,
            shard: request.shard,
            released: false,
        })
    }

    /// Returns the Oracle slot-and-scratch epoch from the authoritative lock.
    fn oracle_capacity_epoch(&self) -> u64 {
        self.inner
            .state
            .lock()
            .map_or(u64::MAX, |state| state.oracle_capacity_epoch)
    }

    /// Waits for a strictly newer Oracle capacity epoch without granting capacity.
    ///
    /// # Errors
    ///
    /// Returns a poison error when the root becomes untrustworthy.
    async fn wait_for_oracle_capacity_change(
        &self,
        observed_epoch: u64,
    ) -> Result<u64, BifrostResourceError> {
        loop {
            let notified = self.inner.oracle_capacity_changed.notified();
            let current_epoch = { self.lock_state()?.oracle_capacity_epoch };
            if current_epoch > observed_epoch {
                return Ok(current_epoch);
            }
            notified.await;
        }
    }

    /// Advances the Oracle capacity epoch after slots or scratch returned.
    ///
    /// The caller holds the state lock and must call
    /// [`Self::notify_oracle_capacity`] after dropping it.
    fn advance_oracle_capacity(state: &mut ResourceState) {
        state.oracle_capacity_epoch = state.oracle_capacity_epoch.wrapping_add(1);
    }

    /// Wakes queued Oracle admission after a capacity return or poison.
    fn notify_oracle_capacity(&self) {
        self.inner.oracle_capacity_changed.notify_waiters();
    }

    /// Returns the immutable pod-local Oracle class split for this root.
    ///
    /// Falls back to the plan's own derivation when boot never installed one,
    /// so focused tests and inspection paths observe the same total and
    /// Analytical maxima production admission enforces.
    fn oracle_class_split(&self) -> OracleClassSplit {
        *self.inner.oracle_class_split.get_or_init(|| {
            let raw = oracle_worker_slots(self.plan()).unwrap_or(1);
            OracleClassSplit::derive(u32::try_from(raw).unwrap_or(u32::MAX))
        })
    }

    /// Installs the boot-derived class split exactly once for this process root.
    ///
    /// Returns the installed split, which is the previously installed value
    /// when boot composition already published one.
    fn install_oracle_class_split(&self, split: OracleClassSplit) -> OracleClassSplit {
        *self.inner.oracle_class_split.get_or_init(|| split)
    }

    /// Derives the memory ceiling one admitted query may grow into.
    ///
    /// Every admitted query, leader or follower, receives the same
    /// [`oracle_query_memory_limit`] of the configured budget regardless of how
    /// many others are running. The pod's one
    /// [`GovernedMemoryRoot`] bounds what concurrent queries hold together, so
    /// the limit only stops one query from taking more than its share; slot
    /// units remain the admission authority.
    ///
    /// The grant is a pure function of the plan, so the partition count planned
    /// before admission is sized against exactly the limit execution receives.
    fn oracle_memory_grant(plan: ResourcePlan) -> usize {
        oracle_query_memory_limit(plan.managed_memory_bytes)
    }

    /// Atomically acquires one exact Oracle query envelope.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Occupied`] when the local slot total or
    /// the Analytical maximum has no unit left for this query. An inactive
    /// Oracle role or overflowing accounting returns
    /// [`BifrostResourceError::InvalidPlan`], and a runtime `DataFusion` cannot
    /// build returns [`BifrostResourceError::Unavailable`]. No counter changes
    /// on refusal.
    ///
    /// The query's runtime is built here, before any slot is charged, over the
    /// query's own view of `memory_root` and spilling beneath `spill`; the
    /// grant carries it so every session of this query shares it.
    pub(crate) fn try_acquire_oracle(
        &self,
        request: OracleResourceRequest,
        memory_root: &Arc<GovernedMemoryRoot>,
        spill: Option<&OracleSpillRuntime>,
    ) -> Result<OracleQueryResources, BifrostResourceError> {
        let plan = self.plan();
        if !plan.oracle_enabled {
            return Err(BifrostResourceError::InvalidPlan {
                detail: "Oracle resources requested while the role is inactive".to_owned(),
            });
        }
        let granted_memory_bytes = Self::oracle_memory_grant(plan);
        let target_partitions = request.target_partitions.max(1);
        let spill_limit_bytes = oracle_query_spill_limit(plan.scratch_limit_bytes);
        let memory_peak_bytes = Arc::new(AtomicUsize::new(0));
        let memory_pool = memory_root.query_view(
            MemoryHolder::Oracle,
            granted_memory_bytes,
            &memory_peak_bytes,
        );
        let execution = OracleExecution::issue(
            spill,
            memory_pool,
            granted_memory_bytes,
            target_partitions,
            spill_limit_bytes,
        )?;
        let mut state = self.lock_state()?;
        // What a query actually reserves is charged as its `DataFusion`
        // consumers grow through the shared memory pool, and spill is bytes
        // `DataFusion` writes under its own per-query limit; neither is an
        // admission charge. Admission charges one slot unit per query. The live
        // query counters are that ledger, shared by leaders and graph
        // followers, so Analytical work on either side cannot together spend the
        // units the Interactive floor is guaranteed.
        let next_interactive = state
            .oracle_interactive_queries
            .checked_add(u32::from(request.query_class == QueryClass::Interactive))
            .ok_or_else(accounting_overflow)?;
        let next_analytical = state
            .oracle_analytical_queries
            .checked_add(u32::from(request.query_class == QueryClass::Analytical))
            .ok_or_else(accounting_overflow)?;
        let next_active = next_interactive
            .checked_add(next_analytical)
            .ok_or_else(accounting_overflow)?;
        let split = self.oracle_class_split();
        if next_active > split.total_units() || next_analytical > split.analytical_max_units {
            record_memory_transition("oracle", "refused", state.held(MemoryHolder::Oracle));
            return Err(BifrostResourceError::Occupied {
                detail: "Oracle slot units exceed local class capacity".to_owned(),
            });
        }
        state.oracle_interactive_queries = next_interactive;
        state.oracle_analytical_queries = next_analytical;
        record_memory_transition("oracle", "acquired", state.held(MemoryHolder::Oracle));
        record_oracle_capacity(&state, &plan, self.oracle_class_split());
        Ok(OracleQueryResources {
            query_class: request.query_class,
            execution,
            memory_peak_bytes,
            governor: self.clone(),
            released: false,
            admission_charge: None,
            #[cfg(feature = "test-support")]
            park: None,
        })
    }

    /// Returns the shared, role-agnostic, pool-governed cross-query
    /// [`DecodeBufferDepot`] owned by this governor (infallible; lazily
    /// initialized suspended at `0` bytes and usable on both Oracle and
    /// Scribe-only roots).
    #[must_use]
    fn decode_depot(&self) -> DecodeBufferDepot {
        self.inner
            .decode_depot
            .get_or_init(|| {
                let budget = derive_decode_depot_budget(self.plan().managed_memory_bytes);
                DecodeBufferDepot::new(budget, Arc::downgrade(&self.inner))
            })
            .clone()
    }

    /// Activates the shared [`DecodeBufferDepot`] if currently suspended by
    /// reserving its configured capacity (`managed_memory_bytes / 32`) in both
    /// [`ResourceState`] and the process memory ledger, then enabling
    /// `recycler.set_max_retained_bytes(cap)`.
    ///
    /// If memory is already tight, leaves the depot suspended at `0` bytes
    /// without failing the caller.
    fn activate_decode_depot(&self) {
        if self
            .inner
            .decode_depot_reserved_bytes
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
        {
            return;
        }
        let Ok(mut state) = self.lock_state() else {
            return;
        };
        if state.decode_depot_reserved_bytes > 0 {
            return;
        }
        let Some(depot) = self.inner.decode_depot.get() else {
            return;
        };
        let cap = depot.inner.configured_budget_bytes;
        if cap == 0 {
            return;
        }
        let Some(next_total) = state.governed_total().checked_add(cap) else {
            return;
        };
        if next_total > self.plan().managed_memory_bytes {
            return;
        }
        let Ok(cap_u64) = u64::try_from(cap) else {
            return;
        };
        if state.process_charge.try_grow(cap_u64).is_err() {
            return;
        }
        state.decode_depot_reserved_bytes = cap;
        self.inner
            .decode_depot_reserved_bytes
            .store(cap, std::sync::atomic::Ordering::Release);
        depot.inner.recycler.set_max_retained_bytes(cap);
    }

    /// Suspends the shared [`DecodeBufferDepot`] (setting
    /// `max_retained_bytes = 0` and clearing all parked blocks first so no
    /// in-flight buffer can park afterward) and releases its governed
    /// reservation from both [`ResourceState`] and the process memory ledger.
    ///
    /// Returns `true` when non-zero governed capacity was released.
    fn release_decode_depot_locked(&self, state: &mut ResourceState) -> bool {
        if let Some(depot) = self.inner.decode_depot.get() {
            depot.inner.recycler.set_max_retained_bytes(0);
        }
        let released = state.decode_depot_reserved_bytes;
        if released == 0 {
            return false;
        }
        state.decode_depot_reserved_bytes = 0;
        state.process_charge.shrink(released as u64);
        self.inner
            .decode_depot_reserved_bytes
            .store(0, std::sync::atomic::Ordering::Release);
        true
    }

    /// Suspends and trims the shared [`DecodeBufferDepot`] and releases its
    /// governed reservation from both [`ResourceState`] and the process memory
    /// ledger.
    fn release_decode_depot_reservation(&self) {
        if let Ok(mut state) = self.lock_state() {
            let _ = self.release_decode_depot_locked(&mut state);
        } else if let Some(depot) = self.inner.decode_depot.get() {
            depot.inner.recycler.set_max_retained_bytes(0);
        }
    }

    /// Acquires an exact Oracle-role memory owner against the shared cap.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::InvalidPlan`] when Oracle is inactive,
    /// [`BifrostResourceError::Occupied`] when the shared cap cannot cover
    /// `bytes`, and a poison error for an untrustworthy ledger.
    fn try_acquire_oracle_memory(
        &self,
        bytes: usize,
    ) -> Result<OracleMemoryLease, BifrostResourceError> {
        let mut state = self.lock_state()?;
        let plan = self.plan();
        if !plan.oracle_enabled {
            return Err(BifrostResourceError::InvalidPlan {
                detail: "Oracle resources requested while the role is inactive".to_owned(),
            });
        }
        self.charge_locked(&mut state, MemoryHolder::Oracle, bytes)?;
        record_oracle_capacity(&state, &plan, self.oracle_class_split());
        Ok(OracleMemoryLease {
            bytes,
            governor: self.clone(),
            released: false,
        })
    }

    /// Charges `bytes` to `holder` when the shared cap covers them.
    ///
    /// This is the one fallible admission every governed holder uses: it
    /// checks `held + headroom + bytes <= cap` under the state lock and either
    /// records the whole charge or nothing.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Occupied`] without mutation when the
    /// shared cap cannot cover `bytes`, and an overflow poison error when the
    /// checked addition fails.
    fn charge_locked(
        &self,
        state: &mut ResourceState,
        holder: MemoryHolder,
        bytes: usize,
    ) -> Result<(), BifrostResourceError> {
        let charged = self.apply_charge_locked(state, holder, bytes);
        record_charge_outcome(holder, &charged, state.held(holder));
        charged.map(|_| ())
    }

    /// Applies [`Self::charge_locked`]'s cap check and charge without
    /// emitting metrics, returning `holder`'s held bytes after the charge.
    ///
    /// The hot `DataFusion` pool path uses it so metric emission happens after
    /// the state lock is released; [`record_charge_outcome`] emits what
    /// [`Self::charge_locked`] would have.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Occupied`] without mutation when the
    /// shared cap cannot cover `bytes`, and an overflow poison error when the
    /// checked addition fails.
    fn apply_charge_locked(
        &self,
        state: &mut ResourceState,
        holder: MemoryHolder,
        bytes: usize,
    ) -> Result<usize, BifrostResourceError> {
        let cap = self.plan().managed_memory_bytes;
        let mut next_total = state
            .governed_total()
            .checked_add(bytes)
            .ok_or_else(accounting_overflow)?;
        if next_total > cap && self.release_decode_depot_locked(state) {
            next_total = state
                .governed_total()
                .checked_add(bytes)
                .ok_or_else(accounting_overflow)?;
        }
        if next_total > cap {
            return Err(BifrostResourceError::Occupied {
                detail: format!(
                    "{} memory request exceeds the shared Bifrost cap",
                    holder.label()
                ),
            });
        }
        let next = state
            .held(holder)
            .checked_add(bytes)
            .ok_or_else(accounting_overflow)?;
        let bytes_u64 = u64::try_from(bytes).map_err(|_| accounting_overflow())?;
        if let Err(first_refusal) = state.process_charge.try_grow(bytes_u64)
            && (!self.release_decode_depot_locked(state)
                || state.process_charge.try_grow(bytes_u64).is_err())
        {
            return Err(BifrostResourceError::Occupied {
                detail: format!(
                    "{} memory request exceeds process memory other capabilities share: {first_refusal}",
                    holder.label()
                ),
            });
        }
        state.held_bytes[holder as usize] = next;
        Ok(next)
    }

    /// Returns `bytes` held by `holder`.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] after poisoning the root
    /// when `holder` does not hold `bytes`.
    fn release_locked(
        &self,
        state: &mut ResourceState,
        holder: MemoryHolder,
        bytes: usize,
    ) -> Result<(), BifrostResourceError> {
        let next = self.apply_release_locked(state, holder, bytes)?;
        record_memory_transition(holder.label(), "released", next);
        Ok(())
    }

    /// Applies [`Self::release_locked`] without emitting metrics, returning
    /// `holder`'s held bytes after the release.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] and poisons resource health
    /// when `holder` does not hold `bytes`.
    fn apply_release_locked(
        &self,
        state: &mut ResourceState,
        holder: MemoryHolder,
        bytes: usize,
    ) -> Result<usize, BifrostResourceError> {
        let Some(next) = state.held(holder).checked_sub(bytes) else {
            return Err(self.poison_locked(state, "shared memory release underflow"));
        };
        state.held_bytes[holder as usize] = next;
        state.process_charge.shrink(bytes as u64);
        Ok(next)
    }

    /// Charges one `DataFusion` pool growth fallibly against the shared cap.
    ///
    /// This is the safety boundary behind every `MemoryPool::try_grow` a
    /// governed pool issues. Oracle growth also updates the query-memory
    /// attribution Oracle capacity telemetry reads.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Occupied`] when the shared cap cannot
    /// cover `bytes`, and a poison error when the ledger is untrustworthy or
    /// the addition overflows. Refusal changes no counter.
    fn try_reserve_pool_memory(
        &self,
        holder: MemoryHolder,
        bytes: usize,
    ) -> Result<GovernedMemoryCharge, BifrostResourceError> {
        let mut state = self.lock_state()?;
        let charged = self.apply_charge_locked(&mut state, holder, bytes);
        let held = state.held(holder);
        let oracle_used = match &charged {
            Ok(_) if holder == MemoryHolder::Oracle => {
                state.oracle_query_memory_used_bytes = state
                    .oracle_query_memory_used_bytes
                    .checked_add(bytes)
                    .ok_or_else(accounting_overflow)?;
                Some(state.oracle_memory_used())
            }
            _ => None,
        };
        drop(state);
        record_charge_outcome(holder, &charged, held);
        if let Some(used) = oracle_used {
            record_oracle_memory_used(used);
        }
        charged.map(|_| GovernedMemoryCharge {
            governed_bytes: bytes,
            headroom_bytes: 0,
        })
    }

    /// Charges `DataFusion`'s mandatory infallible growth without refusing.
    ///
    /// The portion that fits both the shared cap and `governed_ceiling` is
    /// charged exactly as a fallible reservation would be. The remainder is
    /// real memory the process now holds, so it is accounted as infallible
    /// headroom instead of being ignored; it counts toward the held total, so
    /// later fallible growth refuses sooner until it is released.
    ///
    /// `governed_ceiling` is the calling pool's remaining grant. A pod with
    /// free capacity must not let one Oracle query's infallible path govern
    /// bytes above that grant, because the grant is what keeps sibling queries
    /// fundable.
    ///
    /// # Errors
    ///
    /// Returns a poison error when the ledger is untrustworthy or the checked
    /// addition overflows.
    fn reserve_pool_memory_infallible(
        &self,
        holder: MemoryHolder,
        bytes: usize,
        governed_ceiling: usize,
    ) -> Result<GovernedMemoryCharge, BifrostResourceError> {
        let mut state = self.lock_state()?;
        let free = self
            .plan()
            .managed_memory_bytes
            .saturating_sub(state.governed_total())
            .min(usize::try_from(self.inner.process.memory().available()).unwrap_or(usize::MAX));
        let governed = bytes.min(free).min(governed_ceiling);
        let headroom = bytes - governed;
        let next = state
            .held(holder)
            .checked_add(governed)
            .ok_or_else(accounting_overflow)?;
        state.infallible_headroom_bytes = state
            .infallible_headroom_bytes
            .checked_add(headroom)
            .ok_or_else(accounting_overflow)?;
        state.held_bytes[holder as usize] = next;
        state.process_charge.grow_infallible(bytes as u64);
        if holder == MemoryHolder::Oracle {
            state.oracle_query_memory_used_bytes = state
                .oracle_query_memory_used_bytes
                .checked_add(governed)
                .ok_or_else(accounting_overflow)?;
            let used = state.oracle_memory_used();
            drop(state);
            record_oracle_memory_used(used);
        }
        Ok(GovernedMemoryCharge {
            governed_bytes: governed,
            headroom_bytes: headroom,
        })
    }

    /// Returns one exact pool-memory charge and wakes capacity waiters.
    ///
    /// Headroom is released before governed bytes so a consumer that overshot
    /// the cap gives that overshoot back first; only then does governed
    /// capacity reappear for the next fallible reservation.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] and poisons process resource
    /// health when any component of the charge exceeds the retained counters,
    /// because that means two owners believe they hold the same bytes.
    fn release_pool_memory(
        &self,
        holder: MemoryHolder,
        charge: GovernedMemoryCharge,
    ) -> Result<(), BifrostResourceError> {
        if charge.governed_bytes == 0 && charge.headroom_bytes == 0 {
            return Ok(());
        }
        let mut state = self.lock_state()?;
        let query_underflow = holder == MemoryHolder::Oracle
            && state.oracle_query_memory_used_bytes < charge.governed_bytes;
        if state.infallible_headroom_bytes < charge.headroom_bytes || query_underflow {
            return Err(self.poison_locked(&mut state, "pool memory release underflow"));
        }
        let held = self.apply_release_locked(&mut state, holder, charge.governed_bytes)?;
        state.infallible_headroom_bytes -= charge.headroom_bytes;
        state.process_charge.shrink(charge.headroom_bytes as u64);
        let oracle_used = (holder == MemoryHolder::Oracle).then(|| {
            state.oracle_query_memory_used_bytes -= charge.governed_bytes;
            state.oracle_memory_used()
        });
        drop(state);
        record_memory_transition(holder.label(), "released", held);
        if let Some(used) = oracle_used {
            record_oracle_memory_used(used);
        }
        Ok(())
    }

    /// Charges exact transport-body bytes against the shared cap.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Occupied`] without mutation when the
    /// shared cap cannot cover `bytes`, or a poison error for an untrustworthy
    /// ledger.
    pub(crate) fn try_charge_transport(&self, bytes: usize) -> Result<(), BifrostResourceError> {
        let mut state = self.lock_state()?;
        self.charge_locked(&mut state, MemoryHolder::Transport, bytes)
    }

    /// Returns exact transport-body bytes to the shared cap.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when the transport
    /// attribution cannot cover `bytes`.
    pub(crate) fn release_transport(&self, bytes: usize) -> Result<(), BifrostResourceError> {
        let mut state = self.lock_state()?;
        self.release_locked(&mut state, MemoryHolder::Transport, bytes)?;
        Ok(())
    }

    /// Returns bytes currently attributed to transport bodies.
    pub(crate) fn transport_used_bytes(&self) -> usize {
        self.lock_state()
            .map_or(0, |state| state.held(MemoryHolder::Transport))
    }

    /// Returns the process memory ledger this governor's cap is charged to.
    pub(crate) fn process_memory(&self) -> &wyrd_runtime::resources::ByteLedger {
        self.inner.process.memory()
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, ResourceState>, BifrostResourceError> {
        if let Some(reason) = self.inner.health.reason() {
            return Err(BifrostResourceError::Poisoned {
                detail: format!("resource health entered {reason:?}"),
            });
        }
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| BifrostResourceError::Poisoned {
                detail: "resource state lock is poisoned".to_owned(),
            })?;
        if state.poisoned {
            return Err(BifrostResourceError::Poisoned {
                detail: "a prior release invariant failed".to_owned(),
            });
        }
        Ok(state)
    }

    fn poison_locked(&self, state: &mut ResourceState, detail: &str) -> BifrostResourceError {
        // Log the cause here rather than relying on the returned error: callers
        // on cleanup and Drop paths routinely discard it, which is how the
        // originating imbalance has been lost before.
        tracing::error!(detail, "Bifrost resource accounting failed to reconcile");
        state.poisoned = true;
        self.inner
            .health
            .poison(BifrostResourcePoisonReason::Accounting);
        self.notify_oracle_capacity();
        BifrostResourceError::Poisoned {
            detail: detail.to_owned(),
        }
    }

    /// Marks the shared allocator untrustworthy after coupled accounting fails.
    pub(crate) fn poison(&self, detail: &'static str) {
        let reason = if detail.contains("runtime") {
            BifrostResourcePoisonReason::RuntimeOwner
        } else {
            BifrostResourcePoisonReason::Accounting
        };
        self.inner.health.poison(reason);
        if let Ok(mut state) = self.inner.state.lock() {
            state.poisoned = true;
            self.notify_oracle_capacity();
            tracing::error!(detail, "Bifrost resource accounting poisoned");
        } else {
            tracing::error!(detail, "Bifrost resource lock poisoned");
        }
    }
}

/// Move-only root-backed owner of exact Scribe memory and attribution.
#[derive(Debug)]
pub struct ScribeMemoryLease {
    /// Sole process authority that admitted this owner.
    root: BifrostResourceGovernor,
    /// Exact bytes retained by this owner.
    bytes: usize,
    /// Current lifecycle category attributed at the root.
    category: ScribeMemoryCategory,
    /// Optional shard attribution retained across ownership transformations.
    shard: Option<usize>,
    /// Whether ownership has already returned or transferred.
    released: bool,
}

impl ScribeMemoryLease {
    /// Returns the exact bytes retained by this owner.
    #[must_use]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Splits exact bytes into a second owner without new capacity admission.
    ///
    /// # Errors
    ///
    /// Returns an invalid-plan error when `bytes` exceeds this owner.
    pub(crate) fn split(&mut self, bytes: usize) -> Result<Self, BifrostResourceError> {
        if bytes > self.bytes {
            return Err(BifrostResourceError::InvalidPlan {
                detail: "Scribe lease split exceeds owned bytes".to_owned(),
            });
        }
        self.bytes -= bytes;
        Ok(Self {
            root: self.root.clone(),
            bytes,
            category: self.category,
            shard: self.shard,
            released: false,
        })
    }

    /// Merges an identically attributed sibling without changing root totals.
    ///
    /// # Errors
    ///
    /// Returns an invalid-plan error for a foreign root, differing attribution,
    /// or checked byte overflow. The supplied owner remains live on failure.
    pub(crate) fn merge(&mut self, mut other: Self) -> Result<(), BifrostResourceError> {
        if !Arc::ptr_eq(&self.root.inner, &other.root.inner)
            || self.category != other.category
            || self.shard != other.shard
        {
            return Err(BifrostResourceError::InvalidPlan {
                detail: "only sibling Scribe leases with identical attribution may merge"
                    .to_owned(),
            });
        }
        let merged_bytes = self
            .bytes
            .checked_add(other.bytes)
            .ok_or_else(accounting_overflow)?;
        self.bytes = merged_bytes;
        other.released = true;
        other.bytes = 0;
        Ok(())
    }

    /// Resizes this owner without an ingress sublimit for pure ownership tests.
    ///
    /// # Errors
    ///
    /// Returns a typed refusal without mutation when root capacity cannot cover
    /// growth, or a poison error when shrink accounting diverges.
    #[cfg(test)]
    fn resize(&mut self, bytes: usize) -> Result<(), BifrostResourceError> {
        self.resize_with_limit(bytes, None)
    }

    /// Resizes this owner while optionally enforcing an atomic Scribe sublimit.
    ///
    /// Growth performs real shared-cap admission and shrink returns the
    /// exact delta. The optional ingress ceiling is checked under the same root
    /// lock before any capacity or attribution mutation. Every successful size
    /// change advances the capacity epoch before waking waiters.
    ///
    /// # Errors
    ///
    /// Returns a typed refusal without mutation when growth exceeds the supplied
    /// limit or root capacity, or a poison error when shrink accounting diverges.
    fn resize_with_limit(
        &mut self,
        bytes: usize,
        limit_bytes: Option<usize>,
    ) -> Result<(), BifrostResourceError> {
        if bytes == self.bytes {
            return Ok(());
        }
        let mut state = self.root.lock_state()?;
        if bytes > self.bytes {
            self.grow_locked(&mut state, bytes - self.bytes, limit_bytes)?;
        } else {
            self.shrink_locked(&mut state, self.bytes - bytes)?;
        }
        self.bytes = bytes;
        Ok(())
    }

    /// Applies checked Scribe growth while the sole root state lock is held.
    ///
    /// # Errors
    ///
    /// Returns a capacity refusal or arithmetic error without mutating state.
    fn grow_locked(
        &self,
        state: &mut ResourceState,
        growth: usize,
        limit_bytes: Option<usize>,
    ) -> Result<(), BifrostResourceError> {
        let next_total = state
            .held(MemoryHolder::Scribe)
            .checked_add(growth)
            .ok_or_else(accounting_overflow)?;
        if limit_bytes.is_some_and(|limit| next_total > limit) {
            return Err(BifrostResourceError::Occupied {
                detail: "Scribe resize exceeds the ingress sublimit".to_owned(),
            });
        }
        let category = self.category as usize;
        let next_category = state.scribe_category_bytes[category]
            .checked_add(growth)
            .ok_or_else(accounting_overflow)?;
        let next_shard = self
            .shard
            .map(|shard| {
                state
                    .scribe_shard_bytes
                    .get(&shard)
                    .copied()
                    .unwrap_or_default()
                    .checked_add(growth)
                    .ok_or_else(accounting_overflow)
            })
            .transpose()?;
        self.root
            .charge_locked(state, MemoryHolder::Scribe, growth)?;
        state.scribe_category_bytes[category] = next_category;
        if let (Some(shard), Some(total)) = (self.shard, next_shard) {
            state.scribe_shard_bytes.insert(shard, total);
        }
        Ok(())
    }

    /// Applies checked Scribe shrinkage while the sole root state lock is held.
    ///
    /// # Errors
    ///
    /// Returns a poison error without releasing suspect capacity when any
    /// attribution counter cannot cover the requested shrink.
    fn shrink_locked(
        &self,
        state: &mut ResourceState,
        shrink: usize,
    ) -> Result<(), BifrostResourceError> {
        let category = self.category as usize;
        let shard_total = self.shard.map(|shard| {
            state
                .scribe_shard_bytes
                .get(&shard)
                .copied()
                .unwrap_or_default()
        });
        if state.held(MemoryHolder::Scribe) < shrink
            || state.scribe_category_bytes[category] < shrink
            || shard_total.is_some_and(|total| total < shrink)
        {
            return Err(self
                .root
                .poison_locked(state, "Scribe resize attribution underflow"));
        }
        self.root
            .release_locked(state, MemoryHolder::Scribe, shrink)?;
        state.scribe_category_bytes[category] -= shrink;
        if let Some(shard) = self.shard {
            let remaining = shard_total.unwrap_or_default() - shrink;
            if remaining == 0 {
                state.scribe_shard_bytes.remove(&shard);
            } else {
                state.scribe_shard_bytes.insert(shard, remaining);
            }
        }
        Ok(())
    }

    /// Reclassifies this owner without changing root capacity.
    ///
    /// # Errors
    ///
    /// Returns a poison error when the prior category cannot cover this owner.
    pub(crate) fn reclassify(
        &mut self,
        category: ScribeMemoryCategory,
    ) -> Result<(), BifrostResourceError> {
        if category == self.category {
            return Ok(());
        }
        let mut state = self.root.lock_state()?;
        let prior = self.category as usize;
        let next = category as usize;
        if state.scribe_category_bytes[prior] < self.bytes {
            return Err(self
                .root
                .poison_locked(&mut state, "Scribe category reclassification underflow"));
        }
        let next_bytes = state.scribe_category_bytes[next]
            .checked_add(self.bytes)
            .ok_or_else(accounting_overflow)?;
        state.scribe_category_bytes[prior] -= self.bytes;
        state.scribe_category_bytes[next] = next_bytes;
        self.category = category;
        Ok(())
    }

    /// Reclassifies this owner at the root under the historical lifecycle verb.
    ///
    /// # Errors
    ///
    /// Returns the stable Scribe error projection when attribution diverges.
    pub(crate) fn transfer_category(
        &mut self,
        category: ScribeMemoryCategory,
    ) -> Result<(), crate::contracts::ScribeError> {
        self.reclassify(category).map_err(scribe_resource_error)
    }

    /// Moves this owner's optional shard attribution under the root lock.
    ///
    /// # Errors
    ///
    /// Returns a stable Scribe internal error when prior shard attribution
    /// cannot cover the lease or checked destination arithmetic overflows.
    pub(crate) fn attach_shard(
        &mut self,
        shard: usize,
    ) -> Result<(), crate::contracts::ScribeError> {
        if self.shard == Some(shard) {
            return Ok(());
        }
        let mut state = self.root.lock_state().map_err(scribe_resource_error)?;
        let next = state
            .scribe_shard_bytes
            .get(&shard)
            .copied()
            .unwrap_or_default()
            .checked_add(self.bytes)
            .ok_or_else(|| crate::contracts::ScribeError::Internal {
                detail: "Scribe shard attribution overflowed".to_owned(),
            })?;
        if let Some(prior) = self.shard {
            let prior_bytes = state
                .scribe_shard_bytes
                .get(&prior)
                .copied()
                .unwrap_or_default();
            if prior_bytes < self.bytes {
                return Err(scribe_resource_error(
                    self.root
                        .poison_locked(&mut state, "Scribe shard reattribution underflow"),
                ));
            }
            let remaining = prior_bytes - self.bytes;
            if remaining == 0 {
                state.scribe_shard_bytes.remove(&prior);
            } else {
                state.scribe_shard_bytes.insert(prior, remaining);
            }
        }
        state.scribe_shard_bytes.insert(shard, next);
        self.shard = Some(shard);
        Ok(())
    }

    /// Clears shard identity before joining an aggregate owner.
    ///
    /// # Errors
    ///
    /// Returns a poison error when the prior shard attribution cannot cover
    /// this lease.
    pub(crate) fn clear_identity_attribution(&mut self) -> Result<(), BifrostResourceError> {
        let mut state = self.root.lock_state()?;
        if let Some(shard) = self.shard {
            let prior = state
                .scribe_shard_bytes
                .get(&shard)
                .copied()
                .unwrap_or_default();
            if prior < self.bytes {
                return Err(self
                    .root
                    .poison_locked(&mut state, "Scribe aggregate shard clear underflow"));
            }
            let remaining = prior - self.bytes;
            if remaining == 0 {
                state.scribe_shard_bytes.remove(&shard);
            } else {
                state.scribe_shard_bytes.insert(shard, remaining);
            }
            self.shard = None;
        }
        Ok(())
    }

    /// Resizes maintenance ownership through the same root transaction.
    ///
    /// Maintenance work such as claim assembly holds one lease per workspace
    /// and settles it to that workspace's current bytes, so growth is refused
    /// by the shared cap exactly as a fresh maintenance reservation would be.
    ///
    /// # Errors
    ///
    /// Returns the stable Scribe busy projection when the shared cap cannot
    /// cover growth, or the internal projection on accounting poison.
    pub(crate) fn resize_maintenance(
        &mut self,
        bytes: usize,
    ) -> Result<(), crate::contracts::ScribeError> {
        self.resize_with_limit(bytes, None)
            .map_err(scribe_resource_error)
    }

    /// Resizes ingress ownership through the same root transaction.
    ///
    /// # Errors
    ///
    /// Returns the stable Scribe error projection on role-ceiling overflow,
    /// refusal, or poison.
    pub(crate) fn resize_ingress(
        &mut self,
        bytes: usize,
    ) -> Result<(), crate::contracts::ScribeError> {
        let ingress_limit = self.root.plan().managed_memory_bytes;
        self.resize_with_limit(bytes, Some(ingress_limit))
            .map_err(scribe_resource_error)
    }

    /// Validates that this owner can release `bytes` without mutation.
    ///
    /// # Errors
    ///
    /// Returns a stable internal error and poisons the root on underflow.
    pub(crate) fn preflight_release(
        &self,
        bytes: usize,
    ) -> Result<(), crate::contracts::ScribeError> {
        if self.bytes < bytes {
            self.root.poison("Scribe lease preflight underflow");
            return Err(crate::contracts::ScribeError::Internal {
                detail: "Scribe lease preflight underflow".to_owned(),
            });
        }
        Ok(())
    }

    /// Transfers exact bytes between sibling category owners without admission.
    ///
    /// # Errors
    ///
    /// Returns a stable internal error when roots differ, the source cannot
    /// cover the transfer, or destination arithmetic overflows.
    pub(crate) fn transfer_bytes_to(
        &mut self,
        other: &mut Self,
        bytes: usize,
    ) -> Result<(), crate::contracts::ScribeError> {
        if !Arc::ptr_eq(&self.root.inner, &other.root.inner) || self.bytes < bytes {
            self.root
                .poison("Scribe category transfer ownership mismatch");
            return Err(crate::contracts::ScribeError::Internal {
                detail: "Scribe category transfer ownership mismatch".to_owned(),
            });
        }
        let target = other.bytes.checked_add(bytes).ok_or_else(|| {
            crate::contracts::ScribeError::Internal {
                detail: "Scribe category transfer overflowed".to_owned(),
            }
        })?;
        let mut child = self.split(bytes).map_err(scribe_resource_error)?;
        child.transfer_category(other.category)?;
        other.merge(child).map_err(scribe_resource_error)?;
        debug_assert_eq!(other.bytes, target);
        Ok(())
    }

    /// Poisons the sole root after a lease-level invariant failure.
    pub(crate) fn poison(&self) {
        self.root.poison("Scribe lease invariant failed");
    }

    /// Reports whether this lease's sole root has entered fail-stop health.
    ///
    /// Shard owners use this observation to stop advancing admitted work after
    /// an unresolved durable-control ambiguity while retaining the exact
    /// generation owner for restart reconciliation.
    #[must_use]
    pub(crate) fn is_poisoned(&self) -> bool {
        self.root.inner.health.reason().is_some()
    }

    /// Returns this owner's exact root capacity and attribution once.
    ///
    /// # Errors
    ///
    /// Returns a poison error and retains suspect capacity when any root
    /// projection cannot cover the lease.
    fn release(&mut self) -> Result<(), BifrostResourceError> {
        if self.released {
            return Ok(());
        }
        let mut state = self.root.lock_state()?;
        let category = self.category as usize;
        let shard_bytes = self.shard.map(|shard| {
            state
                .scribe_shard_bytes
                .get(&shard)
                .copied()
                .unwrap_or_default()
        });
        if state.held(MemoryHolder::Scribe) < self.bytes
            || state.scribe_category_bytes[category] < self.bytes
            || shard_bytes.is_some_and(|bytes| bytes < self.bytes)
        {
            return Err(self
                .root
                .poison_locked(&mut state, "Scribe lease release attribution mismatch"));
        }
        self.root
            .release_locked(&mut state, MemoryHolder::Scribe, self.bytes)?;
        state.scribe_category_bytes[category] -= self.bytes;
        if let Some(shard) = self.shard {
            let remaining = shard_bytes.unwrap_or_default() - self.bytes;
            if remaining == 0 {
                state.scribe_shard_bytes.remove(&shard);
            } else {
                state.scribe_shard_bytes.insert(shard, remaining);
            }
        }
        self.released = true;
        Ok(())
    }
}

impl Drop for ScribeMemoryLease {
    /// Returns exact root ownership and poisons rather than releasing on mismatch.
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            tracing::error!(%error, "Scribe root lease cleanup failed");
        }
    }
}

/// Divisor applied to the node's configured `managed_memory_bytes` to derive
/// the retained-byte ceiling of the shared cross-query [`DecodeBufferDepot`].
///
/// Equals `1 / 16` of the `managed_memory_bytes / 2` Oracle query budget
/// (`managed_memory_bytes / 32`), scaling strictly proportionally with the
/// configured memory budget with zero hardcoded ceiling.
pub const DECODE_DEPOT_MANAGED_MEMORY_DIVISOR: usize = 32;

/// Derives the retained-byte ceiling of a [`DecodeBufferDepot`] directly from
/// the configured `managed_memory_bytes` budget (`managed_memory_bytes / 32`).
///
/// Scales strictly proportionally with `managed_memory_bytes` with zero
/// hardcoded cap and returns `0` when `managed_memory_bytes == 0`.
#[must_use]
pub const fn derive_decode_depot_budget(managed_memory_bytes: usize) -> usize {
    managed_memory_bytes / DECODE_DEPOT_MANAGED_MEMORY_DIVISOR
}

/// Inner state of a shared, pool-governed cross-query [`DecodeBufferDepot`].
#[derive(Debug)]
struct DecodeBufferDepotInner {
    /// Per-size-class spinlocked recycling allocator retaining freed Vortex
    /// decode buffers across queries. Starts suspended (`max_retained_bytes == 0`)
    /// until activated on scan attach, and returns to `0` on trim/pressure/drop.
    recycler: vortex::array::memory::RecyclingBufferAllocator,
    /// Budget-derived capacity (`managed_memory_bytes / 32`) reserved in both
    /// [`ResourceState`] and the process memory ledger while active.
    configured_budget_bytes: usize,
    /// Weak link to the owning [`ResourceGovernorInner`] for activation and
    /// trim transitions (zero strong back-reference, preventing `Arc` cycles).
    governor: Weak<ResourceGovernorInner>,
}

impl Drop for DecodeBufferDepotInner {
    fn drop(&mut self) {
        self.recycler.set_max_retained_bytes(0);
    }
}

/// Shared, pool-governed cross-query depot of parked Vortex decode buffers.
///
/// Owned by [`BifrostResourceGovernor`] and shared across all hot, staged, and
/// distributed scans on the same resource root (both Oracle and Scribe-only
/// pods) so consecutive queries reuse warm decode buffers with zero backing
/// allocations and zero global governor mutex on warm `allocate()` /
/// `deallocate()` calls. Starts suspended at `0` bytes; activates lazily on
/// scan attach by reserving its budget-derived capacity (`managed_memory_bytes / 32`)
/// in both [`ResourceState`] and the process memory ledger, and atomically
/// suspends (`set_max_retained_bytes(0)`) and releases 100% of its reservation
/// under memory pressure, explicit [`Self::trim`] / [`Self::clear`], or owner
/// drop.
#[derive(Debug, Clone)]
pub struct DecodeBufferDepot {
    /// Shared depot state dropped when the owning governor and all handles drop.
    inner: Arc<DecodeBufferDepotInner>,
}

impl DecodeBufferDepot {
    /// Creates a new suspended [`DecodeBufferDepot`] with configured budget
    /// `configured_budget_bytes` governed by `governor`.
    #[must_use]
    fn new(configured_budget_bytes: usize, governor: Weak<ResourceGovernorInner>) -> Self {
        Self {
            inner: Arc::new(DecodeBufferDepotInner {
                recycler: vortex::array::memory::RecyclingBufferAllocator::new(0),
                configured_budget_bytes,
                governor,
            }),
        }
    }

    /// Activates this depot if suspended by reserving its configured capacity
    /// in both [`ResourceState`] and the process memory ledger and raising the
    /// underlying recycler's `max_retained_bytes` to that capacity.
    ///
    /// Fast-paths via a single atomic load once active; if memory is already
    /// tight, leaves the depot suspended at `0` bytes without failing the scan.
    pub fn activate(&self) {
        if let Some(gov) = self.inner.governor.upgrade() {
            BifrostResourceGovernor { inner: gov }.activate_decode_depot();
        }
    }

    /// Wraps this depot's recycling allocator directly in a
    /// [`vortex::array::memory::BufferAllocatorRef`] for forked scan session
    /// injection with zero global mutex on warm allocations or deallocations.
    #[must_use]
    pub fn as_allocator_ref(&self) -> vortex::array::memory::BufferAllocatorRef {
        self.inner.recycler.as_allocator_ref()
    }

    /// Returns the budget-derived maximum retained backing bytes configured
    /// for this depot (`managed_memory_bytes / 32`).
    #[must_use]
    pub fn max_retained_bytes(&self) -> usize {
        self.inner.configured_budget_bytes
    }

    /// Returns the live parked backing bytes currently retained by this depot
    /// via a single atomic load.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.inner.recycler.stats().retained_bytes
    }

    /// Returns a point-in-time snapshot of allocation, reuse, and retention
    /// counters for this depot.
    #[must_use]
    pub fn stats(&self) -> vortex::array::memory::RecyclingBufferAllocatorStats {
        self.inner.recycler.stats()
    }

    /// Resets monotonic allocation/hit/miss counters while preserving retained
    /// buffers (test-only helper).
    #[cfg(test)]
    pub fn reset_stats(&self) {
        self.inner.recycler.reset_stats();
    }

    /// Returns the exact governed capacity currently reserved by this depot
    /// in both [`ResourceState`] and the process memory ledger (`0` while
    /// suspended, trimmed, or dropped).
    #[must_use]
    pub fn reserved_bytes(&self) -> usize {
        self.inner.governor.upgrade().map_or(0, |gov| {
            gov.decode_depot_reserved_bytes
                .load(std::sync::atomic::Ordering::Acquire)
        })
    }

    /// Suspends parking (`max_retained_bytes = 0`), frees all parked decode
    /// buffers back to the global allocator, and releases 100% of the depot's
    /// governed reservation from both [`ResourceState`] and the process memory
    /// ledger.
    pub fn trim(&self) {
        self.inner.recycler.set_max_retained_bytes(0);
        if let Some(gov) = self.inner.governor.upgrade() {
            BifrostResourceGovernor { inner: gov }.release_decode_depot_reservation();
        }
    }

    /// Suspends parking, frees all parked decode buffers, and releases the
    /// governed reservation (alias for [`Self::trim`]).
    pub fn clear(&self) {
        self.trim();
    }
}

/// Focused issuer for retained decoded-metadata bytes.
///
/// Footer decodes charge nothing up front: the decode itself is bounded by the
/// node's one storage-request semaphore, and only the metadata the cache keeps
/// afterwards is charged, at its actual size.
#[derive(Debug, Clone)]
pub struct OracleMetadataResources {
    /// Shared Oracle role authority; callers cannot request arbitrary bytes.
    governor: BifrostResourceGovernor,
}

impl OracleMetadataResources {
    /// Returns the shared, pool-governed cross-query [`DecodeBufferDepot`]
    /// owned by this resource root.
    #[must_use]
    pub fn decode_depot(&self) -> DecodeBufferDepot {
        self.governor.decode_depot()
    }

    /// Captures exact live ownership across every role sharing this root.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when a trustworthy live
    /// snapshot is unavailable.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Result<ResourceSnapshot, BifrostResourceError> {
        self.governor.snapshot()
    }

    /// Returns the exact bytes currently charged to the process memory ledger
    /// (test-only helper).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn process_memory_used_bytes(&self) -> u64 {
        self.governor.inner.process.memory().used()
    }

    /// Reserves exact retained-metadata bytes against the same shared pool.
    ///
    /// This is the ownership of bytes the node intends to keep and share after
    /// a decode returns. It spends the one Oracle managed-memory root, which is
    /// what stops a decoded-metadata cache from becoming a second, ungoverned
    /// memory pool beside the queries it serves.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Occupied`] when the remaining room in
    /// the shared cap cannot cover `bytes`, or a poison/invalid-plan error
    /// when root accounting or role configuration is not trustworthy.
    pub fn try_reserve_metadata(
        &self,
        bytes: usize,
    ) -> Result<MetadataReservation, BifrostResourceError> {
        let lease = self.governor.try_acquire_oracle_memory(bytes)?;
        Ok(MetadataReservation { lease })
    }
}

/// Non-cloneable ownership of retained decoded-metadata bytes.
///
/// Held by the cache entry and by every borrower of that entry's metadata
/// through one shared `Arc`, so the charge returns to the shared pool only when
/// the last of them is gone. That coupling is the point: evicting an entry
/// whose decoded metadata a running query still holds must not tell the root
/// those bytes are free, because they are not.
#[derive(Debug)]
pub struct MetadataReservation {
    /// Exact floor-first root-memory ownership for the retained bytes.
    lease: OracleMemoryLease,
}

impl MetadataReservation {
    /// Returns the exact bytes this reservation owns.
    #[must_use]
    pub const fn bytes(&self) -> usize {
        self.lease.bytes
    }
}

/// One pool reservation split into governed cap bytes and process headroom.
///
/// `DataFusion` requires an infallible growth path, so a consumer can hold
/// bytes the shared cap did not have room for. Keeping the split on the
/// charge is what makes every byte releasable exactly once: governed bytes
/// return to the holder's attribution, headroom bytes return to the explicit
/// overshoot counter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GovernedMemoryCharge {
    /// Bytes charged against the shared Bifrost cap.
    governed_bytes: usize,
    /// Bytes held above that capacity through the infallible path.
    headroom_bytes: usize,
}

impl GovernedMemoryCharge {
    /// Returns every byte this charge holds, governed or not.
    const fn total(self) -> usize {
        self.governed_bytes.saturating_add(self.headroom_bytes)
    }
}

/// The pod's one governed `DataFusion` memory pool.
///
/// Every Oracle query, Oracle and Scribe follower, operator, exchange, and
/// Forge rewrite reservation competes beneath this single tracked
/// [`FairSpillPool`] sized at the shared cap while the governor keeps the one
/// process ledger. A per-query or per-attempt view above it enforces that
/// owner's ceiling and carries the holder its bytes are attributed to.
#[derive(Debug)]
pub(crate) struct GovernedMemoryRoot {
    /// Shared spill-fair pool that arbitrates every consumer of this holder.
    ///
    /// Concrete so a refusal can report the pod's largest consumers.
    pool: Arc<TrackConsumersPool<FairSpillPool>>,
    /// Process ledger charged in lockstep with that pool.
    governor: BifrostResourceGovernor,
    /// Cooperative maximum: the shared Bifrost cap.
    ///
    /// No root-wide lock serializes operations: each view's ledger lock makes
    /// one query's ledger, governor, and pool steps atomic for that query, and
    /// the governor and the pool each guard their own state. Operations of
    /// different queries may interleave between those steps; the only effect
    /// is that a charge another query is about to roll back can refuse a
    /// concurrent growth near the cap, which `DataFusion` handles by spilling.
    limit_bytes: usize,
}

impl GovernedMemoryRoot {
    /// Builds the pod's one pool at the shared Bifrost cap.
    fn new(governor: BifrostResourceGovernor) -> Self {
        let limit_bytes = governor.plan().managed_memory_bytes;
        Self {
            pool: tracked_pool(limit_bytes),
            governor,
            limit_bytes,
        }
    }

    /// Returns the immutable cooperative maximum this root arbitrates.
    pub(crate) const fn limit_bytes(&self) -> usize {
        self.limit_bytes
    }

    /// Returns the aggregate bytes every consumer of this pool holds.
    pub(crate) fn reserved(&self) -> usize {
        self.pool.reserved()
    }

    /// Issues one owner's private view over this shared pool.
    ///
    /// The view owns only a ceiling, the holder its charges are attributed to,
    /// and its own consumer ledger; it allocates nothing of its own, so two
    /// views can never sum above the pool. It records its peak into
    /// `peak_bytes`, shared with the owner that issued it.
    fn query_view(
        self: &Arc<Self>,
        holder: MemoryHolder,
        ceiling_bytes: usize,
        peak_bytes: &Arc<AtomicUsize>,
    ) -> Arc<dyn MemoryPool> {
        Arc::new(GovernedMemoryView {
            root: Arc::clone(self),
            holder,
            ceiling_bytes,
            ledger: Mutex::new(GovernedMemoryLedger::default()),
            peak_bytes: Arc::clone(peak_bytes),
        })
    }

    /// Grows one consumer fallibly through query, governor, and pool in order.
    ///
    /// Refusal happens before any mutation when the query ceiling cannot cover
    /// the request; a later refusal from the governor or the shared pool rolls
    /// the completed steps back in reverse order, so a refused growth retains
    /// no bytes anywhere.
    ///
    /// # Errors
    ///
    /// Returns `DataFusion` resource exhaustion when the query ceiling, the
    /// governed process root, or the shared pool cannot cover `additional`.
    fn try_grow(
        &self,
        view: &GovernedMemoryView,
        reservation: &MemoryReservation,
        additional: usize,
    ) -> Result<(), DataFusionError> {
        let mut ledger = view.lock_ledger()?;
        let next_total = ledger.total.checked_add(additional).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("Oracle query memory overflowed".to_owned())
        })?;
        if next_total > view.ceiling_bytes {
            return Err(DataFusionError::ResourcesExhausted(format!(
                "Oracle query memory ceiling of {} bytes exhausted: {} requested {additional} \
                 bytes with {} held by the query; top pod consumers: {}",
                view.ceiling_bytes,
                reservation.consumer().name(),
                ledger.total,
                self.pool.report_top(5)
            )));
        }
        let charge = self
            .governor
            .try_reserve_pool_memory(view.holder, additional)
            .map_err(|error| root_growth_refusal(&error))?;
        if let Err(error) = self.pool.try_grow(reservation, additional) {
            // Reverse order: the governor charge is the only completed step.
            let _ = self.governor.release_pool_memory(view.holder, charge);
            return Err(error);
        }
        ledger.charge(reservation.consumer().id(), charge);
        ledger.total = next_total;
        view.observe(ledger.total);
        Ok(())
    }

    /// Grows one consumer through the path `DataFusion` does not let fail.
    ///
    /// Bytes above the governed root, or above this query's remaining ceiling,
    /// are still resident, so the governor records them as this consumer's
    /// headroom charge rather than dropping them. The ceiling bound is what
    /// keeps an idle pod from letting one query govern more than its immutable
    /// grant. The ledger keeps the same split, so a query that overshoots here
    /// is refused any further fallible growth and gives its headroom back first
    /// on shrink.
    fn grow(&self, view: &GovernedMemoryView, reservation: &MemoryReservation, additional: usize) {
        let Ok(mut ledger) = view.lock_ledger() else {
            return;
        };
        let remaining_ceiling = view.ceiling_bytes.saturating_sub(ledger.governed);
        let charge = match self.governor.reserve_pool_memory_infallible(
            view.holder,
            additional,
            remaining_ceiling,
        ) {
            Ok(charge) => charge,
            Err(error) => {
                tracing::error!(%error, "Oracle infallible growth could not be accounted");
                return;
            }
        };
        self.pool.grow(reservation, additional);
        ledger.charge(reservation.consumer().id(), charge);
        ledger.total = ledger.total.saturating_add(additional);
        view.observe(ledger.total);
    }

    /// Releases bytes from the shared pool, the governor, and the query ledger.
    ///
    /// This is the only callback that returns successful bytes. Headroom is
    /// released before governed bytes so an overshooting consumer gives back
    /// its overshoot first.
    fn shrink(&self, view: &GovernedMemoryView, reservation: &MemoryReservation, shrink: usize) {
        let Ok(mut ledger) = view.lock_ledger() else {
            return;
        };
        self.pool.shrink(reservation, shrink);
        let released = ledger.release(reservation.consumer().id(), shrink);
        if let Err(error) = self.governor.release_pool_memory(view.holder, released) {
            tracing::error!(%error, "Oracle memory release could not be reconciled");
        }
        ledger.total = ledger.total.saturating_sub(shrink);
    }
}

/// Per-consumer and aggregate bytes one query view currently holds.
#[derive(Debug, Default)]
struct GovernedMemoryLedger {
    /// Aggregate bytes held by this query, checked against its ceiling.
    total: usize,
    /// Bytes of `total` charged against the governed shared pool.
    ///
    /// Infallible growth bounds its governed component by the ceiling this
    /// counter has left, so the remainder becomes explicit process headroom.
    governed: usize,
    /// Governed/headroom split per process-unique `MemoryConsumer::id()`.
    consumers: BTreeMap<usize, GovernedMemoryCharge>,
}

impl GovernedMemoryLedger {
    /// Adds one accepted charge to a consumer's retained split.
    fn charge(&mut self, consumer: usize, charge: GovernedMemoryCharge) {
        self.governed = self.governed.saturating_add(charge.governed_bytes);
        let entry = self.consumers.entry(consumer).or_default();
        entry.governed_bytes = entry.governed_bytes.saturating_add(charge.governed_bytes);
        entry.headroom_bytes = entry.headroom_bytes.saturating_add(charge.headroom_bytes);
    }

    /// Removes `bytes` from one consumer, headroom first, and reports the split.
    fn release(&mut self, consumer: usize, bytes: usize) -> GovernedMemoryCharge {
        let Some(entry) = self.consumers.get_mut(&consumer) else {
            return GovernedMemoryCharge::default();
        };
        let headroom = entry.headroom_bytes.min(bytes);
        let governed = entry.governed_bytes.min(bytes - headroom);
        entry.headroom_bytes -= headroom;
        entry.governed_bytes -= governed;
        self.governed = self.governed.saturating_sub(governed);
        if entry.total() == 0 {
            self.consumers.remove(&consumer);
        }
        GovernedMemoryCharge {
            governed_bytes: governed,
            headroom_bytes: headroom,
        }
    }
}

/// One query's private view over the shared Oracle memory root.
///
/// It owns a ceiling and a ledger, never capacity: every registration and
/// reservation is forwarded to the root so the shared pool can arbitrate
/// fairly across all live queries while this view refuses anything past this
/// query's own grant.
#[derive(Debug)]
struct GovernedMemoryView {
    /// Shared root that owns the pool and the process ledger.
    root: Arc<GovernedMemoryRoot>,
    /// Holder every charge through this view is attributed to.
    holder: MemoryHolder,
    /// Immutable maximum governed bytes this query may hold.
    ceiling_bytes: usize,
    /// This query's consumer split and aggregate counter.
    ledger: Mutex<GovernedMemoryLedger>,
    /// Query-local observed peak, read by capacity journeys.
    peak_bytes: Arc<AtomicUsize>,
}

impl GovernedMemoryView {
    /// Locks this view's ledger, refusing rather than panicking on poison.
    fn lock_ledger(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, GovernedMemoryLedger>, DataFusionError> {
        self.ledger.lock().map_err(|_| {
            DataFusionError::ResourcesExhausted("Oracle query memory ledger is poisoned".to_owned())
        })
    }

    /// Records the query-local peak after a successful growth operation.
    fn observe(&self, total: usize) {
        self.peak_bytes
            .fetch_max(total, std::sync::atomic::Ordering::AcqRel);
    }
}

impl std::fmt::Display for GovernedMemoryView {
    /// Renders the pool name `DataFusion` reports in exhaustion errors.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("oracle_shared_root")
    }
}

impl MemoryPool for GovernedMemoryView {
    /// Returns the stable pool name `DataFusion` attributes reservations to.
    fn name(&self) -> &'static str {
        "oracle_shared_root"
    }

    /// Registers this query's consumer with the shared root.
    fn register(&self, consumer: &MemoryConsumer) {
        self.root.pool.register(consumer);
    }

    /// Forwards removal; sibling consumers may still hold bytes.
    fn unregister(&self, consumer: &MemoryConsumer) {
        self.root.pool.unregister(consumer);
        if let Ok(mut ledger) = self.lock_ledger()
            && ledger
                .consumers
                .get(&consumer.id())
                .is_none_or(|charge| charge.total() == 0)
        {
            ledger.consumers.remove(&consumer.id());
        }
    }

    /// Charges infallible growth to the query, governor, and shared pool.
    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        self.root.grow(self, reservation, additional);
    }

    /// Returns bytes to the shared pool, the governor, and this query.
    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        self.root.shrink(self, reservation, shrink);
    }

    /// Refuses at this query's ceiling or at the governed process root.
    fn try_grow(
        &self,
        reservation: &MemoryReservation,
        additional: usize,
    ) -> datafusion::error::Result<()> {
        self.root.try_grow(self, reservation, additional)
    }

    /// Returns every byte this query holds, governed or headroom.
    fn reserved(&self) -> usize {
        self.lock_ledger().map_or(0, |ledger| ledger.total)
    }

    /// Reports the immutable maximum governed allocation for this query.
    fn memory_limit(&self) -> MemoryLimit {
        MemoryLimit::Finite(self.ceiling_bytes)
    }
}

impl Drop for GovernedMemoryView {
    /// Fails the process closed when a query view is dropped holding bytes.
    fn drop(&mut self) {
        let held = self.ledger.lock().map_or(0, |ledger| ledger.total);
        if held != 0 {
            self.root
                .governor
                .poison("Oracle query memory view dropped while holding bytes");
        }
    }
}

/// Projects a governed-root refusal onto `DataFusion`'s typed exhaustion error.
fn root_growth_refusal(error: &BifrostResourceError) -> DataFusionError {
    DataFusionError::ResourcesExhausted(error.to_string())
}

/// Internal exact Oracle shared-cap lease shared by the two public shapes.
#[derive(Debug)]
struct OracleMemoryLease {
    /// Total Oracle bytes owned by this lease.
    bytes: usize,
    /// Root ledger that issued the ownership.
    governor: BifrostResourceGovernor,
    /// Whether exact ownership has already returned to the root.
    released: bool,
}

impl OracleMemoryLease {
    /// Returns exact counters once and poisons on any ownership mismatch.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when the retained Oracle
    /// attribution cannot cover this lease.
    fn release(&mut self) -> Result<(), BifrostResourceError> {
        if self.released {
            return Ok(());
        }
        let mut state = self.governor.lock_state()?;
        let plan = self.governor.plan();
        self.governor
            .release_locked(&mut state, MemoryHolder::Oracle, self.bytes)?;
        record_oracle_capacity(&state, &plan, self.governor.oracle_class_split());
        self.released = true;
        Ok(())
    }
}

impl Drop for OracleMemoryLease {
    /// Returns the exact shared-cap ownership and poisons on divergence.
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            tracing::error!(%error, "Oracle role resource cleanup failed");
        }
    }
}

/// Query-lifetime Oracle memory, slot, and adaptive parallelism owner.
#[derive(Debug)]
pub struct OracleQueryResources {
    /// Scheduling class charged by this query owner.
    query_class: QueryClass,
    /// The query's one execution, issued with its grant.
    ///
    /// Its memory ceiling is derived once at admission by
    /// [`BifrostResourceGovernor::oracle_memory_grant`] and held for the
    /// query's life; admission charges no memory of its own, so the ceiling is
    /// the most the query's consumers may grow to, never a resident
    /// reservation. Its runtime spills up to [`oracle_query_spill_limit`]
    /// beneath the pod's spill owner, and every leader, fragment, and stage
    /// session of this query executes on it.
    execution: OracleExecution,
    /// Largest reservation this query's own pool has held, in bytes.
    ///
    /// Query-local rather than process-global: a journey that runs several
    /// queries concurrently needs each one's peak attributable to the grant it
    /// was admitted under. Only the observing pool wrapper writes it, so it
    /// stays zero on a build without `test-support`.
    memory_peak_bytes: Arc<AtomicUsize>,
    governor: BifrostResourceGovernor,
    released: bool,
    /// Leader-local admission charge returned with this owner's slots.
    ///
    /// Opaque on purpose: the governor never inspects it, it only drops it
    /// after the slot units return and before the capacity wake, so a queued
    /// leader woken by that wake sees the slot and its tenant charge free
    /// together. A remote follower's owner carries none.
    admission_charge: Option<Box<dyn std::any::Any + Send + Sync>>,
    /// Test-tier park this query claimed at admission, if a journey armed one.
    #[cfg(feature = "test-support")]
    pub(crate) park: Option<Arc<OracleQueryPark>>,
}

impl OracleQueryResources {
    /// Attaches the leader-local admission charge this owner returns on release.
    ///
    /// Oracle admission calls this once, under its own lock, immediately after
    /// the governor grants the slot charge. The charge's drop is its release:
    /// it runs exactly once, after the slot units return and before queued
    /// admission is woken. A later call replaces and drops the earlier charge.
    pub(crate) fn attach_admission_charge(&mut self, charge: Box<dyn std::any::Any + Send + Sync>) {
        self.admission_charge = Some(charge);
    }

    /// Returns the execution every session of this query runs under.
    #[must_use]
    pub const fn execution(&self) -> &OracleExecution {
        &self.execution
    }

    /// Returns the query-local counter the observing pool records peaks into.
    ///
    /// The counter is shared, not copied: an owner that transfers this envelope
    /// away still names the same peak the pool keeps updating.
    #[must_use]
    pub fn memory_peak_bytes(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.memory_peak_bytes)
    }

    /// Splits one named memory child from the already admitted query pool.
    ///
    /// # Errors
    ///
    /// Returns `DataFusion` resource exhaustion when sibling children have
    /// consumed the query owner. This never admits capacity at the root again.
    pub fn try_split_memory(
        &self,
        consumer: &'static str,
        bytes: usize,
    ) -> Result<OracleQueryMemoryReservation, DataFusionError> {
        OracleQueryMemoryReservation::try_new(
            self.execution.memory_pool(),
            self.governor.clone(),
            consumer,
            bytes,
        )
    }

    /// Releases the query envelope's slot.
    ///
    /// A nested child that is still being torn down keeps its own reference to
    /// the query's memory view, so its bytes return through the shared root as
    /// it shrinks; the view's drop is what poisons on bytes that never return.
    /// Slot units return under the governor lock; the attached admission
    /// charge is then dropped outside it, and only after both is the Oracle
    /// capacity wake sent, so queued admission is reconsidered once with the
    /// whole query's capacity already free.
    ///
    /// # Errors
    ///
    /// Returns a poison error when root counters diverge.
    fn release(&mut self) -> Result<(), BifrostResourceError> {
        if self.released {
            return Ok(());
        }
        let mut state = self.governor.lock_state()?;
        let class_count = match self.query_class {
            QueryClass::Interactive => state.oracle_interactive_queries,
            QueryClass::Analytical => state.oracle_analytical_queries,
        };
        // Query memory is released by the shared root as each consumer shrinks,
        // so this owner returns only what it actually charged: its one slot,
        // which is its place in the live query counters.
        if class_count == 0 {
            return Err(self
                .governor
                .poison_locked(&mut state, "Oracle query release underflow"));
        }
        match self.query_class {
            QueryClass::Interactive => state.oracle_interactive_queries -= 1,
            QueryClass::Analytical => state.oracle_analytical_queries -= 1,
        }
        BifrostResourceGovernor::advance_oracle_capacity(&mut state);
        record_memory_transition("oracle", "released", state.held(MemoryHolder::Oracle));
        record_oracle_capacity(
            &state,
            &self.governor.plan(),
            self.governor.oracle_class_split(),
        );
        self.released = true;
        drop(state);
        // After the slots return and before the wake: the admission charge
        // takes the admission lock, which is ordered before the governor lock,
        // so it must not run under the state lock above; and the wake below is
        // what reconsiders queued work, so the charge must already be free.
        drop(self.admission_charge.take());
        self.governor.notify_oracle_capacity();
        Ok(())
    }
}

/// Query-local ownership registered in the same pool as `DataFusion` operators.
///
/// The reservation is a nested accounting owner inside an already-admitted
/// pod envelope. It never charges the pod governor a second time.
#[derive(Debug)]
pub struct OracleQueryMemoryReservation {
    reservation: MemoryReservation,
    governor: BifrostResourceGovernor,
}

impl OracleQueryMemoryReservation {
    /// Registers one named query consumer and reserves its exact byte owner.
    ///
    /// # Errors
    ///
    /// Returns `DataFusion`'s typed resource-exhaustion error when the aggregate
    /// query pool cannot grow by `bytes`; failed growth retains no bytes.
    pub(crate) fn try_new(
        pool: &Arc<dyn MemoryPool>,
        governor: BifrostResourceGovernor,
        consumer: &'static str,
        bytes: usize,
    ) -> Result<Self, DataFusionError> {
        let reservation = MemoryConsumer::new(consumer).register(pool);
        reservation.try_grow(bytes)?;
        Ok(Self {
            reservation,
            governor,
        })
    }

    /// Returns the exact bytes retained by this query-local owner.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.reservation.size()
    }

    /// Fails closed when telemetry and query-pool ownership diverge.
    pub fn poison(&self) {
        self.governor
            .poison("Oracle query memory telemetry diverged");
    }
}

impl Drop for OracleQueryResources {
    /// Releases the complete envelope exactly once and poisons on corruption.
    ///
    /// The query's spill directory goes with it, even when the release itself
    /// fails: a directory is disk, not governed memory, and keeping it would
    /// only add a second residue to the one the poison already reports.
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            tracing::error!(%error, "Oracle query resource cleanup failed");
        }
        self.execution.remove_spill_directories();
    }
}

impl ResourcePlan {
    /// Returns the Oracle partition sizing this plan resolves.
    #[must_use]
    pub const fn oracle_partitioning(&self) -> OraclePartitioning {
        OraclePartitioning::new(self.effective_cpu, self.oracle_partition_scan_bytes)
    }
}

/// Most bytes one Oracle query or worker fragment may spill on this pod.
///
/// Half the resolved scratch limit, mirroring [`oracle_query_memory_limit`]:
/// one query may spill as far as it may grow, and a second concurrent spill
/// still has room. Each query's own disk manager enforces it.
#[must_use]
pub const fn oracle_query_spill_limit(scratch_limit_bytes: u64) -> u64 {
    scratch_limit_bytes / 2
}

/// Refuses a detected pod memory limit below [`MIN_POD_MEMORY_BYTES`].
///
/// # Errors
///
/// Returns [`BifrostResourceError::InvalidPlan`] naming the detected and
/// required bytes when `memory_limit_bytes` is below the floor.
fn require_pod_memory_floor(memory_limit_bytes: usize) -> Result<(), BifrostResourceError> {
    if memory_limit_bytes < MIN_POD_MEMORY_BYTES {
        return Err(BifrostResourceError::InvalidPlan {
            detail: format!(
                "pod memory {memory_limit_bytes} bytes is below the \
                 {MIN_POD_MEMORY_BYTES}-byte Wyrd minimum"
            ),
        });
    }
    Ok(())
}

/// Memory limit one Oracle query may grow into on a pod with this managed budget.
///
/// Half the managed budget, never below [`ORACLE_PARTITION_MEMORY_BYTES`], and never above the
/// budget itself. It is not divided by concurrency or partitions.
#[must_use]
pub fn oracle_query_memory_limit(managed_memory_bytes: usize) -> usize {
    (managed_memory_bytes / 2)
        .max(ORACLE_PARTITION_MEMORY_BYTES)
        .min(managed_memory_bytes)
}

/// Fixed execution batch size for every Oracle session.
///
/// 16,384 rows amortizes per-batch DataFusion operator dispatch and vector
/// setup on wide analytical scans without inflating per-query working sets.
pub const ORACLE_BATCH_SIZE: usize = 16_384;

/// Ratio of input rows to distinct groups below which partial aggregation
/// skips local hashing and streams directly to final aggregation.
const ORACLE_SKIP_PARTIAL_AGGREGATION_PROBE_RATIO_THRESHOLD: f64 = 0.5;

/// `DataFusion` session shape for one Oracle query, leader or follower.
///
/// Partitions come from [`oracle_target_partitions`](crate::scan_sizing::oracle_target_partitions);
/// execution batch size and partial-aggregation skip threshold are fixed
/// Oracle defaults, while join preference and sort-merge reservation stay at
/// the `DataFusion` defaults. No knob is derived from the memory grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OracleSessionShape {
    /// `DataFusion` target partition count for this query.
    pub target_partitions: usize,
}

impl OracleSessionShape {
    /// Shapes a session that runs `target_partitions`, at least one.
    #[must_use]
    pub fn new(target_partitions: usize) -> Self {
        Self {
            target_partitions: target_partitions.max(1),
        }
    }

    /// Shapes a crate test's Oracle session: Oracle's smallest partition
    /// count with Oracle's fixed Parquet read options, so a test reads the way
    /// a production session does instead of with `DataFusion` defaults.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn for_test() -> Self {
        Self::new(crate::scan_sizing::ORACLE_MIN_TARGET_PARTITIONS)
    }

    /// Returns the `DataFusion` options of [`Self::session_config`], for a
    /// crate test that builds a scan without a session.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn config_options(self) -> ConfigOptions {
        self.session_config().options().as_ref().clone()
    }

    /// Builds the `DataFusion` session configuration this shape describes.
    #[must_use]
    pub fn session_config(self) -> datafusion::execution::context::SessionConfig {
        self.apply(datafusion::execution::context::SessionConfig::new())
    }

    /// Applies this shape and Oracle's fixed Parquet read options to `config`.
    ///
    /// A predicate `DataFusion` pushes into a Parquet scan only prunes files,
    /// row groups, and pages if the session that opens the
    /// Parquet files enables pushdown, reorders filters ahead of decoding, and
    /// consults bloom filters and page indexes. Scans report row counts as
    /// inexact (an exact count would let `count(*)` skip the footer tenant
    /// proof), so the planner is told to trust those estimates: a scan that
    /// fits in one batch is then neither split nor round-robined, as it is for
    /// an exact count. The logical optimizer runs two passes, not
    /// `DataFusion`'s default three: each pass walks the whole plan and costs
    /// tens of microseconds on every query, but one is too few, because
    /// `ExtractEquijoinPredicate` runs before `PushDownFilter` within a pass.
    /// An equality pushed into a join — such as the one a scalar subquery
    /// rewritten to a join leaves behind — only becomes a hash join key on
    /// the second pass, and stays a nested-loop filter without it. The
    /// optimizer does not split
    /// file scans: an Oracle Parquet leaf splits itself, capped at the row
    /// groups it can give work to, and a second split by the optimizer would
    /// spread those row groups back over every target partition. The leader's planning and
    /// execution sessions, the follower's per-request session, and every
    /// distributed stage session route through this one function, so no path
    /// can silently drift onto defaults.
    #[must_use]
    pub fn apply(
        &self,
        config: datafusion::execution::context::SessionConfig,
    ) -> datafusion::execution::context::SessionConfig {
        let mut config = config
            .with_target_partitions(self.target_partitions)
            .with_batch_size(ORACLE_BATCH_SIZE);
        let parquet_options = &mut config.options_mut().execution.parquet;
        parquet_options.pushdown_filters = true;
        parquet_options.reorder_filters = true;
        parquet_options.bloom_filter_on_read = true;
        parquet_options.enable_page_index = true;
        config
            .options_mut()
            .execution
            .use_row_number_estimates_to_optimize_partitioning = true;
        config
            .options_mut()
            .execution
            .skip_partial_aggregation_probe_ratio_threshold =
            ORACLE_SKIP_PARTIAL_AGGREGATION_PROBE_RATIO_THRESHOLD;
        config.options_mut().optimizer.max_passes = 2;
        config.options_mut().optimizer.repartition_file_scans = false;
        config
    }
}

/// The execution material one Oracle grant carries.
///
/// A grant is issued with exactly one of these, and every session that runs
/// under the grant — the leader's own, a live or remote fragment, an
/// Analytical stage — is built from it. The runtime is the grant's private
/// view over the pod's one memory pool plus its spill share; the shape is
/// derived from the same grant. Nothing else builds either, so no session can
/// pair one grant's pool with another's shape.
#[derive(Clone)]
pub struct OracleExecution {
    /// The grant's runtime: its memory view and its governed spill share.
    runtime: Arc<RuntimeEnv>,
    /// Ceiling the grant's memory view may grow to.
    granted_memory_bytes: usize,
    /// Session shape derived from `granted_memory_bytes` and the grant's partitions.
    shape: OracleSessionShape,
    /// Lazy handle to the query's own spill disk manager, which owns its spill
    /// directories once a spill occurs; `None` when spill is disabled.
    spill_disk: Option<LazySpillDisk>,
}

impl std::fmt::Debug for OracleExecution {
    /// Formats the grant bounds without rendering the pool's accounting.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OracleExecution")
            .field("granted_memory_bytes", &self.granted_memory_bytes)
            .field("shape", &self.shape)
            .finish_non_exhaustive()
    }
}

impl OracleExecution {
    /// Issues one grant's execution over `memory_pool`.
    ///
    /// Only the grant issuers in this module call this, through
    /// [`build_query_runtime`]; see it for the spill rules.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Unavailable`] when `DataFusion` cannot
    /// build the runtime.
    fn issue(
        spill: Option<&OracleSpillRuntime>,
        memory_pool: Arc<dyn MemoryPool>,
        granted_memory_bytes: usize,
        target_partitions: usize,
        spill_limit_bytes: u64,
    ) -> Result<Self, BifrostResourceError> {
        let (runtime, spill_disk) = build_query_runtime(spill, memory_pool, spill_limit_bytes)?;
        Ok(Self {
            spill_disk,
            ..Self::new(runtime, granted_memory_bytes, target_partitions)
        })
    }

    /// Names an execution over an already-built runtime.
    ///
    /// Production reaches this only through [`Self::issue`]; crate tests use
    /// it to pair a fixture runtime with a grant.
    #[must_use]
    pub(crate) fn new(
        runtime: Arc<RuntimeEnv>,
        granted_memory_bytes: usize,
        target_partitions: usize,
    ) -> Self {
        Self {
            runtime,
            granted_memory_bytes,
            shape: OracleSessionShape::new(target_partitions),
            spill_disk: None,
        }
    }

    /// Returns the grant's runtime every session under it installs.
    #[must_use]
    pub fn runtime(&self) -> &Arc<RuntimeEnv> {
        &self.runtime
    }

    /// The query's `DataFusion` spill directories created so far.
    fn spill_directories(&self) -> Vec<std::path::PathBuf> {
        self.spill_disk
            .as_ref()
            .map(LazySpillDisk::temp_dir_paths)
            .unwrap_or_default()
    }

    /// Removes the query's `DataFusion` spill directories now.
    ///
    /// `DataFusion` removes them only when the last `Arc<RuntimeEnv>` drops,
    /// and an upstream task context can hold the runtime after its query has
    /// ended. The query envelope that owns this execution calls this as it
    /// drops, so the directory ends with the query rather than trailing it.
    /// A holder that spills afterwards gets an IO error on a query that is
    /// already over; the runtime's own later cleanup ignores the missing path.
    /// Failures are logged, never raised, because this runs inside `Drop`.
    fn remove_spill_directories(&self) {
        for path in self.spill_directories() {
            match std::fs::remove_dir_all(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::warn!(
                    %error,
                    path = %path.display(),
                    "Oracle query spill directory removal failed"
                ),
            }
        }
    }

    /// Returns the grant's memory view, the pool of [`Self::runtime`].
    #[must_use]
    pub fn memory_pool(&self) -> &Arc<dyn MemoryPool> {
        &self.runtime.memory_pool
    }

    /// Returns the ceiling the grant's memory view may grow to.
    #[must_use]
    pub const fn granted_memory_bytes(&self) -> usize {
        self.granted_memory_bytes
    }

    /// Returns the grant's `DataFusion` target partition count.
    #[must_use]
    pub const fn target_partitions(&self) -> usize {
        self.shape.target_partitions
    }

    /// Returns the session shape derived from this grant.
    #[must_use]
    pub const fn shape(&self) -> OracleSessionShape {
        self.shape
    }

    /// Applies this grant's shape and Oracle's fixed read options to `config`.
    #[must_use]
    pub fn configure(
        &self,
        config: datafusion::execution::context::SessionConfig,
    ) -> datafusion::execution::context::SessionConfig {
        self.shape.apply(config)
    }

    /// Builds one session under this grant: the Oracle session state for
    /// `config` (see [`OracleSessionTemplate::session`]), which plans and
    /// decodes, and the task context that executes its plans on the grant's
    /// runtime.
    ///
    /// The state keeps the template's process runtime; only the task context
    /// carries the grant's runtime, memory pool, and spill limit, and the task
    /// context is all execution reads. Rebuilding the state around the
    /// grant's runtime instead would re-register every built-in function on
    /// every query. Sessions that need upstream's distributed builder hooks
    /// compose [`Self::configure`] and [`Self::runtime`] themselves; every
    /// other session under a grant is built here.
    #[must_use]
    pub fn session(
        &self,
        config: datafusion::execution::context::SessionConfig,
    ) -> (
        datafusion::execution::SessionState,
        Arc<datafusion::execution::TaskContext>,
    ) {
        let state = OracleSessionTemplate::shared().session(self.configure(config));
        let task = Arc::new(
            datafusion::execution::TaskContext::from(&state)
                .with_runtime(Arc::clone(&self.runtime)),
        );
        (state, task)
    }

    /// Builds one execution [`datafusion::execution::TaskContext`] under this
    /// grant directly, without cloning `OracleSessionTemplate`'s
    /// `SessionState` or its built-in function registries.
    ///
    /// Already-built physical plans carry bound `Arc<ScalarUDF>`,
    /// `Arc<AggregateUDF>`, and `Arc<WindowUDF>` handles, so execution only
    /// needs the configured [`datafusion::execution::context::SessionConfig`]
    /// (preserving attached extensions such as `OracleExecutionLock`) and the
    /// grant's governed [`RuntimeEnv`]. Callers that plan SQL or decode
    /// `datafusion-proto` plans still use [`Self::session`].
    #[must_use]
    pub fn task_context(
        &self,
        config: datafusion::execution::context::SessionConfig,
    ) -> Arc<datafusion::execution::TaskContext> {
        Arc::new(datafusion::execution::TaskContext::new(
            None,
            OracleSessionTemplate::shared().session_id().to_owned(),
            self.configure(config),
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
            Arc::clone(&self.runtime),
        ))
    }
}

/// Builds a finite spill-fair pool for a nested resource envelope.
///
/// A query now runs across many execution partitions. A first-come pool lets one
/// partition claim the whole envelope while its peers are starved into spilling
/// early. [`FairSpillPool`] divides the envelope evenly across live spillable
/// reservations, so each partition gets a predictable share and operators spill
/// only when the query as a whole is genuinely out of memory.
///
/// The caller must retain the outer [`BifrostResourceGovernor`] lease for at
/// least as long as this pool can be referenced. A zero limit is normalized to
/// one byte only for defensive construction; production admission never grants
/// a zero-byte envelope.
///
/// Oracle queries no longer use this: they share one governed root instead.
/// It remains for the fixtures that still need a standalone finite envelope.
#[cfg(test)]
#[must_use]
pub(crate) fn bounded_memory_pool(limit_bytes: usize) -> Arc<dyn MemoryPool> {
    tracked_pool(limit_bytes)
}

/// Builds the consumer-tracking spill-fair pool every Bifrost owner allocates from.
///
/// Tracking lets a refusal name the pod's largest holders.
fn tracked_pool(limit_bytes: usize) -> Arc<TrackConsumersPool<FairSpillPool>> {
    Arc::new(TrackConsumersPool::new(
        FairSpillPool::new(limit_bytes.max(1)),
        NonZeroUsize::new(16).unwrap_or(NonZeroUsize::MIN),
    ))
}

fn cap_positive(
    detected: usize,
    override_value: Option<usize>,
    name: &str,
) -> Result<usize, BifrostResourceError> {
    if detected == 0 {
        return Err(BifrostResourceError::Unavailable {
            detail: format!("no positive {name} bound was detected"),
        });
    }
    let resolved = override_value.map_or(detected, |value| value.min(detected));
    if resolved == 0 {
        return Err(BifrostResourceError::InvalidPlan {
            detail: format!("{name} override must be positive"),
        });
    }
    Ok(resolved)
}

/// Returns the poison raised when resource arithmetic overflows.
pub(crate) fn accounting_overflow() -> BifrostResourceError {
    BifrostResourceError::Poisoned {
        detail: "resource accounting overflow".to_owned(),
    }
}

/// Projects private root refusals onto the stable Scribe behavior boundary.
fn scribe_resource_error(error: BifrostResourceError) -> crate::contracts::ScribeError {
    match error {
        BifrostResourceError::Occupied { .. } => crate::contracts::ScribeError::IngestBusy {
            table: "memory".to_owned(),
        },
        error => crate::contracts::ScribeError::Internal {
            detail: error.to_string(),
        },
    }
}

fn detect_snapshot(
    scratch_root: &Path,
    memory_override: Option<usize>,
) -> Result<SystemResourceSnapshot, BifrostResourceError> {
    let (host_memory, host_source) = match host_memory() {
        Ok(detected) => (detected, ResourceSource::Host),
        Err(_) => (
            memory_override.ok_or_else(|| BifrostResourceError::Unavailable {
                detail: "host memory probe is unavailable; set \
                         WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES"
                    .to_owned(),
            })?,
            ResourceSource::Override,
        ),
    };
    let (memory_limit_bytes, memory_source) = (host_memory, host_source);
    let effective_cpu = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .map_err(|error| BifrostResourceError::Unavailable {
            detail: format!("available CPU detection failed: {error}"),
        })?;
    let cpu_source = ResourceSource::Host;
    let stats = statvfs(scratch_root).map_err(|error| BifrostResourceError::Unavailable {
        detail: format!("scratch filesystem inspection failed: {error}"),
    })?;
    let block_size = if stats.f_frsize == 0 {
        stats.f_bsize
    } else {
        stats.f_frsize
    };
    Ok(SystemResourceSnapshot {
        memory_limit_bytes,
        effective_cpu,
        scratch_capacity_bytes: stats
            .f_blocks
            .checked_mul(block_size)
            .ok_or_else(accounting_overflow)?,
        scratch_available_bytes: stats
            .f_bavail
            .checked_mul(block_size)
            .ok_or_else(accounting_overflow)?,
        memory_source,
        cpu_source,
    })
}

/// Reads the host's physical memory through `sysinfo`, the same way on
/// every supported platform.
///
/// # Errors
///
/// Returns [`BifrostResourceError::Unavailable`] when the operating system
/// reports no memory total.
fn host_memory() -> Result<usize, BifrostResourceError> {
    let system = System::new_with_specifics(
        RefreshKind::nothing().with_memory(MemoryRefreshKind::nothing().with_ram()),
    );
    usize::try_from(system.total_memory())
        .ok()
        .filter(|bytes| *bytes > 0)
        .ok_or_else(|| BifrostResourceError::Unavailable {
            detail: "host memory total is unavailable".to_owned(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan_sizing::oracle_target_partitions;
    use arrow::array::Int64Array;
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use datafusion::execution::disk_manager::{DiskManagerBuilder, DiskManagerMode};
    use datafusion::execution::memory_pool::MemoryConsumer;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_expr::expressions::Column;
    use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};
    use datafusion::physical_plan::sorts::sort::SortExec;
    use datafusion::prelude::{SessionConfig, SessionContext};

    /// Every Oracle session owner must set all four Parquet reader pushdown
    /// and indexing options to exactly `true`; a closed leaf predicate only
    /// prunes files, row groups, and pages when the reader is configured to
    /// use it. It must also let the planner trust the scans' inexact row
    /// counts, or every small scan is split across all partitions.
    #[test]
    fn oracle_reader_session_options_contract() {
        let config =
            OracleSessionShape::new(4).apply(datafusion::execution::context::SessionConfig::new());
        let parquet_options = &config.options().execution.parquet;
        assert!(parquet_options.pushdown_filters);
        assert!(parquet_options.reorder_filters);
        assert!(parquet_options.bloom_filter_on_read);
        assert!(parquet_options.enable_page_index);
        assert!(
            config
                .options()
                .execution
                .use_row_number_estimates_to_optimize_partitioning
        );
    }

    fn policy(roles: &[BifrostRole]) -> BifrostResourcePolicy {
        let roles: BTreeSet<BifrostRole> = roles.iter().copied().collect();
        BifrostResourcePolicy {
            roles,
            process_memory_limit_bytes: None,
            server_memory_min_bytes: None,
            bifrost_memory_limit_bytes: None,
            scratch_limit_bytes: None,
            effective_cpu: None,
            scribe_workers: ScribeWorkerOverrides::default(),
            oracle_query_slot_limit: None,
            oracle_partition_scan_bytes: None,
            scratch_root: None,
            volume_roots: None,
        }
    }

    /// Builds an injected observation whose default plan has a `cap`-byte
    /// shared Bifrost cap above the default server minimum.
    fn snapshot(cap: usize) -> SystemResourceSnapshot {
        SystemResourceSnapshot {
            memory_limit_bytes: cap + DEFAULT_SERVER_MEMORY_MIN_BYTES,
            effective_cpu: 8,
            scratch_capacity_bytes: 2 * 1024 * 1024 * 1024,
            scratch_available_bytes: 2 * 1024 * 1024 * 1024,
            memory_source: ResourceSource::Injected,
            cpu_source: ResourceSource::Injected,
        }
    }

    /// Startup applies a CPU cap before deriving Scribe workers, never raises
    /// detected CPU, and refuses a zero observation or cap.
    ///
    /// # Panics
    ///
    /// Panics when a cap is not applied before derivation or an invalid CPU
    /// does not refuse startup.
    #[test]
    fn startup_cpu_cap_applies_before_derivation() {
        let resolve = |observed: usize, cap: Option<usize>| {
            let mut snapshot = snapshot(1024 * MIB);
            snapshot.effective_cpu = observed;
            let mut policy = policy(&[BifrostRole::Scribe]);
            policy.effective_cpu = cap;
            BifrostRuntimeResources::from_snapshot(snapshot, policy).map(|owner| owner.plan())
        };
        let capped = resolve(16, Some(8)).expect("a reducing cap resolves");
        assert_eq!(capped.effective_cpu, 8);
        assert_eq!(
            capped.scribe_workers,
            ScribeWorkers::resolve(8, ScribeWorkerOverrides::default())
        );
        let raised = resolve(4, Some(16)).expect("a cap above detection is ignored");
        assert_eq!(raised.effective_cpu, 4, "a cap never raises detected CPU");
        assert!(matches!(
            resolve(0, None),
            Err(BifrostResourceError::Unavailable { .. })
        ));
        assert!(matches!(
            resolve(8, Some(0)),
            Err(BifrostResourceError::InvalidPlan { .. })
        ));
    }

    /// Boot composition preserves the selected message bound and rejects a clamp.
    ///
    /// # Panics
    ///
    /// Panics when valid composition loses the selected bound or an invalid
    /// message-to-aggregate relationship is silently accepted.
    #[test]
    fn transport_message_limit_is_frozen_separately_from_aggregate_capacity() {
        let selected = 201 * MIB;
        let resources = BifrostRuntimeResources::from_snapshot_with_transport_message_limit(
            snapshot(2 * 1024 * MIB),
            policy(&[BifrostRole::Scribe]),
            selected,
        )
        .expect("selected maximum fits derived aggregate capacity");
        let admission = resources
            .compose_roles()
            .expect("role composition")
            .transport_admission();
        assert_eq!(admission.message_limit_bytes(), selected);
        assert_eq!(
            admission.limit_bytes(),
            resources.plan().managed_memory_bytes
        );

        let aggregate = resources.plan().managed_memory_bytes;
        assert!(
            BifrostRuntimeResources::from_snapshot_with_transport_message_limit(
                snapshot(2 * 1024 * MIB),
                policy(&[BifrostRole::Scribe]),
                aggregate + 1,
            )
            .is_err(),
            "boot must reject rather than clamp a selected maximum above aggregate capacity"
        );
    }

    /// Fills the Oracle slot budget with Interactive envelopes, leaving room for
    /// `spare` more.
    ///
    /// Admission charges slot units rather than a whole memory grant cap, so a
    /// fixture box holds several envelopes. Tests
    /// that need a refusal — races for a last slot, refusal telemetry, floor
    /// protection — must drive the budget to that edge instead of assuming it.
    /// The returned owners must stay alive for the budget to remain full.
    ///
    /// # Panics
    ///
    /// Panics when the governor cannot report a snapshot or refuses an envelope
    /// that still fits inside the budget.
    fn saturate_oracle_slots(oracle: &OracleResources, spare: usize) -> Vec<OracleQueryResources> {
        let mut held = Vec::new();
        while let Ok(worker) = oracle.try_acquire_query(interactive_query(8)) {
            held.push(worker);
        }
        held.truncate(held.len().saturating_sub(spare));
        held
    }

    /// A query-ceiling refusal names the consumer that asked and the pod's
    /// largest holders, so an operator can see which operator starved which.
    ///
    /// # Panics
    ///
    /// Panics when the refusal is missing or omits either consumer name.
    #[test]
    fn query_ceiling_refusal_names_the_consumers() {
        let roles = BifrostRuntimeResources::composed_for_test(
            512 * MIB,
            8 * 1024 * MIB as u64,
            [BifrostRole::Oracle],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let query = oracle
            .try_acquire_query(interactive_query(8))
            .expect("interactive leader");
        let pool = Arc::clone(query.execution().memory_pool());
        let holder = MemoryConsumer::new("ceiling-holder").register(&pool);
        holder.grow(1);
        let refused = MemoryConsumer::new("over-ceiling-sorter").register(&pool);
        let refusal = refused
            .try_grow(query.execution().granted_memory_bytes())
            .expect_err("growth past the query ceiling is refused")
            .to_string();
        assert!(refusal.contains("over-ceiling-sorter"), "{refusal}");
        assert!(refusal.contains("ceiling-holder"), "{refusal}");
    }

    /// Dropping a query's memory view while it still holds bytes poisons the
    /// shared root as an accounting failure.
    ///
    /// Settled graphs release inline with no drain, so the view's drop is the
    /// only leak check. Charging the view directly, behind its reservation's
    /// back, leaves bytes no consumer will ever return; once the reservation,
    /// the pool handle, and the query are gone the view drops holding them.
    ///
    /// # Panics
    ///
    /// Panics when the root is unhealthy before the drop or not poisoned for
    /// accounting after it.
    #[test]
    fn oracle_view_dropped_holding_bytes_poisons_the_root() {
        let roles = BifrostRuntimeResources::composed_for_test(
            512 * MIB,
            8 * 1024 * MIB as u64,
            [BifrostRole::Oracle],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let query = oracle
            .try_acquire_query(interactive_query(8))
            .expect("interactive leader");
        let pool = Arc::clone(query.execution().memory_pool());
        let reservation = MemoryConsumer::new("leaking-operator").register(&pool);
        pool.grow(&reservation, MIB);
        assert!(oracle.health().reason().is_none());
        drop(reservation);
        drop(pool);
        drop(query);
        assert_eq!(
            oracle.health().reason(),
            Some(BifrostResourcePoisonReason::Accounting)
        );
    }

    /// Concurrent Oracle queries compete beneath exactly one governed root.
    ///
    /// Independent per-query pools let three admitted ceilings sum above the
    /// memory the pod owns. This admits an Interactive query, an Analytical
    /// leader, and an Analytical follower whose ceilings do exactly that, then
    /// grows spillable and non-spillable consumers on all three concurrently.
    /// Aggregate fallible growth must stop at the shared root, a refused
    /// reservation must retain nothing, release must restore both the query and
    /// the process baselines without poisoning, and the next query must be
    /// admitted on the same healthy owner.
    ///
    /// # Panics
    ///
    /// Panics when the fixture does not oversubscribe the root, when aggregate
    /// growth exceeds it, when a refusal retains bytes, when a spilling
    /// operator fails untyped, or when teardown leaves the process ledger or
    /// health changed.
    #[tokio::test]
    async fn oracle_queries_share_one_governed_memory_root() {
        // Scratch is deliberately generous: this covers the memory root, and a
        // scratch refusal would stop the fixture before it ever contends.
        let roles = BifrostRuntimeResources::composed_for_test(
            512 * MIB,
            8 * 1024 * MIB as u64,
            [BifrostRole::Oracle],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let baseline = oracle.snapshot().expect("idle baseline");
        let interactive = oracle
            .try_acquire_query(interactive_query(8))
            .expect("interactive leader");
        let analytical = oracle
            .try_acquire_query(analytical_query(8))
            .expect("analytical leader");
        let worker = oracle
            .try_acquire_query(analytical_query(8))
            .expect("analytical follower");
        let root_limit = oracle.shared_memory_limit();
        assert!(
            interactive.execution().granted_memory_bytes()
                + analytical.execution().granted_memory_bytes()
                + worker.execution().granted_memory_bytes()
                > root_limit,
            "the fixture must oversubscribe the shared root for this to prove anything"
        );

        let pools = [
            Arc::clone(interactive.execution().memory_pool()),
            Arc::clone(analytical.execution().memory_pool()),
            Arc::clone(worker.execution().memory_pool()),
        ];
        let step = root_limit / 4;
        let admitted = contend_for_shared_root(&pools, step);
        assert!(admitted > 0, "the shared root must admit some growth");
        assert!(
            admitted <= root_limit,
            "aggregate fallible growth must stop at the shared root"
        );
        assert!(
            admitted < pools.len() * 3 * step,
            "the root must have refused growth the independent ceilings would have allowed"
        );

        // A real spilling operator meets the same root. Pinning the whole root
        // through one query leaves the sort no memory, and a query that also
        // has no scratch cannot spill its runs, so it must fail typed rather
        // than exceed the pod.
        let pin = MemoryConsumer::new("shared-root-pin").register(&pools[1]);
        pin.grow(root_limit);
        assert_eq!(oracle.shared_memory_reserved(), root_limit);
        let failure = sort_over_pool(&pools[0])
            .await
            .expect_err("a sort with neither memory nor scratch cannot succeed");
        assert!(
            matches!(failure.find_root(), DataFusionError::ResourcesExhausted(_)),
            "exhaustion must surface as the typed DataFusion resource error, got {failure:?}"
        );
        assert_eq!(pin.free(), root_limit);
        assert_eq!(
            oracle.shared_memory_reserved(),
            0,
            "every released byte returns to the shared root"
        );
        assert_eq!(
            oracle
                .snapshot()
                .expect("post-growth snapshot")
                .oracle_query_memory_used_bytes,
            0,
            "release restores the query baseline"
        );
        assert!(oracle.health().reason().is_none());

        // DataFusion's infallible path cannot refuse, so the ceiling is the only
        // thing that stops one query governing an idle pod's whole root. Grow
        // past this query's grant while the root is empty and the excess must
        // land in explicit headroom, not in governed capacity a sibling query
        // could otherwise have used.
        let ceiling = interactive.execution().granted_memory_bytes();
        let overshoot = ceiling / 2;
        assert!(
            ceiling + overshoot < root_limit,
            "the pod root must still have free bytes for this to prove the ceiling bound"
        );
        let past_ceiling = MemoryConsumer::new("past-ceiling").register(&pools[0]);
        past_ceiling.grow(ceiling + overshoot);
        let past_grant = oracle.snapshot().expect("infallible growth snapshot");
        assert_eq!(
            past_grant.oracle_query_memory_used_bytes, ceiling,
            "governed bytes stop at the query's immutable grant"
        );
        assert_eq!(
            past_grant.infallible_headroom_bytes, overshoot,
            "every byte above the grant is retained as explicit process headroom"
        );
        assert_eq!(oracle.shared_memory_reserved(), ceiling + overshoot);
        assert_eq!(past_ceiling.free(), ceiling + overshoot);

        let released = oracle.snapshot().expect("post-release snapshot");
        assert_eq!(released.oracle_query_memory_used_bytes, 0);
        assert_eq!(released.infallible_headroom_bytes, 0);
        assert_eq!(oracle.shared_memory_reserved(), 0);
        assert!(oracle.health().reason().is_none());

        drop((interactive, analytical, worker));
        assert_eq!(
            oracle.snapshot().expect("released snapshot"),
            baseline,
            "release restores the process baseline exactly"
        );
        drop(
            oracle
                .try_acquire_query(interactive_query(8))
                .expect("the next query is admitted on the same healthy owner"),
        );
    }

    /// Grows every supplied query pool concurrently and reports what stuck.
    ///
    /// Each pool registers one consumer, alternating spillable and
    /// non-spillable, and attempts three `step` growths once every thread is
    /// contending. Returns the aggregate bytes the shared root actually
    /// admitted, after every consumer has released again.
    ///
    /// # Panics
    ///
    /// Panics when a refused reservation retains bytes, when release does not
    /// return exactly what was granted, or when a grower thread panics.
    fn contend_for_shared_root(pools: &[Arc<dyn MemoryPool>], step: usize) -> usize {
        // Both barriers are load-bearing: the first makes the three growers
        // contend, the second holds every accepted byte until all of them have
        // finished, so the sum below really is the aggregate peak.
        let barrier = Arc::new(std::sync::Barrier::new(pools.len()));
        std::thread::scope(|scope| {
            let handles: Vec<_> = pools
                .iter()
                .enumerate()
                .map(|(index, pool)| {
                    let barrier = Arc::clone(&barrier);
                    scope.spawn(move || {
                        let reservation = MemoryConsumer::new(format!("shared-root-{index}"))
                            .with_can_spill(index % 2 == 0)
                            .register(pool);
                        barrier.wait();
                        let mut granted = 0;
                        for _ in 0..3 {
                            if reservation.try_grow(step).is_ok() {
                                granted += step;
                            }
                            assert_eq!(
                                reservation.size(),
                                granted,
                                "a refused reservation must retain no bytes"
                            );
                        }
                        barrier.wait();
                        assert_eq!(reservation.free(), granted);
                        assert_eq!(reservation.size(), 0);
                        granted
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("one grower thread"))
                .sum()
        })
    }

    /// Runs one real spilling `SortExec` against the supplied query pool.
    ///
    /// The runtime is deliberately scratch-free: with the disk manager disabled
    /// the sort cannot convert a memory refusal into a spill, so the pool's own
    /// refusal is what the caller observes.
    ///
    /// # Errors
    ///
    /// Returns the `DataFusion` error the sort fails with, which is the typed
    /// resource exhaustion when neither memory nor scratch is available.
    ///
    /// # Panics
    ///
    /// Panics when the fixture batch, ordering, or runtime cannot be built.
    async fn sort_over_pool(pool: &Arc<dyn MemoryPool>) -> Result<(), DataFusionError> {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from_iter_values((0..8_192_i64).rev()))],
        )
        .expect("the fixture batch matches its own schema");
        let source = datafusion::datasource::memory::MemorySourceConfig::try_new_exec(
            &[vec![batch]],
            schema,
            None,
        )
        .expect("a single-partition memory source accepts one matching batch");
        let ordering = LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("value", 0)),
            arrow::compute::SortOptions::default(),
        )])
        .expect("a one-column ordering is non-empty");
        let runtime = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(pool))
            .with_disk_manager_builder(
                DiskManagerBuilder::default().with_mode(DiskManagerMode::Disabled),
            )
            .build_arc()
            .expect("a bounded scratch-free runtime is constructible");
        let context = SessionContext::new_with_config_rt(SessionConfig::new(), runtime).task_ctx();
        datafusion::physical_plan::collect(Arc::new(SortExec::new(ordering, source)), context)
            .await
            .map(|_| ())
    }

    /// Builds one exact interactive query quantum for root-ledger tests.
    fn interactive_query(target_partitions: usize) -> OracleResourceRequest {
        OracleResourceRequest::for_class(QueryClass::Interactive, target_partitions)
    }

    /// Builds one exact analytical query quantum for root-ledger tests.
    fn analytical_query(target_partitions: usize) -> OracleResourceRequest {
        OracleResourceRequest::for_class(QueryClass::Analytical, target_partitions)
    }

    /// Asserts how the one shared cap resolves from an 8-GiB observation.
    ///
    /// The default leaves 1-GiB server headroom and a 7-GiB cap; a raised
    /// minimum or a lower operator cap narrows it; impossible settings refuse
    /// boot with [`BifrostResourceError::InvalidPlan`].
    ///
    /// # Panics
    ///
    /// Panics when any combination resolves differently.
    fn assert_shared_cap_plan_resolution(all: [BifrostRole; 3]) {
        let gib = 1024 * MIB;
        let mut eight = snapshot(0);
        eight.memory_limit_bytes = 8 * gib;
        let plan = |server: Option<usize>, cap: Option<usize>| {
            let mut policy = policy(&all);
            policy.server_memory_min_bytes = server;
            policy.bifrost_memory_limit_bytes = cap;
            BifrostRuntimeResources::from_snapshot(eight, policy).map(|runtime| runtime.plan())
        };
        let default = plan(None, None).expect("default 8-GiB plan");
        assert_eq!(default.server_memory_min_bytes, gib);
        assert_eq!(default.managed_memory_bytes, 7 * gib);
        assert_eq!(
            plan(Some(2 * gib), None)
                .expect("raised minimum")
                .managed_memory_bytes,
            6 * gib
        );
        assert_eq!(
            plan(None, Some(4 * gib))
                .expect("lower cap")
                .managed_memory_bytes,
            4 * gib
        );
        for (server, cap) in [
            (Some(gib - 1), None),
            (Some(8 * gib), None),
            (None, Some(0)),
            (None, Some(7 * gib + 1)),
        ] {
            assert!(
                matches!(
                    plan(server, cap),
                    Err(BifrostResourceError::InvalidPlan { .. })
                ),
                "server {server:?} cap {cap:?} must refuse boot"
            );
        }
    }

    /// One process governor holds one shared cap that every role and transport
    /// competes for, with no idle-role partition and no precharge.
    ///
    /// An 8-GiB observation yields 1-GiB server headroom and a 7-GiB cap; a
    /// raised minimum or a lower operator cap narrows it; impossible settings
    /// refuse. Scribe, Oracle, Forge, and transport then charge concurrently
    /// until the cap refuses one more byte, the refusal retains nothing, and
    /// release re-admits the same charge.
    ///
    /// # Panics
    ///
    /// Panics when a plan resolves differently, a charge is refused below the
    /// cap, a refusal retains bytes, or release does not restore the baseline.
    #[test]
    fn shared_cap_defaults_overrides_and_concurrent_charges() {
        let all = [BifrostRole::Scribe, BifrostRole::Oracle, BifrostRole::Forge];
        assert_shared_cap_plan_resolution(all);
        let roles = BifrostRuntimeResources::composed_for_test(64 * MIB, 512 * MIB as u64, all);
        let idle = roles.snapshot().expect("idle snapshot");
        assert_eq!(
            idle.governed_memory_used_bytes, 0,
            "idle roles hold nothing"
        );
        let scribe = roles.scribe().expect("Scribe capability");
        let oracle = roles.oracle().expect("Oracle capability");
        let forge = roles.forge().expect("Forge capability");
        let transport = roles.transport_admission();
        let query = oracle
            .try_acquire_query(interactive_query(8))
            .expect("Oracle admission charges no memory");
        let quarter = 16 * MIB;
        let (scribe_owner, oracle_bytes, forge_bytes, transport_lease) =
            std::thread::scope(|scope| {
                let scribe_owner = scope.spawn(|| {
                    scribe
                        .try_acquire_memory(ScribeMemoryRequest {
                            bytes: quarter,
                            category: ScribeMemoryCategory::Raw,
                            shard: Some(0),
                        })
                        .expect("Scribe charge")
                });
                let oracle_pool = Arc::clone(query.execution().memory_pool());
                let oracle_bytes = scope.spawn(move || {
                    let consumer = MemoryConsumer::new("shared-cap-oracle").register(&oracle_pool);
                    consumer.try_grow(quarter).expect("Oracle charge");
                    consumer
                });
                let forge_pool = forge.rewrite_memory_pool();
                let forge_bytes = scope.spawn(move || {
                    let consumer = MemoryConsumer::new("shared-cap-forge").register(&forge_pool);
                    consumer.try_grow(quarter).expect("Forge charge");
                    consumer
                });
                let transport_lease =
                    scope.spawn(|| transport.try_acquire(quarter).expect("transport charge"));
                (
                    scribe_owner.join().expect("Scribe thread"),
                    oracle_bytes.join().expect("Oracle thread"),
                    forge_bytes.join().expect("Forge thread"),
                    transport_lease.join().expect("transport thread"),
                )
            });
        let full = roles.snapshot().expect("full snapshot");
        assert_eq!(full.governed_memory_used_bytes, 64 * MIB);
        for held in [
            full.scribe_memory_used_bytes,
            full.oracle_memory_used_bytes,
            full.forge_memory_used_bytes,
            full.transport_memory_used_bytes,
        ] {
            assert_eq!(held, quarter, "role attribution is diagnostic only");
        }
        assert!(
            transport.try_acquire(1).is_err(),
            "the cap refuses one more byte"
        );
        assert!(
            MemoryConsumer::new("refused")
                .register(&forge.rewrite_memory_pool())
                .try_grow(1)
                .is_err()
        );
        assert_eq!(
            roles.snapshot().expect("refused snapshot"),
            full,
            "a refused charge retains nothing"
        );
        drop((scribe_owner, oracle_bytes, forge_bytes));
        assert_eq!(
            roles
                .snapshot()
                .expect("partial release")
                .governed_memory_used_bytes,
            quarter
        );
        let readmitted = scribe
            .try_acquire_memory(ScribeMemoryRequest {
                bytes: 3 * quarter,
                category: ScribeMemoryCategory::Raw,
                shard: Some(0),
            })
            .expect("released bytes are re-admitted to any holder");
        drop((readmitted, transport_lease, query));
        assert_eq!(roles.snapshot().expect("released snapshot"), idle);
        assert!(roles.health().reason().is_none());
    }

    /// Injected runtime construction uses one policy stage and one root owner.
    #[test]
    fn runtime_resources_live_and_injected_paths_share_one_policy_stage() {
        let policy = policy(&[BifrostRole::Scribe, BifrostRole::Oracle]);
        let runtime = BifrostRuntimeResources::from_snapshot(snapshot(1024 * MIB), policy)
            .expect("complete injected observation must construct");
        let roles = runtime
            .compose_roles()
            .expect("composition must be issued from an unpoisoned root");
        assert!(runtime.shares_root_with(&roles));
        assert_eq!(runtime.plan(), roles.plan());
        assert_eq!(
            roles.plan().managed_memory_bytes,
            1024 * MIB,
            "the role capability projects the sole root plan"
        );
        assert!(roles.oracle().is_some());
        assert_eq!(runtime.sources().memory, ResourceSource::Injected);
    }

    /// Invalid complete observations fail before any role handle is returned.
    #[test]
    fn runtime_resources_reject_invalid_snapshot_before_role_activation() {
        let memory_error =
            BifrostRuntimeResources::from_snapshot(snapshot(0), policy(&[BifrostRole::Oracle]));
        assert!(matches!(
            memory_error,
            Err(BifrostResourceError::InvalidPlan { .. })
        ));

        let mut no_scratch = snapshot(768 * MIB);
        no_scratch.scratch_available_bytes = MIN_SCRATCH_FREE_BYTES;
        let scratch_error =
            BifrostRuntimeResources::from_snapshot(no_scratch, policy(&[BifrostRole::Oracle]));
        assert!(matches!(
            scratch_error,
            Err(BifrostResourceError::InvalidPlan { .. })
        ));
    }

    /// Scribe in mixed topology admits a generation and its sorted candidate up
    /// to the whole shared cap, because idle Oracle and Forge roles hold nothing.
    ///
    /// This models the production handoff: the immutable generation remains
    /// charged while the writer charges its materialized sorted candidate.
    /// Together they consume, but never exceed, the shared cap, and dropping
    /// both owners returns root attribution to baseline.
    ///
    /// # Panics
    ///
    /// Panics if exact-floor composition, ingress admission, category transfer,
    /// candidate charging, attribution inspection, or release reconciliation
    /// violates the Scribe ownership contract.
    #[test]
    fn scribe_shared_cap_admits_generation_and_transfer() {
        let roles = BifrostRuntimeResources::composed_for_test(
            832 * MIB,
            512 * MIB as u64,
            [BifrostRole::Scribe, BifrostRole::Oracle, BifrostRole::Forge],
        );
        let scribe = roles.scribe().expect("Scribe capability");
        let cap = scribe.governor.plan().managed_memory_bytes;
        assert_eq!(cap, 832 * MIB);
        assert_eq!(scribe.ingress_limit_bytes(), cap);

        // One materialized sorted candidate the writer holds while encoding.
        let producer_delta = 72 * MIB;
        let generation_bytes = cap - producer_delta;
        let mut generation = scribe
            .try_reserve_ingress(ScribeMemoryCategory::Active, generation_bytes)
            .expect("representative generation must fit the shared cap");
        generation
            .transfer_category(ScribeMemoryCategory::Immutable)
            .expect("generation ownership must transfer to immutable");
        let producer = scribe
            .try_reserve_maintenance(ScribeMemoryCategory::Persistence, producer_delta)
            .expect("sorted candidate must complete the shared cap");
        // Deriving the generation makes the sum equal the cap by construction,
        // so assert the consequence that is not tautological: the cap is
        // genuinely full and one further byte is refused.
        assert!(
            matches!(
                scribe.try_reserve_ingress(ScribeMemoryCategory::Active, 1),
                Err(crate::contracts::ScribeError::IngestBusy { .. })
            ),
            "generation plus sorted candidate must exactly exhaust the shared cap"
        );

        let occupied = scribe.snapshot().expect("occupied Scribe snapshot");
        assert_eq!(
            occupied.scribe_memory_used_bytes,
            generation_bytes + producer_delta
        );
        assert_eq!(occupied.governed_memory_used_bytes, cap);
        let attribution = scribe
            .governor
            .attribution_snapshot()
            .expect("producer handoff attribution");
        assert_eq!(
            attribution.category_bytes[ScribeMemoryCategory::Immutable as usize],
            generation_bytes
        );
        assert_eq!(
            attribution.category_bytes[ScribeMemoryCategory::Persistence as usize],
            producer_delta
        );

        drop(producer);
        drop(generation);
        assert_eq!(
            scribe
                .snapshot()
                .expect("released Scribe snapshot")
                .scribe_memory_used_bytes,
            0
        );
    }

    /// Mixed-topology ingress resize is bounded by the shared cap alone.
    ///
    /// # Panics
    ///
    /// Panics if a cap-sized resize is refused, a byte beyond the cap is
    /// admitted, or releasing the resized owner fails to restore baseline.
    #[test]
    fn scribe_ingress_resize_is_bounded_by_shared_cap() {
        let roles = BifrostRuntimeResources::composed_for_test(
            832 * MIB,
            512 * MIB as u64,
            [BifrostRole::Scribe, BifrostRole::Oracle, BifrostRole::Forge],
        );
        let scribe = roles.scribe().expect("Scribe capability");
        let mut ingress = scribe
            .try_reserve_ingress(ScribeMemoryCategory::Raw, 1)
            .expect("initial ingress owner");

        ingress
            .resize_ingress(832 * MIB)
            .expect("cap-sized resize must remain admissible");
        assert!(ingress.resize_ingress(832 * MIB + 1).is_err());
        assert_eq!(ingress.bytes(), 832 * MIB);

        drop(ingress);
        assert_eq!(
            scribe
                .snapshot()
                .expect("released ingress snapshot")
                .scribe_memory_used_bytes,
            0
        );
    }

    /// Concurrent ingress requests enforce their shared sublimit in one root transition.
    ///
    /// # Panics
    ///
    /// Panics when the production-equivalent composition, thread coordination,
    /// root admission, or authoritative snapshot violates the ingress ceiling.
    #[test]
    fn scribe_ingress_sublimit_is_atomic_under_concurrency() {
        let roles = BifrostRuntimeResources::from_snapshot(
            snapshot(1024 * MIB),
            policy(&[BifrostRole::Scribe]),
        )
        .expect("Scribe runtime resources")
        .compose_roles()
        .expect("Scribe role composition");
        let scribe = roles.scribe().expect("Scribe capability");
        let ingress_limit = scribe.ingress_limit_bytes();
        let request_bytes = ingress_limit / 2 + 1;
        let start = Arc::new(std::sync::Barrier::new(3));
        let finish = Arc::new(std::sync::Barrier::new(3));
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut joins = Vec::new();
        for _ in 0..2 {
            let scribe = scribe.clone();
            let start = Arc::clone(&start);
            let finish = Arc::clone(&finish);
            let sender = sender.clone();
            joins.push(std::thread::spawn(move || {
                start.wait();
                let owner = scribe.try_reserve_ingress(ScribeMemoryCategory::Raw, request_bytes);
                sender.send(owner.is_ok()).expect("ingress race result");
                finish.wait();
                drop(owner);
            }));
        }
        start.wait();
        let admitted = [
            receiver.recv().expect("first ingress result"),
            receiver.recv().expect("second ingress result"),
        ];
        assert_eq!(admitted.into_iter().filter(|value| *value).count(), 1);
        assert!(
            scribe
                .snapshot()
                .expect("authoritative ingress snapshot")
                .scribe_memory_used_bytes
                <= ingress_limit
        );
        finish.wait();
        for join in joins {
            join.join().expect("ingress race thread");
        }
        assert_eq!(
            scribe
                .snapshot()
                .expect("released ingress snapshot")
                .scribe_memory_used_bytes,
            0
        );
    }

    /// Concurrent Oracle owners atomically admit the last slot unit without rollback drift.
    ///
    /// # Panics
    ///
    /// Panics when thread coordination or the saturated fixture fails.
    #[test]
    fn resource_plan_concurrent_oracle_acquisition_is_atomic() {
        let roles = BifrostRuntimeResources::composed_for_test(
            576 * MIB,
            512 * MIB as u64,
            [BifrostRole::Oracle, BifrostRole::Forge],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let filled = saturate_oracle_slots(&oracle, 1);
        let charged_before = oracle
            .snapshot()
            .expect("saturated to one spare slot")
            .oracle_active_queries;
        let start = Arc::new(std::sync::Barrier::new(3));
        let finish = Arc::new(std::sync::Barrier::new(3));
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut joins = Vec::new();
        for _ in 0..2 {
            let oracle = oracle.clone();
            let start = Arc::clone(&start);
            let finish = Arc::clone(&finish);
            let sender = sender.clone();
            joins.push(std::thread::spawn(move || {
                start.wait();
                let owner = oracle.try_acquire_query(interactive_query(8));
                sender.send(owner.is_ok()).expect("race result");
                finish.wait();
                drop(owner);
            }));
        }
        start.wait();
        let admitted = [
            receiver.recv().expect("first result"),
            receiver.recv().expect("second result"),
        ];
        assert_eq!(admitted.into_iter().filter(|value| *value).count(), 1);
        assert_eq!(
            oracle.snapshot().expect("held owner").oracle_active_queries,
            charged_before + 1,
            "exactly one racer charged the last remaining slot unit"
        );
        finish.wait();
        for join in joins {
            join.join().expect("Oracle race thread");
        }
        drop(filled);
        assert_eq!(
            oracle
                .snapshot()
                .expect("released owners")
                .oracle_memory_used_bytes,
            0
        );
    }

    /// Registration clears only process-owned claim directories, and a dropped
    /// claim leaves its directory for the next registration.
    ///
    /// # Panics
    ///
    /// Panics when deterministic namespace setup or cleanup fails.
    #[test]
    fn scribe_output_scratch_namespace_is_exactly_scoped() {
        let temp = tempfile::tempdir().expect("temporary volume root");
        let wal = temp.path().join("wal");
        let stage_root = wal.join("scribe-stage");
        let scribe = wal.join("scribe-output-scratch");
        for path in [&wal, &stage_root, &scribe] {
            fs::create_dir_all(path).expect("registered volume root");
        }
        let retained_wal = wal.join("retained.wal");
        let peer = scribe.join("peer-owned");
        let stale = scribe.join("scribe-claim-old-claim-0");
        fs::write(&retained_wal, [1_u8]).expect("retained WAL");
        fs::create_dir(&peer).expect("peer directory");
        fs::create_dir(&stale).expect("stale runtime directory");

        let output = ScratchVolume::register(scribe.clone())
            .expect("registration reconciles process-owned scratch");
        assert!(!stale.exists());
        assert!(peer.exists());
        assert!(retained_wal.exists());

        let scratch = output
            .create_scribe_claim("stream_1", "claim_9")
            .expect("claim scratch");
        let owned = scratch.path().to_owned();
        assert_eq!(owned.parent(), Some(scribe.as_path()));
        assert!(
            owned
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("scribe-claim-stream_1-claim_9-"))
        );
        drop(scratch);
        assert!(owned.exists(), "a dropped claim leaves its directory");
        ScratchVolume::register(scribe).expect("restart reconciles the dropped claim");
        assert!(!owned.exists());
        assert!(peer.exists());
        assert!(retained_wal.exists());
    }

    /// Scratch cleanup attempts immediately and then after every configured delay.
    ///
    /// # Panics
    ///
    /// Panics when first-attempt success retries, or when any transient failure
    /// count does not consume exactly that many retries before succeeding.
    #[test]
    fn scratch_cleanup_retry_attempts_have_exact_semantics() {
        let immediate_attempts = std::cell::Cell::new(0);
        retry_scratch_cleanup(|| {
            immediate_attempts.set(immediate_attempts.get() + 1);
            Ok(())
        })
        .expect("first cleanup attempt succeeds");
        assert_eq!(immediate_attempts.get(), 1);

        for transient_failures in 1..=SCRATCH_CLEANUP_BACKOFFS.len() {
            let attempts = std::cell::Cell::new(0);
            retry_scratch_cleanup(|| {
                attempts.set(attempts.get() + 1);
                if attempts.get() <= transient_failures {
                    Err(std::io::Error::other("transient cleanup failure"))
                } else {
                    Ok(())
                }
            })
            .expect("cleanup succeeds after the configured transient failure");
            assert_eq!(attempts.get(), transient_failures + 1);
        }
    }

    /// Closed resource telemetry covers plans, grants, refusals, and releases.
    ///
    /// # Panics
    ///
    /// Panics when the deterministic owner lifecycle or metric assertions fail.
    #[test]
    fn resource_plan_metrics_cover_closed_memory_lifecycle() {
        let recorder = wyrd_bench::BenchmarkRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            let roles = BifrostRuntimeResources::composed_for_test(
                576 * MIB,
                512 * MIB as u64,
                [BifrostRole::Oracle, BifrostRole::Forge],
            );
            let oracle = roles.oracle().expect("Oracle capability");
            // Followers hold slot units rather than root memory, so retained
            // metadata is the owner whose grant and refusal the memory metrics
            // report.
            let filled = oracle
                .metadata()
                .try_reserve_metadata(MIB)
                .expect("the Oracle budget admits one retained MiB");
            assert!(
                oracle
                    .metadata()
                    .try_reserve_metadata(usize::MAX / 2)
                    .is_err(),
                "a reservation beyond the shared cap refuses and records the refusal"
            );
            drop(filled);
        });
        let snapshot = recorder.snapshot();
        let metric_exists = |fragment: &str| {
            snapshot
                .counters
                .keys()
                .chain(snapshot.gauges.keys())
                .any(|name| name.contains(fragment))
        };
        for fragment in [
            "bifrost_resource_planned_bytes",
            "role=\"oracle\"",
            "result=\"acquired\"",
            "result=\"refused\"",
            "result=\"released\"",
            "bifrost_resource_current_bytes",
        ] {
            assert!(
                metric_exists(fragment),
                "missing metric fragment {fragment}"
            );
        }
    }

    /// Slot and scratch ownership is one atomic Oracle grant and exact release.
    #[test]
    fn resource_grant_is_atomic_across_memory_and_scratch() {
        let roles = BifrostRuntimeResources::composed_for_test(
            768 * MIB,
            512 * MIB as u64,
            [BifrostRole::Scribe, BifrostRole::Oracle],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let first = oracle
            .try_acquire_query(interactive_query(8))
            .expect("first query owns one exact grant");
        // Scratch, not memory, is the dimension that saturates this fixture:
        // admission debits no resident memory at all, so each query takes slot
        // units plus a full grant cap of consumable disk.
        let mut held = Vec::new();
        while let Ok(query) = oracle.try_acquire_query(interactive_query(8)) {
            held.push(query);
        }
        assert!(
            oracle.try_acquire_query(interactive_query(8)).is_err(),
            "a saturated dimension refuses further exact grants"
        );
        let occupied = oracle.snapshot().expect("snapshot");
        assert!(occupied.oracle_query_active);
        drop(held);
        drop(first);
        assert_eq!(
            oracle.snapshot().expect("released snapshot"),
            ResourceSnapshot {
                plan: roles.plan(),
                governed_memory_used_bytes: 0,
                scribe_memory_used_bytes: 0,
                oracle_memory_used_bytes: 0,
                forge_memory_used_bytes: 0,
                transport_memory_used_bytes: 0,
                oracle_active_queries: 0,
                oracle_interactive_queries: 0,
                oracle_analytical_queries: 0,
                oracle_query_memory_used_bytes: 0,
                infallible_headroom_bytes: 0,
                oracle_query_active: false,
            }
        );
    }

    /// A scan earns one partition per started chunk, at least one, at most the
    /// cap, by the chunk the policy configured.
    ///
    /// # Panics
    ///
    /// Panics when a partition count differs, or the policy's chunk does not
    /// reach the plan or a zero chunk is accepted.
    #[test]
    fn scan_partitions_follow_scanned_bytes() {
        let chunk = ORACLE_PARTITION_SCAN_BYTES;
        let sizing = |chunk| {
            let mut policy = policy(&[BifrostRole::Oracle]);
            policy.oracle_partition_scan_bytes = chunk;
            BifrostRuntimeResources::from_snapshot(snapshot(1280 * MIB), policy)
                .map(|resources| resources.plan().oracle_partitioning())
        };
        let default = sizing(None).expect("default chunk plan");
        assert_eq!(default.scan_partitions(0, 32), 1);
        assert_eq!(default.scan_partitions(chunk, 32), 1);
        assert_eq!(default.scan_partitions(chunk + 1, 32), 2);
        assert_eq!(default.scan_partitions(chunk * 1000, 32), 32);
        assert_eq!(default.scan_partitions(u64::MAX, 8), 8);
        assert_eq!(default.scan_partitions(chunk * 4, 0), 1);
        let one_byte = sizing(Some(1)).expect("one-byte chunk plan");
        assert_eq!(one_byte.scan_partitions(8_398, 4), 4);
        assert!(matches!(
            sizing(Some(0)),
            Err(BifrostResourceError::InvalidPlan { .. })
        ));
    }

    /// Portable sources come from the host observation unless an operator
    /// ceiling lowers it.
    #[test]
    fn resource_detector_resolves_portable_sources_in_order() {
        let mut injected = snapshot(2 * 1024 * MIB);
        injected.memory_limit_bytes = 1024 * MIB + DEFAULT_SERVER_MEMORY_MIN_BYTES;
        injected.memory_source = ResourceSource::Host;
        injected.effective_cpu = 3;
        injected.cpu_source = ResourceSource::Host;
        let runtime =
            BifrostRuntimeResources::from_snapshot(injected, policy(&[BifrostRole::Oracle]))
                .expect("injected portable sources must produce a plan");
        assert_eq!(runtime.sources().memory, ResourceSource::Host);
        assert_eq!(runtime.sources().cpu, ResourceSource::Host);
        assert_eq!(runtime.sources().scratch, ResourceSource::Filesystem);
    }

    /// A process memory ceiling lowers the observed host memory and sizes the
    /// process ledger, which Bifrost then borrows in full; a ceiling above
    /// the observation cannot raise it.
    ///
    /// # Panics
    /// Panics when the ceiling raises discovery or the ledger disagrees with
    /// the plan.
    #[test]
    fn process_memory_ceiling_only_lowers_discovery() {
        let observed = snapshot(4 * 1024 * MIB);
        let mut lowered = policy(&[BifrostRole::Oracle]);
        lowered.process_memory_limit_bytes = Some(3 * 1024 * MIB);
        let runtime = BifrostRuntimeResources::from_snapshot(observed, lowered)
            .expect("a lowering ceiling is a valid assignment");
        assert_eq!(runtime.plan().memory_limit_bytes, 3 * 1024 * MIB);
        assert_eq!(runtime.sources().memory, ResourceSource::Override);
        let process = runtime.process();
        assert_eq!(
            process.memory().limit(),
            u64::try_from(3 * 1024 * MIB - DEFAULT_SERVER_MEMORY_MIN_BYTES).unwrap()
        );
        assert_eq!(
            usize::try_from(process.memory().limit()).unwrap(),
            runtime.plan().managed_memory_bytes,
            "an idle server lends Bifrost the whole process ledger"
        );
        assert_eq!(
            process.scratch().limit(),
            runtime.plan().scratch_limit_bytes
        );
        let mut raised = policy(&[BifrostRole::Oracle]);
        raised.process_memory_limit_bytes = Some(64 * 1024 * MIB);
        assert_eq!(
            BifrostRuntimeResources::from_snapshot(observed, raised)
                .expect("a ceiling above discovery leaves discovery")
                .plan()
                .memory_limit_bytes,
            observed.memory_limit_bytes
        );
        let mut zero = policy(&[BifrostRole::Oracle]);
        zero.process_memory_limit_bytes = Some(0);
        assert!(matches!(
            BifrostRuntimeResources::from_snapshot(observed, zero),
            Err(BifrostResourceError::InvalidPlan { .. })
        ));
    }

    /// Bifrost charges and the server's other capabilities draw on one
    /// process ledger: Bifrost alone borrows all of it, a hosted charge then
    /// refuses Bifrost growth, and returning either restores the other.
    ///
    /// # Panics
    /// Panics when a Bifrost charge escapes the process ledger or a hosted
    /// charge is not visible to Bifrost admission.
    #[test]
    fn bifrost_charges_share_the_process_ledger() {
        let runtime = BifrostRuntimeResources::from_snapshot(
            snapshot(256 * MIB),
            policy(&[BifrostRole::Oracle]),
        )
        .expect("plan");
        let process = runtime.process();
        let limit = usize::try_from(process.memory().limit()).unwrap();
        let governor = &runtime.governor;
        governor
            .try_charge_transport(limit)
            .expect("an idle process lends Bifrost everything");
        assert_eq!(process.memory().used(), process.memory().limit());
        assert!(process.memory().try_charge(1).is_err());
        governor.release_transport(limit).expect("release");
        assert_eq!(process.memory().used(), 0);
        let hosted = process
            .memory()
            .try_charge(u64::try_from(limit / 2).unwrap())
            .expect("hosted borrows half");
        assert!(matches!(
            governor.try_charge_transport(limit),
            Err(BifrostResourceError::Occupied { .. })
        ));
        governor
            .try_charge_transport(limit - limit / 2)
            .expect("the rest stays borrowable");
        governor
            .release_transport(limit - limit / 2)
            .expect("release");
        drop(hosted);
        governor
            .try_charge_transport(limit)
            .expect("hosted bytes return to Bifrost");
        governor.release_transport(limit).expect("release");
    }

    /// Whether new `workload` work would start now rather than wait.
    fn starts_now(
        workloads: &wyrd_runtime::resources::WorkloadManager,
        workload: wyrd_runtime::resources::Workload,
    ) -> bool {
        use futures_util::FutureExt as _;
        workloads
            .admit(workload, None, None)
            .now_or_never()
            .is_some()
    }

    /// Governed Bifrost memory counts once against Bifrost work and keeps it
    /// demanding until released, with no live operation: with Bifrost holding
    /// 80% of the budget and gateway work 16%, contention gives each half the
    /// target, so new Bifrost work pauses while gateway work still starts,
    /// and once the bytes return Bifrost no longer demands a share.
    ///
    /// # Panics
    /// Panics when governed bytes are charged twice, counted against no
    /// workload, outlive their release, or above-target Bifrost work starts.
    #[test]
    fn governed_bifrost_memory_is_bifrost_demand_until_released() {
        use wyrd_runtime::resources::{PressureState, Workload};
        let runtime = BifrostRuntimeResources::from_snapshot(
            snapshot(256 * MIB),
            policy(&[BifrostRole::Oracle]),
        )
        .expect("plan");
        let process = runtime.process();
        let workloads = process.workloads().clone();
        let limit = process.memory().limit();
        let bifrost = usize::try_from(limit / 10 * 8).unwrap();
        runtime
            .governor
            .try_charge_transport(bifrost)
            .expect("Bifrost charges");
        assert_eq!(process.memory().used(), bifrost as u64, "one root debit");
        assert_eq!(workloads.workload_bytes(Workload::Bifrost), bifrost as u64);
        let gateway = workloads.begin(Workload::Gateway, None, None);
        let mut held = process
            .memory()
            .try_charge(limit / 100 * 16)
            .expect("gateway charges");
        held.attribute(&gateway);

        assert_eq!(workloads.sample(0).state, PressureState::Contended);
        let share = (limit - limit / 20) / 2;
        assert_eq!(workloads.target(Workload::Bifrost), Some(share));
        assert_eq!(workloads.target(Workload::Gateway), Some(share));
        assert!(!starts_now(&workloads, Workload::Bifrost), "above target");
        assert!(starts_now(&workloads, Workload::Gateway), "below target");

        runtime
            .governor
            .release_transport(bifrost)
            .expect("release");
        assert_eq!(workloads.workload_bytes(Workload::Bifrost), 0);
        drop(held);
        let mut held = process
            .memory()
            .try_charge(limit / 100 * 96)
            .expect("gateway charges");
        held.attribute(&gateway);
        assert_eq!(workloads.sample(0).state, PressureState::Contended);
        assert_eq!(
            workloads.target(Workload::Bifrost),
            None,
            "released Bifrost no longer demands"
        );
        assert_eq!(
            workloads.target(Workload::Gateway),
            Some(limit - limit / 20)
        );
    }

    /// An operator-lowered Bifrost cap bounds Bifrost's soft target, and the
    /// share it cannot spend goes to the other demanding workloads.
    ///
    /// # Panics
    /// Panics when the lowered cap is not Bifrost's target or its unspendable
    /// share is not redistributed.
    #[test]
    fn a_lowered_bifrost_cap_redistributes_its_share() {
        use wyrd_runtime::resources::{PressureState, Workload};
        let mut policy = policy(&[BifrostRole::Oracle]);
        policy.bifrost_memory_limit_bytes = Some(32 * MIB);
        let runtime =
            BifrostRuntimeResources::from_snapshot(snapshot(256 * MIB), policy).expect("plan");
        let process = runtime.process();
        let workloads = process.workloads().clone();
        let limit = process.memory().limit();
        runtime
            .governor
            .try_charge_transport(32 * MIB)
            .expect("Bifrost charges its cap");
        let gateway = workloads.begin(Workload::Gateway, None, None);
        let mut held = process
            .memory()
            .try_charge(limit - 32 * MIB as u64)
            .expect("gateway charges the rest");
        held.attribute(&gateway);
        assert_eq!(workloads.sample(0).state, PressureState::Critical);
        let total = limit - limit / 20;
        assert_eq!(workloads.target(Workload::Bifrost), Some(32 * MIB as u64));
        assert_eq!(
            workloads.target(Workload::Gateway),
            Some(total - 32 * MIB as u64)
        );
        runtime
            .governor
            .release_transport(32 * MIB)
            .expect("release");
    }

    /// Absolute overrides can tighten but never inflate detected resources.
    #[test]
    fn resource_detector_uses_tightest_host_and_override_bound() {
        let mut policy = policy(&[BifrostRole::Oracle]);
        policy.bifrost_memory_limit_bytes = Some(768 * MIB);
        policy.effective_cpu = Some(2);
        let runtime = BifrostRuntimeResources::from_snapshot(snapshot(1024 * MIB), policy)
            .expect("reducing overrides must be accepted");
        assert_eq!(
            runtime.plan().memory_limit_bytes,
            1024 * MIB + DEFAULT_SERVER_MEMORY_MIN_BYTES,
            "the process limit stays the observation"
        );
        assert_eq!(runtime.plan().managed_memory_bytes, 768 * MIB);
        assert_eq!(runtime.plan().effective_cpu, 2);
        assert_eq!(runtime.sources().cpu, ResourceSource::Override);
    }

    /// Overrides cap one global plan and never create per-role silos.
    #[test]
    fn resource_detector_applies_absolute_overrides_without_role_silos() {
        let mut policy = policy(&[BifrostRole::Scribe, BifrostRole::Oracle]);
        policy.bifrost_memory_limit_bytes = Some(512 * MIB);
        policy.scratch_limit_bytes = Some(512 * MIB as u64);
        let runtime = BifrostRuntimeResources::from_snapshot(snapshot(1024 * MIB), policy)
            .expect("combined minimum must fit");
        assert_eq!(runtime.plan().managed_memory_bytes, 512 * MIB);
        assert_eq!(runtime.plan().scratch_limit_bytes, 512 * MIB as u64);
        assert_eq!(runtime.sources().scratch, ResourceSource::Override);
    }

    /// Minimum process and filesystem reserves fail closed before activation.
    #[test]
    fn resource_plan_enforces_minimum_viable_process_and_disk_floors() {
        assert!(
            BifrostRuntimeResources::from_snapshot(snapshot(0), policy(&[BifrostRole::Oracle]),)
                .is_err()
        );
        let mut insufficient_disk = snapshot(768 * MIB);
        insufficient_disk.scratch_available_bytes = MIN_SCRATCH_FREE_BYTES;
        assert!(
            BifrostRuntimeResources::from_snapshot(
                insufficient_disk,
                policy(&[BifrostRole::Oracle]),
            )
            .is_err()
        );
    }

    /// One exact Oracle grant owns one finite greedy pool and releases exactly.
    #[test]
    fn oracle_runtime_pool_is_issued_by_query_lease() {
        let roles = BifrostRuntimeResources::from_snapshot(
            snapshot(1024 * MIB),
            policy(&[BifrostRole::Scribe, BifrostRole::Oracle]),
        )
        .expect("combined plan")
        .compose_roles()
        .expect("combined role composition");
        let oracle = roles.oracle().expect("Oracle capability");
        let query = oracle
            .try_acquire_query(interactive_query(8))
            .expect("complete query grant");
        assert_eq!(
            oracle
                .snapshot()
                .expect("admitted snapshot")
                .oracle_query_memory_used_bytes,
            0,
            "admission grants a ceiling and charges no memory of its own"
        );
        let pool = Arc::clone(query.execution().memory_pool());
        let reservation = MemoryConsumer::new("oracle-test").register(&pool);
        reservation
            .try_grow(query.execution().granted_memory_bytes())
            .expect("the view is sized by the grant this query was admitted with");
        assert!(reservation.try_grow(1).is_err());
        reservation.shrink(query.execution().granted_memory_bytes());
        assert_eq!(pool.reserved(), 0);
        drop(query);
        assert!(!roles.snapshot().expect("snapshot").oracle_query_active);
    }

    /// Only a slot or scratch return advances the epoch Oracle admission waits on.
    ///
    /// A queued query can be refused only for slots or scratch, so resident
    /// query-memory churn must leave the epoch alone: every advance wakes the
    /// whole admission queue to re-run a grant pass that cannot succeed.
    #[tokio::test]
    async fn oracle_capacity_epoch_ignores_query_memory_and_advances_on_release() {
        let roles = BifrostRuntimeResources::from_snapshot(
            snapshot(1024 * MIB),
            policy(&[BifrostRole::Scribe, BifrostRole::Oracle]),
        )
        .expect("combined plan")
        .compose_roles()
        .expect("combined role composition");
        let oracle = roles.oracle().expect("Oracle capability");
        let query = oracle
            .try_acquire_query(interactive_query(8))
            .expect("complete query grant");
        let observed = oracle.capacity_epoch();
        let reservation = MemoryConsumer::new("oracle-epoch")
            .register(&Arc::clone(query.execution().memory_pool()));
        reservation.try_grow(MIB).expect("query memory growth");
        reservation.shrink(MIB);
        assert_eq!(
            oracle.capacity_epoch(),
            observed,
            "query-memory churn is not an admission capacity change"
        );
        drop(reservation);
        drop(query);
        let advanced = oracle
            .wait_for_capacity_change(observed)
            .await
            .expect("a query release advances the epoch");
        assert!(advanced > observed);
    }

    /// Live detection reaches the same checked constructor as an injection.
    ///
    /// `detect` may legitimately fail on a constrained CI host. Scratch free
    /// space is sampled independently and may change between observations, so
    /// this compares every deterministic plan field while validating both
    /// scratch results through the shared checked constructor.
    #[test]
    fn live_detection_delegates_to_checked_snapshot_construction() {
        let root = tempfile::tempdir().expect("scratch root");
        let mut policy = policy(&[BifrostRole::Oracle]);
        policy.scratch_root = Some(root.path().to_owned());
        policy.bifrost_memory_limit_bytes = Some(512 * MIB);
        match BifrostRuntimeResources::detect(policy.clone()) {
            Ok(runtime) => {
                assert_eq!(runtime.plan().managed_memory_bytes, 512 * MIB);
                assert_eq!(runtime.sources().scratch, ResourceSource::Filesystem);
                let detected =
                    detect_snapshot(root.path(), None).expect("detection succeeded once already");
                let replayed = BifrostRuntimeResources::from_snapshot(detected, policy)
                    .expect("the injected path accepts the detected observation");
                let live_plan = runtime.plan();
                let replayed_plan = replayed.plan();
                assert_eq!(
                    (
                        replayed_plan.memory_limit_bytes,
                        replayed_plan.effective_cpu,
                        replayed_plan.server_memory_min_bytes,
                        replayed_plan.managed_memory_bytes,
                    ),
                    (
                        live_plan.memory_limit_bytes,
                        live_plan.effective_cpu,
                        live_plan.server_memory_min_bytes,
                        live_plan.managed_memory_bytes,
                    ),
                    "detection must resolve deterministic fields through one constructor"
                );
                assert!(live_plan.scratch_limit_bytes > 0);
                assert!(replayed_plan.scratch_limit_bytes > 0);
            }
            Err(error) => assert!(
                matches!(
                    error,
                    BifrostResourceError::Unavailable { .. }
                        | BifrostResourceError::InvalidPlan { .. }
                ),
                "detection may only fail through the shared checked stage: {error}"
            ),
        }
    }

    /// A query's spill directory ends with its envelope, not its runtime.
    ///
    /// An upstream task context can hold the query runtime after the query has
    /// ended; the directory must still go when the envelope drops, so a
    /// trailing holder can never leave disk behind its released query.
    ///
    /// # Panics
    ///
    /// Panics when the query's first spill creates no spill directory, or when
    /// one survives the envelope while a foreign runtime holder is still alive.
    #[test]
    fn query_spill_directory_ends_with_its_envelope_not_its_runtime() {
        let root = tempfile::tempdir().expect("scratch root");
        let mut policy = policy(&[BifrostRole::Oracle]);
        policy.scratch_root = Some(root.path().to_owned());
        let runtime = BifrostRuntimeResources::from_snapshot(snapshot(2 * 1024 * MIB), policy)
            .expect("an Oracle plan with a scratch root");
        let roles = runtime.compose_roles().expect("composition");
        let oracle = roles.oracle().expect("Oracle capability");
        let query = oracle
            .try_acquire_query(analytical_query(8))
            .expect("an idle Oracle admits one analytical query");
        let holder = Arc::clone(query.execution().runtime());
        let spill = holder
            .disk_manager
            .create_tmp_file("oracle-query-spill")
            .expect("the first spill creates the spill directory");
        let directories = query.execution().spill_directories();
        assert!(
            !directories.is_empty() && directories.iter().all(|path| path.exists()),
            "a spilling query owns a live spill directory: {directories:?}"
        );

        drop(query);
        assert!(
            directories.iter().all(|path| !path.exists()),
            "the envelope removed its spill directory while a holder kept the runtime"
        );
        drop(spill);
        drop(holder);
    }

    /// Caches and spill charge the process ledgers only for what they retain:
    /// empty caches withhold nothing, a cached range charges its bytes, a
    /// reference outliving its cache keeps them charged, and a query's spill
    /// charges the process scratch ledger until its file is gone.
    ///
    /// # Panics
    /// Panics when an idle cache holds a standing charge, a retained range is
    /// uncharged, bytes return while referenced, or spill bypasses scratch.
    #[test]
    fn cache_and_spill_ownership_share_process_capacity() {
        use std::io::Write as _;

        let root = tempfile::tempdir().expect("test root");
        let mut policy = policy(&[BifrostRole::Oracle]);
        policy.scratch_root = Some(root.path().join("spill"));
        let runtime = BifrostRuntimeResources::from_snapshot(snapshot(2 * 1024 * MIB), policy)
            .expect("an Oracle plan with a scratch root");
        let process = runtime.process();
        let roles = runtime.compose_roles().expect("composition");
        let oracle = roles.oracle().expect("Oracle capability");
        let idle = process.memory().used();
        let storage = crate::storage::BifrostStorage::new(
            &wyrd_storage::BackendConfig::Local {
                root: root.path().join("warehouse"),
            },
            crate::storage::BifrostStoragePolicy::resolve(
                crate::storage::BifrostStorageConfig::default(),
                2 * 1024 * MIB as u64,
                true,
            )
            .expect("default storage policy"),
        )
        .expect("local store")
        .with_oracle_caches(&oracle.metadata())
        .expect("caches compose");
        assert_eq!(
            process.memory().used(),
            idle,
            "empty caches withhold no process memory"
        );

        let ranges = storage
            .data_cache()
            .expect("an Oracle node has a range cache");
        let path = object_store::path::Path::from("tenant/spans/a.parquet");
        let _ = ranges.put(&path, 0..MIB as u64, bytes::Bytes::from(vec![7; MIB]));
        assert!(
            process.memory().used() >= idle + MIB as u64,
            "a cached range charges its retained bytes"
        );
        let held = ranges
            .get(&path, &(0..MIB as u64))
            .expect("the range is cached");
        drop(storage);
        assert!(
            process.memory().used() >= idle + MIB as u64,
            "a reference outliving its cache keeps the bytes charged"
        );
        drop(held);
        assert_eq!(
            process.memory().used(),
            idle,
            "the last reference returns them"
        );

        let scratch_idle = process.scratch().used();
        let query = oracle
            .try_acquire_query(analytical_query(8))
            .expect("an idle Oracle admits one analytical query");
        let file = query
            .execution()
            .runtime()
            .disk_manager
            .create_tmp_file("cache-and-spill")
            .expect("the query spills");
        file.open_writer()
            .expect("spill writer")
            .write_all(&[0; 4_096])
            .expect("the spill fits");
        assert_eq!(process.scratch().used(), scratch_idle + 4_096);
        drop(file);
        drop(query);
        assert_eq!(process.scratch().used(), scratch_idle);
    }

    /// One composition issues every capability from the single retained root.
    #[test]
    fn role_composition_issues_capabilities_from_one_root() {
        let runtime = BifrostRuntimeResources::from_snapshot(
            snapshot(2 * 1024 * MIB),
            policy(&[BifrostRole::Scribe, BifrostRole::Oracle, BifrostRole::Forge]),
        )
        .expect("all-role plan must fit");
        let roles = runtime.compose_roles().expect("composition");
        let oracle = roles.oracle().expect("Oracle capability");
        assert!(oracle.shares_root_with(&roles));
        assert!(runtime.shares_root_with(&roles));

        let request = interactive_query(8);
        let lease = oracle
            .try_acquire_query(request)
            .expect("Oracle query lease");
        let occupied = roles.snapshot().expect("the root observes its own lease");
        // Admission itself reserves no memory: the root is charged only as
        // this query's `DataFusion` consumers actually grow.
        assert_eq!(occupied.oracle_memory_used_bytes, 0);
        assert_eq!(occupied.oracle_active_queries, 1);
        let child = lease
            .try_split_memory("root-composition-test", MIB)
            .expect("one named child of the shared root");
        assert_eq!(
            roles
                .snapshot()
                .expect("the root observes a live child")
                .oracle_memory_used_bytes,
            MIB,
            "a query child competes beneath the shared process root"
        );
        drop(child);
        drop(lease);
        assert_eq!(
            oracle
                .snapshot()
                .expect("released")
                .governed_memory_used_bytes,
            0
        );
    }

    /// Scribe ownership transformations preserve one root and exact attribution.
    #[test]
    fn material_upper_bound_owns_single_materialization_and_exact_shrink_is_atomic() {
        let roles = BifrostRuntimeResources::composed_for_test(
            768 * MIB,
            512 * MIB as u64,
            [BifrostRole::Scribe, BifrostRole::Oracle],
        );
        let scribe = roles.scribe().expect("Scribe capability");
        let mut owner = scribe
            .try_acquire_memory(ScribeMemoryRequest {
                bytes: 96 * MIB,
                category: crate::scribe::memory::MemoryCategory::Active,
                shard: Some(3),
            })
            .expect("root admission");
        let child = owner.split(32 * MIB).expect("checked split");
        owner.merge(child).expect("checked merge");
        owner.resize(128 * MIB).expect("checked growth");
        owner
            .reclassify(crate::scribe::memory::MemoryCategory::Immutable)
            .expect("net-zero reclassification");
        let attribution = scribe
            .governor
            .attribution_snapshot()
            .expect("reconciled attribution");
        assert_eq!(
            attribution.category_bytes[crate::scribe::memory::MemoryCategory::Immutable as usize],
            128 * MIB
        );
        assert_eq!(attribution.shard_bytes.get(&3), Some(&(128 * MIB)));
        let before_shrink = scribe.snapshot().expect("pre-shrink snapshot");
        owner.resize(64 * MIB).expect("atomic exact shrink");
        let after_shrink = scribe.snapshot().expect("post-shrink snapshot");
        assert_eq!(
            before_shrink.scribe_memory_used_bytes - after_shrink.scribe_memory_used_bytes,
            64 * MIB
        );
        assert_eq!(owner.bytes(), 64 * MIB);
        drop(owner);
        assert_eq!(
            scribe
                .governor
                .snapshot()
                .expect("released snapshot")
                .scribe_memory_used_bytes,
            0
        );
    }

    /// The Scribe follower execution is shaped only by this node's own plan.
    ///
    /// A hot-tail fragment runs the fully local Oracle partition count for
    /// this pod's CPU, at the engine's default batch size, under the ceiling
    /// the Scribe passes, never a value the leader supplied, and it cannot
    /// spill: a Scribe owns no Oracle spill directory.
    ///
    /// # Panics
    /// Panics when the composed runtime has no Scribe capability, the
    /// follower execution or the local partition count cannot be derived, or
    /// the execution's shape, partition count, batch size, or disabled spill
    /// differs from the node-local plan.
    #[test]
    fn scribe_follower_execution_shape_contract() {
        let roles = BifrostRuntimeResources::composed_for_test(
            768 * MIB,
            512 * MIB as u64,
            [BifrostRole::Scribe],
        );
        let scribe = roles.scribe().expect("Scribe capability");
        let execution = scribe
            .follower_execution(ORACLE_PARTITION_MEMORY_BYTES)
            .expect("Scribe follower execution");
        let local = oracle_target_partitions(scribe.governor.plan().effective_cpu, 1.0)
            .expect("local partition count");

        assert_eq!(execution.shape(), OracleSessionShape::new(local));
        assert_eq!(execution.target_partitions(), local);
        let (state, task) = execution.session(datafusion::prelude::SessionConfig::new());
        assert!(Arc::ptr_eq(&task.runtime_env(), execution.runtime()));
        assert_eq!(
            state.config().batch_size(),
            ORACLE_BATCH_SIZE,
            "batch size is the fixed Oracle default, not a grant-derived value"
        );
        assert!(!execution.runtime().disk_manager.tmp_files_enabled());
    }

    /// A release attribution mismatch poisons the sole root and retains bytes.
    #[test]
    fn scribe_release_mismatch_poisons_root_without_reusing_capacity() {
        let roles = BifrostRuntimeResources::composed_for_test(
            768 * MIB,
            512 * MIB as u64,
            [BifrostRole::Scribe, BifrostRole::Oracle],
        );
        let scribe = roles.scribe().expect("Scribe capability");
        let owner = scribe
            .try_acquire_memory(ScribeMemoryRequest {
                bytes: 8,
                category: crate::scribe::memory::MemoryCategory::Queued,
                shard: Some(1),
            })
            .expect("root admission");
        scribe
            .governor
            .inner
            .state
            .lock()
            .expect("test state lock")
            .scribe_category_bytes[crate::scribe::memory::MemoryCategory::Queued as usize] = 0;
        drop(owner);
        assert_eq!(
            roles.health().reason(),
            Some(BifrostResourcePoisonReason::Accounting)
        );
    }

    /// An admitted leader and follower govern no memory until their pools grow.
    ///
    /// Slot units are the whole admission cost on both paths: a class quantum is
    /// a ceiling and a partition-planning input, never resident memory. This
    /// pins both halves — zero governed bytes while idle, and exact shared-root
    /// reconciliation once each side actually reserves — because reintroducing a
    /// synthetic charge would make the pod refuse work it can still serve.
    ///
    /// # Panics
    ///
    /// Panics when admission, growth, or release does not reconcile exactly.
    #[test]
    fn oracle_leader_and_follower_govern_no_memory_until_their_pools_grow() {
        let roles = BifrostRuntimeResources::composed_for_test(
            768 * MIB,
            512 * MIB as u64,
            [BifrostRole::Oracle],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let baseline = oracle.snapshot().expect("idle baseline");
        let leader = oracle
            .try_acquire_query(analytical_query(8))
            .expect("analytical leader");
        let follower = oracle
            .try_acquire_query(analytical_query(8))
            .expect("analytical follower");
        let admitted = oracle.snapshot().expect("admitted snapshot");
        assert_eq!(
            admitted.oracle_query_memory_used_bytes, 0,
            "neither an admitted leader nor an admitted follower holds governed bytes"
        );
        assert_eq!(admitted.oracle_memory_used_bytes, 0);
        assert_eq!(
            admitted.oracle_active_queries, 2,
            "both sides charge the one aggregate slot ledger"
        );

        // The first actual consumer growth is the first memory charge, and it is
        // the only figure the shared root reports.
        let leader_pool = Arc::clone(leader.execution().memory_pool());
        let follower_pool = Arc::clone(follower.execution().memory_pool());
        let leader_bytes = MemoryConsumer::new("leader-growth").register(&leader_pool);
        let follower_bytes = MemoryConsumer::new("follower-growth").register(&follower_pool);
        leader_bytes
            .try_grow(8 * MIB)
            .expect("the leader view funds its own growth");
        follower_bytes
            .try_grow(4 * MIB)
            .expect("the follower view funds its own growth");
        let grown = oracle.snapshot().expect("grown snapshot");
        assert_eq!(grown.oracle_query_memory_used_bytes, 12 * MIB);
        assert_eq!(oracle.shared_memory_reserved(), 12 * MIB);

        drop((leader_bytes, follower_bytes));
        assert_eq!(oracle.shared_memory_reserved(), 0);
        drop((leader, follower));
        assert_eq!(
            oracle.snapshot().expect("released snapshot"),
            baseline,
            "release restores every counter exactly"
        );
        assert!(oracle.health().reason().is_none());
    }

    /// `memory_used` follows a running query's growth and shrink.
    ///
    /// Owner grant and release refresh every capacity series, but a query's
    /// memory moves between those two points. This holds one admitted query
    /// while its pool grows fallibly, shrinks, and then grows infallibly past
    /// its grant, reading `memory_used` at each step: a gauge that only moved at
    /// grant or release would show zero while bytes are held, and one that
    /// counted only governed bytes would stop at the grant.
    ///
    /// # Panics
    ///
    /// Panics when admission or growth fails or `memory_used` disagrees with
    /// the bytes the running query holds.
    #[test]
    fn oracle_memory_gauges_track_growth_while_a_query_is_held() {
        let recorder = wyrd_bench::BenchmarkRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            let roles = BifrostRuntimeResources::composed_for_test(
                768 * MIB,
                512 * MIB as u64,
                [BifrostRole::Oracle],
            );
            let oracle = roles.oracle().expect("Oracle capability");
            let query = oracle
                .try_acquire_query(interactive_query(8))
                .expect("query owner");
            let gauge = |kind: &str| {
                recorder
                    .snapshot()
                    .gauges
                    .get(&format!("bifrost_oracle_local_bytes{{kind=\"{kind}\"}}"))
                    .copied()
            };
            let pool = Arc::clone(query.execution().memory_pool());
            let bytes = MemoryConsumer::new("gauge-growth").register(&pool);

            bytes.try_grow(8 * MIB).expect("fallible growth is funded");
            assert_eq!(gauge("memory_used"), (8 * MIB).to_f64());
            bytes.shrink(8 * MIB);
            assert_eq!(
                gauge("memory_used"),
                Some(0.0),
                "shrink lowers the gauge while the query is still held"
            );

            bytes.grow(2048 * MIB);
            let grant = query
                .execution()
                .granted_memory_bytes()
                .to_f64()
                .expect("grant is representable");
            assert!(
                gauge("memory_used").is_some_and(|value| value > grant),
                "infallible growth counts past the query's grant"
            );
            drop(bytes);
            drop(query);
            assert_eq!(gauge("memory_used"), Some(0.0));
        });
    }

    /// Query memory children nest under the admitted owner and charge the shared root.
    #[test]
    fn oracle_query_children_remain_nested_under_one_root_owner() {
        let roles = BifrostRuntimeResources::composed_for_test(
            768 * MIB,
            512 * MIB as u64,
            [BifrostRole::Scribe, BifrostRole::Oracle],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let query = oracle
            .try_acquire_query(interactive_query(8))
            .expect("query owner");
        let root_snapshot = oracle.snapshot().expect("root snapshot");
        let memory = query
            .try_split_memory("nested-query-test", 32 * MIB)
            .expect("nested memory child");
        assert_eq!(memory.bytes(), 32 * MIB);
        // Memory is not reserved at admission, so a memory child is a real
        // charge against the shared process root.
        let nested = oracle.snapshot().expect("nested snapshot");
        assert_eq!(
            nested.oracle_memory_used_bytes,
            root_snapshot.oracle_memory_used_bytes + 32 * MIB
        );
        drop(memory);
        drop(query);
        assert!(!oracle.snapshot().expect("released").oracle_query_active);
    }

    /// Exact interactive queries overlap until the slot ledger is full.
    ///
    /// Admission reserves neither memory nor disk, so slots are the only
    /// dimension that saturates and a refusal changes no counter.
    ///
    /// # Panics
    ///
    /// Panics when admission never saturates or a refusal or release mutates state.
    #[test]
    fn oracle_exact_queries_overlap_until_slot_exhaustion() {
        let roles = BifrostRuntimeResources::composed_for_test(
            1024 * MIB,
            512 * MIB as u64,
            [BifrostRole::Oracle],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let mut admitted = Vec::new();
        while let Ok(query) = oracle.try_acquire_query(interactive_query(8)) {
            admitted.push(query);
        }
        assert!(admitted.len() >= 2, "exact queries overlap");
        let occupied = oracle.snapshot().expect("aggregate snapshot");
        assert_eq!(
            occupied.oracle_query_memory_used_bytes, 0,
            "admission reserves no memory; the shared root is charged as consumers grow"
        );
        assert!(oracle.try_acquire_query(interactive_query(8)).is_err());
        assert_eq!(oracle.snapshot().expect("atomic refusal"), occupied);
        admitted.pop();
        admitted.push(
            oracle
                .try_acquire_query(interactive_query(8))
                .expect("release restores exact eligibility"),
        );
        drop(admitted);
        let released = oracle.snapshot().expect("released aggregate snapshot");
        assert_eq!(released.oracle_active_queries, 0);
        assert_eq!(released.oracle_memory_used_bytes, 0);
    }

    /// Live boot refuses any pod below the 4 GiB floor and accepts the floor
    /// itself, and the floor applies to the assigned budget: a process
    /// ceiling below it is refused however much memory the host has.
    ///
    /// # Panics
    /// Panics when a below-floor budget or ceiling boots, or the floor itself
    /// is refused.
    #[test]
    fn pod_memory_below_the_floor_is_refused() {
        assert!(matches!(
            require_pod_memory_floor(MIN_POD_MEMORY_BYTES - 1),
            Err(BifrostResourceError::InvalidPlan { .. })
        ));
        assert!(require_pod_memory_floor(MIN_POD_MEMORY_BYTES).is_ok());

        let scratch = tempfile::tempdir().expect("scratch root");
        let mut ceiling = policy(&[BifrostRole::Oracle]);
        ceiling.process_memory_limit_bytes = Some(MIN_POD_MEMORY_BYTES - 1);
        ceiling.scratch_root = Some(scratch.path().to_path_buf());
        assert!(matches!(
            BifrostRuntimeResources::detect(ceiling),
            Err(BifrostResourceError::InvalidPlan { .. })
        ));
    }

    /// Every query receives half the budget, floored and capped.
    #[test]
    fn oracle_query_memory_limit_is_half_the_budget_within_bounds() {
        assert_eq!(oracle_query_memory_limit(8 * 1024 * MIB), 4 * 1024 * MIB);
        assert_eq!(
            oracle_query_memory_limit(384 * MIB),
            ORACLE_PARTITION_MEMORY_BYTES,
            "the floor wins over half a small budget"
        );
        assert_eq!(
            oracle_query_memory_limit(128 * MIB),
            128 * MIB,
            "the limit never exceeds the budget"
        );
    }

    /// A session shape sets partitions and Oracle's fixed execution defaults;
    /// join preference and sort-spill reservation stay at the `DataFusion`
    /// defaults.
    #[test]
    fn oracle_session_shape_sets_only_partitions() {
        let config = OracleSessionShape::new(16).session_config();
        let defaults = SessionConfig::new();
        assert_eq!(config.target_partitions(), 16);
        assert_eq!(config.batch_size(), ORACLE_BATCH_SIZE);
        assert!(
            (config
                .options()
                .execution
                .skip_partial_aggregation_probe_ratio_threshold
                - ORACLE_SKIP_PARTIAL_AGGREGATION_PROBE_RATIO_THRESHOLD)
                .abs()
                < f64::EPSILON
        );
        assert_eq!(
            config.options().optimizer.prefer_hash_join,
            defaults.options().optimizer.prefer_hash_join
        );
        assert_eq!(
            config.options().execution.sort_spill_reservation_bytes,
            defaults.options().execution.sort_spill_reservation_bytes
        );
    }

    /// Analytical saturation preserves the derived Interactive slot floor.
    ///
    /// The floor is a slot rule, not a memory rule: nothing in the memory
    /// dimension reserves capacity for Interactive work, so this drives
    /// Analytical admission to its class maximum and proves an Interactive
    /// query still fits afterwards.
    #[test]
    fn analytical_capacity_preserves_one_interactive_quantum() {
        // Scratch and memory are deliberately generous so the slot ledger is the
        // dimension that binds; a memory refusal would hide the floor this covers.
        let mut policy = policy(&[BifrostRole::Oracle]);
        policy.oracle_query_slot_limit = Some(5);
        let mut probe = snapshot(1280 * MIB);
        probe.scratch_capacity_bytes = 64 * 1024 * MIB as u64;
        probe.scratch_available_bytes = 64 * 1024 * MIB as u64;
        let roles = BifrostRuntimeResources::from_snapshot(probe, policy)
            .expect("analytical reserve plan")
            .compose_roles()
            .expect("analytical reserve composition");
        let oracle = roles.oracle().expect("Oracle capability");
        let split = oracle.class_split();
        assert!(
            split.admits_analytical(),
            "the fixture must expose an analytical class to saturate"
        );
        let mut analytical = vec![
            oracle
                .try_acquire_query(analytical_query(8))
                .expect("analytical query below the class maximum"),
        ];
        while let Ok(query) = oracle.try_acquire_query(analytical_query(8)) {
            analytical.push(query);
        }
        let occupied = oracle.snapshot().expect("analytical owners at the maximum");
        assert!(
            oracle.live_slot_units() <= u64::from(split.analytical_max_units),
            "analytical saturation must never consume the interactive floor"
        );

        let refused = oracle.try_acquire_query(analytical_query(8));
        assert!(matches!(
            refused,
            Err(BifrostResourceError::Occupied { .. })
        ));
        assert_eq!(oracle.snapshot().expect("class refusal"), occupied);
        let interactive = oracle
            .try_acquire_query(interactive_query(8))
            .expect("protected interactive quantum remains available");
        let snapshot = oracle.snapshot().expect("mixed-class snapshot");
        assert_eq!(snapshot.oracle_interactive_queries, 1);
        assert_eq!(
            snapshot.oracle_analytical_queries as usize,
            analytical.len()
        );
        drop((analytical, interactive));
    }

    /// Query release is exact, idempotent, and outlived safely by a late child.
    #[test]
    fn oracle_release_paths_are_exact_and_idempotent() {
        let roles = BifrostRuntimeResources::composed_for_test(
            1024 * MIB,
            512 * MIB as u64,
            [BifrostRole::Oracle],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let mut explicit = oracle
            .try_acquire_query(interactive_query(8))
            .expect("explicit owner");
        let memory = explicit
            .try_split_memory("release-child", 1)
            .expect("memory child");
        drop(memory);
        explicit.release().expect("explicit release");
        explicit.release().expect("idempotent release");
        drop(explicit);
        let dropped = oracle
            .try_acquire_query(interactive_query(8))
            .expect("drop owner");
        drop(dropped);
        assert_eq!(
            oracle
                .snapshot()
                .expect("ordinary release")
                .oracle_active_queries,
            0
        );

        let late_roles = BifrostRuntimeResources::composed_for_test(
            1024 * MIB,
            512 * MIB as u64,
            [BifrostRole::Oracle],
        );
        let late_oracle = late_roles.oracle().expect("late child test capability");
        let owner = late_oracle
            .try_acquire_query(interactive_query(8))
            .expect("late child owner");
        let child = owner
            .try_split_memory("surviving-child", 1)
            .expect("surviving child");
        drop(owner);
        assert_eq!(
            late_roles.health().reason(),
            None,
            "a child still being torn down does not poison its owner's release"
        );
        drop(child);
        assert_eq!(late_roles.health().reason(), None);
        assert_eq!(
            late_oracle
                .snapshot()
                .expect("a late child leaves an unpoisoned root")
                .oracle_query_memory_used_bytes,
            0,
            "the late child returns its bytes through the shared root"
        );

        let underflow_roles = BifrostRuntimeResources::composed_for_test(
            1024 * MIB,
            512 * MIB as u64,
            [BifrostRole::Oracle],
        );
        let underflow_oracle = underflow_roles.oracle().expect("underflow test capability");
        let mut underflow_owner = underflow_oracle
            .try_acquire_query(interactive_query(8))
            .expect("underflow owner");
        underflow_oracle
            .governor
            .inner
            .state
            .lock()
            .expect("underflow state lock")
            .oracle_interactive_queries = 0;
        assert!(matches!(
            underflow_owner.release(),
            Err(BifrostResourceError::Poisoned { .. })
        ));
        assert_eq!(
            underflow_roles.health().reason(),
            Some(BifrostResourcePoisonReason::Accounting)
        );
        drop(underflow_owner);
    }

    /// A refused Oracle query mutates no counter and leaves the root usable.
    #[test]
    fn oracle_capability_refusal_is_atomic() {
        let roles = BifrostRuntimeResources::composed_for_test(
            768 * MIB,
            512 * MIB as u64,
            [BifrostRole::Scribe, BifrostRole::Oracle],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let held = oracle
            .try_acquire_query(interactive_query(8))
            .expect("first query owns one exact grant");
        let mut filled = Vec::new();
        while let Ok(query) = oracle.try_acquire_query(interactive_query(8)) {
            filled.push(query);
        }
        let occupied = oracle.snapshot().expect("occupied snapshot");
        assert!(oracle.try_acquire_query(interactive_query(8)).is_err());
        assert_eq!(
            oracle.snapshot().expect("post-refusal snapshot"),
            occupied,
            "a refusal must not mutate any counter"
        );
        drop(held);
        drop(filled);
        let released = oracle.snapshot().expect("released snapshot");
        assert_eq!(released.governed_memory_used_bytes, 0);
        assert!(!released.oracle_query_active);
        assert!(
            oracle.try_acquire_query(interactive_query(8)).is_ok(),
            "the root remains usable after a refusal"
        );
    }

    /// The Oracle runtime pool is the lease's own, and drop restores baselines.
    #[test]
    fn oracle_lease_pool_identity_and_drop_cleanup() {
        let roles = BifrostRuntimeResources::composed_for_test(
            1024 * MIB,
            512 * MIB as u64,
            [BifrostRole::Scribe, BifrostRole::Oracle],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let baseline = oracle.snapshot().expect("baseline");
        let query = oracle
            .try_acquire_query(interactive_query(8))
            .expect("query lease");
        let pool = Arc::clone(query.execution().memory_pool());
        assert!(
            Arc::ptr_eq(&pool, &Arc::clone(query.execution().memory_pool())),
            "the lease must issue one stable pool"
        );
        let reservation = MemoryConsumer::new("oracle-lease-identity").register(&pool);
        reservation
            .try_grow(query.execution().granted_memory_bytes())
            .expect("the lease pool admits exactly its grant");
        assert!(reservation.try_grow(1).is_err());
        reservation.shrink(query.execution().granted_memory_bytes());
        drop(query);
        assert_eq!(
            oracle.snapshot().expect("released"),
            baseline,
            "dropping the query lease must restore every baseline"
        );
    }
}
