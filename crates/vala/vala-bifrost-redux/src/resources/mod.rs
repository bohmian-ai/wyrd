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

use crate::oracle::memory::RegionDepot;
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

/// Closed outcome domain for role-memory lifecycle telemetry.
#[derive(Debug, Clone, Copy)]
enum MemoryTransitionResult {
    /// Memory acquisition succeeded.
    Acquired = 0,
    /// Memory acquisition was refused at the shared cap.
    Refused = 1,
    /// Held memory was released back to the shared cap.
    Released = 2,
}

impl MemoryTransitionResult {
    /// Returns the closed `result` label for this transition.
    const fn label(self) -> &'static str {
        match self {
            Self::Acquired => "acquired",
            Self::Refused => "refused",
            Self::Released => "released",
        }
    }
}

/// Pre-registered `metrics` handles for all closed `(MemoryHolder, result)`
/// combinations plus the pod-local Oracle `memory_used` gauge so steady-state
/// reservations and releases perform zero metric-key allocations.
#[derive(Debug)]
struct MemoryTransitionMetrics {
    /// Acquisition/refusal/release counters indexed by `[holder][result]`.
    counters: [[metrics::Counter; 3]; MEMORY_HOLDER_COUNT],
    /// Current held-bytes gauges indexed by `[holder]`.
    gauges: [metrics::Gauge; MEMORY_HOLDER_COUNT],
    /// Pod-local Oracle `memory_used` gauge.
    oracle_memory_used: metrics::Gauge,
}

impl MemoryTransitionMetrics {
    /// Registers all bounded role-memory counter and gauge handles once against
    /// the active `metrics` recorder.
    fn register() -> Self {
        const HOLDERS: [MemoryHolder; MEMORY_HOLDER_COUNT] = [
            MemoryHolder::Scribe,
            MemoryHolder::Oracle,
            MemoryHolder::Forge,
            MemoryHolder::Transport,
            MemoryHolder::Bulk,
        ];
        const RESULTS: [MemoryTransitionResult; 3] = [
            MemoryTransitionResult::Acquired,
            MemoryTransitionResult::Refused,
            MemoryTransitionResult::Released,
        ];
        let counters = std::array::from_fn(|h| {
            let role = HOLDERS[h].label();
            std::array::from_fn(|r| {
                metrics::counter!(
                    "bifrost_resource_acquisitions_total",
                    "role" => role,
                    "resource" => "memory",
                    "result" => RESULTS[r].label()
                )
            })
        });
        let gauges = std::array::from_fn(|h| {
            let role = HOLDERS[h].label();
            metrics::gauge!(
                "bifrost_resource_current_bytes",
                "role" => role,
                "resource" => "memory"
            )
        });
        let oracle_memory_used =
            metrics::gauge!("bifrost_oracle_local_bytes", "kind" => "memory_used");
        Self {
            counters,
            gauges,
            oracle_memory_used,
        }
    }

    /// Publishes one closed role-memory lifecycle transition using pre-registered
    /// handles without allocating.
    #[inline]
    fn record_transition(
        &self,
        holder: MemoryHolder,
        result: MemoryTransitionResult,
        current_bytes: usize,
    ) {
        self.counters[holder as usize][result as usize].increment(1);
        self.gauges[holder as usize].set(current_bytes.to_f64().unwrap_or(f64::MAX));
    }

    /// Updates the pod-local Oracle `memory_used` gauge using its cached handle.
    #[inline]
    fn record_oracle_memory_used(&self, bytes: usize) {
        self.oracle_memory_used
            .set(bytes.to_f64().unwrap_or(f64::MAX));
    }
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
fn record_oracle_capacity(
    state: &ResourceState,
    plan: &ResourcePlan,
    split: OracleClassSplit,
    memory_metrics: &MemoryTransitionMetrics,
) {
    metrics::gauge!("bifrost_oracle_local_bytes", "kind" => "memory_limit")
        .set(plan.managed_memory_bytes.to_f64().unwrap_or(f64::MAX));
    memory_metrics.record_oracle_memory_used(state.oracle_memory_used());
    metrics::gauge!("bifrost_oracle_local_slot_units", "kind" => "limit")
        .set(f64::from(split.total_units()));
    metrics::gauge!("bifrost_oracle_local_slot_units", "kind" => "used")
        .set(f64::from(state.oracle_active_queries()));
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

/// One Oracle owner's memory, each field read from its own owner.
///
/// No field derives from another: query and parked bytes come from the
/// Oracle query views and the region depot, cache and pin charges from the
/// governor's Oracle lease counter, allocator commitment from the decode
/// depot's reservation, and the root figure from the shared pool, which
/// Forge and Scribe followers also draw on. After [`OracleResources::retire`],
/// the last borrower's drop, and a footer sweep, every field reads zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OracleSettlementSample {
    /// Bytes live Oracle query views hold in the shared root pool, including
    /// their checked-out region buffers.
    pub query_bytes: usize,
    /// Root-pool bytes parked in the cross-query region depot.
    pub parked_bytes: usize,
    /// Oracle cache charges (metadata, footer, range, and dictionary) while
    /// the owner's caches are live; zero once it retired.
    pub cached_bytes: usize,
    /// Oracle cache charges still outstanding after the owner retired its
    /// caches: bytes only borrowers pin, returned on their last drop (a
    /// footer after the next sweep).
    pub pinned_bytes: usize,
    /// Governed capacity committed to the decode-buffer recycling allocator.
    pub allocator_committed_bytes: usize,
    /// Every byte reserved against the shared root pool, by any role.
    pub root_reserved_bytes: usize,
}

impl OracleSettlementSample {
    /// Returns every byte still held against this owner's settlement: root
    /// reservations, cache and pin charges, and allocator commitment.
    #[must_use]
    pub const fn retained_bytes(&self) -> usize {
        self.root_reserved_bytes
            .saturating_add(self.cached_bytes)
            .saturating_add(self.pinned_bytes)
            .saturating_add(self.allocator_committed_bytes)
    }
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
    /// Subset of [`Self::infallible_headroom_bytes`] attributed exclusively to
    /// `MemoryHolder::Oracle` so Forge overshoot never inflates Oracle usage.
    oracle_infallible_headroom_bytes: usize,
    /// Live Interactive queries; each holds one local slot unit.
    oracle_interactive_queries: u32,
    /// Live Analytical queries and follower graphs; each holds one slot unit.
    oracle_analytical_queries: u32,
    oracle_query_memory_used_bytes: usize,
    /// Bytes live [`OracleMemoryLease`]s own: Oracle metadata, footer, range,
    /// and dictionary cache charges held outside the shared root pool. A
    /// subset of `held_bytes[Oracle]` maintained at each lease's issue and
    /// release, so cache attribution never derives from another owner.
    oracle_lease_bytes: usize,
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
            oracle_infallible_headroom_bytes: 0,
            oracle_interactive_queries: 0,
            oracle_analytical_queries: 0,
            oracle_query_memory_used_bytes: 0,
            oracle_lease_bytes: 0,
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

    /// Returns Oracle query memory: governed query bytes plus Oracle's own
    /// infallible headroom, the value the `memory_used` gauge reports.
    const fn oracle_memory_used(&self) -> usize {
        self.oracle_query_memory_used_bytes
            .saturating_add(self.oracle_infallible_headroom_bytes)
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

include!("roles.rs");
include!("oracle_lease.rs");

#[cfg(test)]
mod settlement_tests;
#[cfg(test)]
mod tests;
