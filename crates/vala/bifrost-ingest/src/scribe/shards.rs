//! Fixed pod-local Scribe shard mailboxes and tenant round-robin scheduling.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::tables::identity::ContentHasher;
use arrow::record_batch::RecordBatch;
use chrono::{DateTime, Utc};

use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::sync::{mpsc, watch};
use vala_sql::queries::scribe_batch_commits::ScribeBatchCommit;
use vala_sql::{OperatorPool, ValaPostgres};
use wyrd_spec::ids::DataTenantId;

use crate::catalog::TableRef;
use crate::contracts::ScribeError;
use crate::resources::scribe_memory::MemoryCategory;
use crate::scribe::execution_lanes::{
    ScribeIngressCpuPool, ScribePersistenceCpuPool, ScribeWalCleanup, ScribeWalIoOp,
    ScribeWalIoPool, ScribeWalIoResult,
};
use crate::scribe::memory::ScribeOwnership;
use crate::scribe::memtable::{
    BucketMemorySnapshot, Memtable, MemtableStats, PressureCandidate, SealTriggerReason,
};
use crate::scribe::persistence::{
    ImmutableGeneration, PersistenceCompletion, PersistenceJob, PersistenceRuntime,
    PersistenceSubmitError,
};
use crate::scribe::preprocess::{AppendSliceId, PreparedAppend, PreparedSlice, PreparedSliceSet};
use crate::scribe::profile::{
    CONVERSION_DEFERRED_TOTAL, GROUP_CLOSE_TOTAL, GroupStages, record_group_size,
    record_group_stage,
};
use crate::scribe::routing::shard_for;
use crate::scribe::wal::{WalHandle, WalWriter};
use crate::stream_identity::StreamIdentity;

mod volume;

use volume::{VolumePart, VolumeSender, VolumeVerdict, VolumeWriter};

/// Every segment one group wrote, under each seal key that must retain it.
type KeyedSegments = Vec<(
    crate::scribe::seal_key::SealKey,
    Arc<crate::scribe::wal::WalSegment>,
)>;

type WalSegmentsByKey = HashMap<
    crate::scribe::seal_key::SealKey,
    HashMap<std::path::PathBuf, Arc<crate::scribe::wal::WalSegment>>,
>;

#[derive(Debug)]
struct PendingGeneration {
    generation: Arc<ImmutableGeneration>,
    binding: crate::catalog::TenantTableBinding,
    submitted: bool,
    /// Whether replay owns one queued wakeup for a full persistence queue.
    retry_scheduled: bool,
    replay_response: Option<
        tokio::sync::oneshot::Sender<
            Result<crate::scribe::replay::ReplayChunkResponse, ScribeError>,
        >,
    >,
    /// Whether this generation belongs to the shard's synchronous replay owner.
    replay_owned: bool,
    /// Ordering link the key's next generation waits on before its staged
    /// record; held while this generation is in flight until a later
    /// submission takes it (see [`crate::scribe::persistence::StagingOrder`]).
    successor: Option<tokio::sync::oneshot::Receiver<()>>,
}

/// One reconstructed generation waiting behind the sole replay identity owner.
#[derive(Debug)]
struct ReplayChunkGeneration {
    /// Immutable generation prepared from one sorted seal-key state.
    generation: Arc<ImmutableGeneration>,
    /// Catalog binding used by the persistence worker.
    binding: crate::catalog::TenantTableBinding,
}

/// Result of preparing one sorted seal-key state from a replay chunk.
enum PreparedReplayState {
    /// Durable identity already exists, so only WAL retirement remains.
    Retired(ReplayRetirement),
    /// Reconstructed generation and its exact Arrow ownership.
    Generation {
        /// Generation ready for serialized persistence.
        prepared: ReplayChunkGeneration,
        /// Exact reconstructed Arrow bytes adopted by the chunk owner.
        arrow_bytes: usize,
    },
}

/// Serializes every generation from one replay chunk through one identity lease.
#[derive(Debug)]
struct ReplayChunkOwner {
    /// Prepared generations not yet submitted, in stable seal-key order.
    remaining: VecDeque<ReplayChunkGeneration>,
    /// Generation currently awaiting persistence completion.
    current_generation: Option<u64>,
    /// Durable retirements accumulated for the complete chunk.
    retirements: Vec<ReplayRetirement>,
    /// Sole identity owner, present only between persistence generations.
    identity: Option<crate::scribe::memory::ReplayIdentityOwnership>,
    /// Synchronous WAL-lane response completed after the final generation.
    response: Option<
        tokio::sync::oneshot::Sender<
            Result<crate::scribe::replay::ReplayChunkResponse, ScribeError>,
        >,
    >,
}

/// Stable reconstruction output prepared before replay ownership is adopted.
struct PreparedReplayChunk {
    /// Reconstructed generations awaiting serialized persistence.
    generations: VecDeque<ReplayChunkGeneration>,
    /// Already-published generations eligible for WAL retirement.
    retirements: Vec<ReplayRetirement>,
    /// Exact Arrow bytes represented by `generations`.
    total_arrow_bytes: usize,
}

type PendingGenerationsByKey =
    HashMap<crate::scribe::seal_key::SealKey, VecDeque<PendingGeneration>>;

/// Resolves the physical table binding needed to persist one replayed seal.
///
/// # Errors
///
/// Returns an internal Scribe error when the replayed tenant/table identity is
/// not a valid catalog binding.
fn replay_binding(
    seal_key: &crate::scribe::seal_key::SealKey,
) -> Result<crate::catalog::TenantTableBinding, ScribeError> {
    crate::catalog::TenantTableBinding::resolve((seal_key.tenant, seal_key.table.clone())).map_err(
        |error| ScribeError::Internal {
            detail: error.to_string(),
        },
    )
}

/// Removes suppressed WAL attempts from one replay group while preserving
/// append order.
///
/// An attempt is a batch id plus the inclusive WAL range from its first slice
/// to its COMMIT, so suppressing one attempt keeps every other attempt at the
/// same id, including the canonical one the fence accepted.
fn retain_replayed_batches(
    replayed: &mut crate::scribe::replay::ReplayedSealKey,
    suppressed: &[([u8; 16], std::ops::RangeInclusive<u64>)],
) {
    let is_suppressed = |batch_id: &[u8; 16], lsn: u64| {
        suppressed
            .iter()
            .any(|(id, range)| id == batch_id && range.contains(&lsn))
    };
    let metas = std::mem::take(&mut replayed.append_metas);
    let data = std::mem::take(&mut replayed.data_records);
    for (meta, payload) in metas.into_iter().zip(data) {
        if !is_suppressed(&meta.batch_id, meta.wal_lsn.as_u64()) {
            replayed.append_metas.push(meta);
            replayed.data_records.push(payload);
        }
    }
    replayed
        .commits
        .retain(|commit| !is_suppressed(&commit.batch_id, commit.wal_lsn_max.as_u64()));
}

/// Durable artifact-range projection used to suppress already-published replay input.
#[derive(Debug, sqlx::FromRow)]
struct PublishedReplayRange {
    /// Inclusive first WAL slice represented by the atomic artifact set.
    wal_lsn_min: i64,
    /// Inclusive final WAL slice represented by the atomic artifact set.
    wal_lsn_max: i64,
    /// Number of artifact rows committed by the set transaction.
    artifact_count: i64,
    /// Smallest committed artifact ordinal.
    first_ordinal: Option<i16>,
    /// Largest committed artifact ordinal.
    last_ordinal: Option<i16>,
}

/// Selects only replay batches covered by one exact, contiguous atomic artifact set.
///
/// A range is evidence only when its stored ordinals are complete and its endpoints match the
/// first and last recovered append it covers. Ambiguous overlapping ranges suppress nothing.
///
/// # Errors
///
/// Returns [`ScribeError`] when a recovered WAL coordinate cannot fit `PostgreSQL` `bigint`.
fn exact_published_replay_batches(
    metas: &[crate::scribe::replay::ReplayedAppendMeta],
    published_ranges: &[PublishedReplayRange],
) -> Result<HashSet<[u8; 16]>, ScribeError> {
    let mut candidates = HashMap::<[u8; 16], usize>::new();
    for (range_index, published) in published_ranges.iter().enumerate() {
        let complete_ordinals = published.first_ordinal == Some(0)
            && published
                .last_ordinal
                .map(i64::from)
                .and_then(|ordinal| ordinal.checked_add(1))
                == Some(published.artifact_count);
        if !complete_ordinals || published.wal_lsn_min > published.wal_lsn_max {
            continue;
        }
        let overlaps_another_range =
            published_ranges
                .iter()
                .enumerate()
                .any(|(other_index, other)| {
                    other_index != range_index
                        && published.wal_lsn_min <= other.wal_lsn_max
                        && other.wal_lsn_min <= published.wal_lsn_max
                });
        if overlaps_another_range {
            continue;
        }
        let mut covered = Vec::new();
        for meta in metas {
            let lsn = i64::try_from(meta.wal_lsn.as_u64()).map_err(|_| ScribeError::Internal {
                detail: "replay file-list WAL coordinate exceeds bigint".to_owned(),
            })?;
            if published.wal_lsn_min <= lsn && lsn <= published.wal_lsn_max {
                covered.push((meta.batch_id, lsn));
            }
        }
        if covered.first().map(|(_, lsn)| *lsn) != Some(published.wal_lsn_min)
            || covered.last().map(|(_, lsn)| *lsn) != Some(published.wal_lsn_max)
        {
            continue;
        }
        for (batch_id, _) in covered {
            *candidates.entry(batch_id).or_default() += 1;
        }
    }
    Ok(candidates
        .into_iter()
        .filter_map(|(batch_id, evidence_count)| (evidence_count == 1).then_some(batch_id))
        .collect())
}

#[derive(Debug, Clone)]
struct RetainedGeneration {
    arrow_bytes: usize,
    /// Whether governed Arrow and memtable ownership has already been released.
    memory_released: bool,
    wal_segments: Vec<crate::scribe::wal::WalSegmentRef>,
    /// Replay identity retained when committed retirement cannot finish.
    replay_identity: Arc<Mutex<Option<crate::scribe::memory::ReplayIdentityOwnership>>>,
}

/// Sole retirement authority for one automatically rotated shard generation.
///
/// Members remain independent persistence units. They reference the same
/// closed segment set, but only this cohort may retire it after every member
/// reaches a terminal committed or already-identical outcome.
#[derive(Debug)]
struct ShardRotationCohort {
    /// Fixed shard whose active WAL and memtable were swapped together.
    shard_id: usize,
    /// Closed segments retained exactly once for the complete cohort.
    wal_segments: Vec<crate::scribe::wal::WalSegmentRef>,
    /// Stable seal identifiers that have not reached a terminal outcome.
    pending_member_seal_ids: BTreeSet<u64>,
}

/// Deterministic replay result used to install the sole segment owner.
#[derive(Debug, PartialEq, Eq)]
struct ReplayCohortPlan {
    /// Union of every segment still required after SQL/file-list suppression.
    wal_segments: Vec<crate::scribe::wal::WalSegmentRef>,
    /// Reconstructed members that must settle before that union can retire.
    pending_member_seal_ids: BTreeSet<u64>,
}

/// Plans one replay cohort from post-suppression members and retirements.
///
/// Suppressed or already-reconciled members contribute segment identity but no
/// pending seal ID. Surviving generations contribute both. This keeps replay's
/// sole retirement authority independent from member-local references.
fn plan_replay_cohort<'a>(
    pending: impl IntoIterator<Item = (u64, &'a [crate::scribe::wal::WalSegmentRef])>,
    suppressed: impl IntoIterator<Item = &'a [crate::scribe::wal::WalSegmentRef]>,
) -> ReplayCohortPlan {
    let mut wal_segments = Vec::new();
    let mut pending_member_seal_ids = BTreeSet::new();
    for (seal_id, segments) in pending {
        pending_member_seal_ids.insert(seal_id);
        wal_segments.extend_from_slice(segments);
    }
    for segments in suppressed {
        wal_segments.extend_from_slice(segments);
    }
    wal_segments.sort_by(|left, right| left.path.cmp(&right.path));
    wal_segments.dedup_by(|left, right| left.path == right.path);
    ReplayCohortPlan {
        wal_segments,
        pending_member_seal_ids,
    }
}

/// Transfers replay segment authority into either pending cohort members or final retirement.
fn assign_replay_segment_authority(
    prepared: &VecDeque<ReplayChunkGeneration>,
    retirements: &mut [ReplayRetirement],
) -> ReplayCohortPlan {
    let cohort = plan_replay_cohort(
        prepared.iter().map(|pending| {
            (
                pending.generation.generation_id.0,
                pending.generation.wal_segments.as_slice(),
            )
        }),
        retirements
            .iter()
            .map(|retirement| retirement.segments.as_slice()),
    );
    for retirement in retirements.iter_mut() {
        retirement.segments.clear();
    }
    if cohort.pending_member_seal_ids.is_empty()
        && let Some(final_retirement) = retirements.last_mut()
    {
        final_retirement.segments.clone_from(&cohort.wal_segments);
    }
    cohort
}

/// Absorbs every existing cohort connected by physical-segment overlap.
///
/// The repeated scan computes the transitive closure, so chunks that expose
/// `[A]`, then `[A, B]`, then `[B, C]` retain one owner for `[A, B, C]`.
/// Returned paths are the only paths not already retained by an absorbed
/// cohort and therefore the only paths that require a new WAL reference. The
/// returned indices identify cohorts the caller removes only after that retain
/// succeeds, preserving the original owners on refusal.
fn merge_replay_cohort(
    cohorts: &VecDeque<ShardRotationCohort>,
    mut plan: ReplayCohortPlan,
) -> (
    ReplayCohortPlan,
    Vec<crate::scribe::wal::WalSegmentRef>,
    Vec<usize>,
) {
    let newly_discovered = plan.wal_segments.clone();
    let mut absorbed_paths = BTreeSet::new();
    let mut absorbed_indices = BTreeSet::new();
    while let Some((index, absorbed)) = cohorts.iter().enumerate().find(|(index, cohort)| {
        !absorbed_indices.contains(index)
            && cohort.wal_segments.iter().any(|existing| {
                plan.wal_segments
                    .iter()
                    .any(|candidate| candidate.path == existing.path)
            })
    }) {
        absorbed_indices.insert(index);
        for segment in &absorbed.wal_segments {
            absorbed_paths.insert(segment.path.clone());
        }
        plan.wal_segments.extend(absorbed.wal_segments.clone());
        plan.pending_member_seal_ids
            .extend(absorbed.pending_member_seal_ids.iter().copied());
        plan.wal_segments
            .sort_by(|left, right| left.path.cmp(&right.path));
        plan.wal_segments
            .dedup_by(|left, right| left.path == right.path);
    }
    let retain = newly_discovered
        .into_iter()
        .filter(|segment| !absorbed_paths.contains(&segment.path))
        .collect();
    (plan, retain, absorbed_indices.into_iter().collect())
}

impl ShardRotationCohort {
    /// Marks one member terminal and reports whether the sole WAL owner may retire.
    fn complete_member(&mut self, seal_id: u64) -> bool {
        self.pending_member_seal_ids.remove(&seal_id) && self.pending_member_seal_ids.is_empty()
    }
}

/// WAL ownership deferred until the directory replay worker has stopped reading.
#[derive(Debug)]
pub(crate) struct ReplayRetirement {
    /// WAL handle that owns the replayed generation's retained segments.
    pub(crate) wal: WalHandle,
    /// Exact segment references released after the replay stream completes.
    pub(crate) segments: Vec<crate::scribe::wal::WalSegmentRef>,
    /// Stream whose manifest advances before its retained segments retire.
    pub(crate) stream: StreamIdentity,
    /// Seal key receiving the durable replay watermark.
    pub(crate) seal_key: crate::scribe::seal_key::SealKey,
    /// Inclusive durable watermark published for this generation.
    pub(crate) sealed_lsn: crate::scribe::wal::WalLsn,
}

/// Capacity of one shard command mailbox.
pub const SHARD_COMMAND_CAPACITY: usize = 256;

/// Maximum requests in one tenant scheduling group.
pub const MAX_GROUP_ITEMS: usize = 64;

/// Mailbox commands a shard routes before it again services ready group
/// completions, so a mailbox backlog cannot delay a ready ACK.
const MAILBOX_SERVICE_CHUNK: usize = MAX_GROUP_ITEMS;

#[derive(Debug, Clone, Default)]
pub(crate) struct PressureSignal {
    pub(crate) keys: Vec<crate::scribe::seal_key::SealKey>,
}

/// A value that can be scheduled by a Scribe shard.
pub trait ShardItem {
    /// Authenticated tenant owning the item.
    fn tenant(&self) -> DataTenantId;
    /// Logical table owning the item within its tenant.
    ///
    /// Scheduling is hierarchical, so an item must name its table as well as
    /// its tenant: a tenant-only view cannot tell one tenant's hot table from
    /// its quiet sibling, and would let the hot one consume the tenant's whole
    /// turn indefinitely.
    fn table(&self) -> &TableRef;
    /// In-flight bytes charged to the item.
    fn bytes(&self) -> usize;
    /// Client batch identity the item carries.
    ///
    /// A client retry reuses the ID, so the scheduler uses it with the tenant
    /// and table to keep two copies of one batch out of the same group.
    fn batch_id(&self) -> [u8; 16];
}

/// One fixed shard mailbox.
#[derive(Debug)]
pub struct ScribeShard<T> {
    /// Stable pod-local shard number.
    pub id: usize,
    sender: mpsc::Sender<T>,
}

impl<T> Clone for ScribeShard<T> {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            sender: self.sender.clone(),
        }
    }
}

impl<T> ScribeShard<T> {
    /// Try to send a command without waiting behind an overloaded shard.
    pub fn try_send(&self, item: T) -> Result<(), mpsc::error::TrySendError<T>> {
        self.sender.try_send(item)
    }
}

/// The pod-local shard mailboxes, one per configured shard.
#[derive(Debug)]
pub struct ScribeShardSet<T> {
    shards: Vec<ScribeShard<T>>,
    receivers: Option<Vec<mpsc::Receiver<T>>>,
}

impl<T> ScribeShardSet<T> {
    /// Constructs `shard_count` bounded shard mailboxes.
    #[must_use]
    pub fn new(shard_count: usize) -> Self {
        let channels = (0..shard_count).map(|id| {
            let (sender, receiver) = mpsc::channel(SHARD_COMMAND_CAPACITY);
            (ScribeShard { id, sender }, receiver)
        });
        let (shards, receivers): (Vec<_>, Vec<_>) = channels.unzip();
        Self {
            shards,
            receivers: Some(receivers),
        }
    }

    /// Return the canonical shard for one authenticated tenant/table.
    ///
    /// Every batch of the table, a retry included, lands on this shard.
    #[must_use]
    pub fn shard_for(&self, tenant: DataTenantId, table: &TableRef) -> &ScribeShard<T> {
        &self.shards[shard_for(tenant, table, self.shards.len())]
    }

    /// Return a sender by its fixed shard number.
    pub(crate) fn shard(&self, id: usize) -> ScribeShard<T> {
        self.shards[id].clone()
    }

    /// Take all shard receivers once for task startup.
    pub fn take_receivers(&mut self) -> Option<Vec<mpsc::Receiver<T>>> {
        self.receivers.take()
    }

    /// Returns the configured shard count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.shards.len()
    }

    /// Whether the topology has no shards. Geometry validation refuses zero.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.shards.is_empty()
    }
}

/// A tenant, table, and client batch id: the identity one batch holds while
/// a dispatched group owns it.
pub type BatchIdentity = (DataTenantId, TableRef, [u8; 16]);

/// Hierarchical tenant-then-table-fair pending scheduler owned by one shard.
///
/// Scheduling walks three levels, outermost first: tenants in round-robin
/// order, that tenant's tables in round-robin order, and one table's requests
/// in arrival order. Each turn takes exactly one complete request, so neither a
/// hot tenant nor a hot table inside a fair tenant can fill an fsync group
/// while a peer waits behind it, and ordering within any one table is still
/// strictly the order its requests arrived.
#[derive(Debug)]
pub struct TenantTableRoundRobin<T> {
    /// Per-tenant table queues and that tenant's own table rotation.
    pending_by_tenant: HashMap<DataTenantId, TenantTableQueues<T>>,
    /// Tenants with at least one pending request, in service order.
    active_tenants: VecDeque<DataTenantId>,
    /// Queued requests across every level.
    len: usize,
}

/// One tenant's table queues and its table-level rotation.
///
/// Kept as its own struct rather than a bare map so the rotation and the queues
/// it names can only be updated together; a rotation that outlived its queue
/// would hand a turn to a table with nothing to send.
#[derive(Debug)]
struct TenantTableQueues<T> {
    /// Arrival-ordered requests per table.
    by_table: HashMap<TableRef, VecDeque<T>>,
    /// Tables with at least one pending request, in service order.
    active_tables: VecDeque<TableRef>,
}

impl<T> TenantTableQueues<T> {
    /// Returns the request the table at `position` in the rotation would
    /// give, without taking it.
    ///
    /// Reads the front of that table's queue, which is the item
    /// [`TenantTableRoundRobin::pop_table_item`] pops while the rotation and
    /// queues stay in step.
    fn peek_table_item(&self, position: usize) -> Option<&T> {
        self.by_table
            .get(self.active_tables.get(position)?)?
            .front()
    }
}

impl<T> Default for TenantTableQueues<T> {
    fn default() -> Self {
        Self {
            by_table: HashMap::new(),
            active_tables: VecDeque::new(),
        }
    }
}

impl<T> Default for TenantTableRoundRobin<T> {
    fn default() -> Self {
        Self {
            pending_by_tenant: HashMap::new(),
            active_tenants: VecDeque::new(),
            len: 0,
        }
    }
}

impl<T: ShardItem> TenantTableRoundRobin<T> {
    /// Enqueues one request, activating its tenant and table exactly once.
    ///
    /// A tenant or table already in its rotation is not re-added: appending it
    /// again would give it two turns per cycle for as long as it stayed busy,
    /// which is precisely the unfairness the rotation exists to prevent.
    pub fn push(&mut self, item: T) {
        let tenant = item.tenant();
        let table = item.table().clone();
        let queues = self.pending_by_tenant.entry(tenant).or_default();
        let tenant_was_idle = queues.active_tables.is_empty();
        let queue = queues.by_table.entry(table.clone()).or_default();
        let table_was_idle = queue.is_empty();
        queue.push_back(item);
        self.len += 1;
        if table_was_idle {
            queues.active_tables.push_back(table);
        }
        if tenant_was_idle {
            self.active_tenants.push_back(tenant);
        }
    }

    /// Drains one bounded group in tenant-then-table round-robin order.
    ///
    /// Each iteration serves one request from the next tenant's next eligible
    /// table and requeues both levels behind their peers when either still
    /// has work. Tenants and tables whose queues emptied are dropped from the
    /// rotation entirely rather than left as empty entries a later turn would
    /// waste.
    ///
    /// A table whose next request carries an identity in `held`, one a
    /// dispatched group still owns, is skipped without losing its turn, so
    /// its later requests stay behind that request while other tables
    /// proceed. A tenant with every table skipped likewise keeps its place.
    ///
    /// The group never holds two copies of one tenant/table/batch identity:
    /// the owner's duplicate checks see a batch only after its group commits,
    /// so a second in-group copy would write its WAL slices twice. When the
    /// next request is such a copy, its tenant goes back to the front of the
    /// rotation, keeping its turn for the next group, and this group ends.
    pub fn pop_group(&mut self, held: &HashSet<BatchIdentity>) -> Vec<T> {
        let mut result = Vec::new();
        let mut batches = HashSet::new();
        let mut skipped = Vec::new();
        while result.len() < MAX_GROUP_ITEMS {
            let Some(tenant) = self.active_tenants.pop_front() else {
                break;
            };
            let Some(queues) = self.pending_by_tenant.get_mut(&tenant) else {
                continue;
            };
            let Some(position) = queues.active_tables.iter().position(|table| {
                queues
                    .by_table
                    .get(table)
                    .and_then(VecDeque::front)
                    .is_none_or(|item| !held.contains(&(tenant, table.clone(), item.batch_id())))
            }) else {
                skipped.push(tenant);
                continue;
            };
            // ponytail: a resent copy closes the group; the next group's
            // existing memtable and durable fence checks absorb it.
            if let Some(next) = queues.peek_table_item(position)
                && batches.contains(&(tenant, next.table().clone(), next.batch_id()))
            {
                self.active_tenants.push_front(tenant);
                break;
            }
            let Some(item) = Self::pop_table_item(queues, position) else {
                self.pending_by_tenant.remove(&tenant);
                continue;
            };
            batches.insert((tenant, item.table().clone(), item.batch_id()));
            self.len -= 1;
            result.push(item);
            if queues.active_tables.is_empty() {
                self.pending_by_tenant.remove(&tenant);
            } else {
                self.active_tenants.push_back(tenant);
            }
        }
        for tenant in skipped.into_iter().rev() {
            self.active_tenants.push_front(tenant);
        }
        result
    }

    /// Takes one request from the tenant's table at `position` in its
    /// rotation, moving that table behind its peers.
    ///
    /// Tables ahead of `position` keep their turn. Returns `None` only when
    /// the tenant has no table with pending work from `position` on, in
    /// which case the caller drops the tenant from the rotation.
    fn pop_table_item(queues: &mut TenantTableQueues<T>, position: usize) -> Option<T> {
        while let Some(table) = queues.active_tables.remove(position) {
            let Some(queue) = queues.by_table.get_mut(&table) else {
                continue;
            };
            let Some(item) = queue.pop_front() else {
                queues.by_table.remove(&table);
                continue;
            };
            if queue.is_empty() {
                queues.by_table.remove(&table);
            } else {
                queues.active_tables.push_back(table);
            }
            return Some(item);
        }
        None
    }

    /// Counts the queued requests at every level.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Counts, up to `limit`, the requests [`Self::pop_group`] may take
    /// now: each table's requests ahead of its first one whose identity is
    /// in `held` or repeats an earlier request of that table.
    ///
    /// Collection timing counts only these, so requests a dispatched group
    /// holds back never end the free slot's wait for arrivals.
    #[must_use]
    pub fn eligible(&self, held: &HashSet<BatchIdentity>, limit: usize) -> usize {
        let mut eligible = 0;
        let mut batches = Vec::new();
        for (tenant, queues) in &self.pending_by_tenant {
            for (table, queue) in &queues.by_table {
                batches.clear();
                for item in queue {
                    if eligible == limit {
                        return eligible;
                    }
                    let batch = item.batch_id();
                    if batches.contains(&batch) || held.contains(&(*tenant, table.clone(), batch)) {
                        break;
                    }
                    batches.push(batch);
                    eligible += 1;
                }
            }
        }
        eligible
    }

    /// Reports whether the shard has no queued requests at any level.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.active_tenants.is_empty()
    }

    /// Counts the queued requests and their charged bytes by walking every
    /// queue; diagnostics call it once per group, only while benchmarking.
    fn queued(&self) -> (usize, usize) {
        self.pending_by_tenant
            .values()
            .flat_map(|queues| queues.by_table.values())
            .flatten()
            .fold((0, 0), |(requests, bytes), item| {
                (requests + 1, bytes.saturating_add(item.bytes()))
            })
    }

    /// Records, only while benchmarking, why `group` closed and what still
    /// waits behind it; see [`GROUP_CLOSE_TOTAL`] and [`record_group_size`].
    ///
    /// The reason follows from [`Self::pop_group`]: a full group hit the
    /// limit, a short one with work left stopped before a duplicate or an
    /// identity a dispatched group holds, and a short one with none left
    /// exhausted the queues.
    fn record_closed(&self, group: &[T]) {
        if group.is_empty() || !wyrd_benchmark::enabled() {
            return;
        }
        let reason = if group.len() == MAX_GROUP_ITEMS {
            "limit"
        } else if self.is_empty() {
            "exhausted"
        } else {
            "duplicate"
        };
        metrics::counter!(GROUP_CLOSE_TOTAL, "reason" => reason).increment(1);
        let (requests, bytes) = self.queued();
        record_group_size("queued_requests", requests);
        record_group_size("queued_bytes", bytes);
    }
}

impl ShardItem for PreparedAppend {
    fn tenant(&self) -> DataTenantId {
        self.tenant
    }

    fn table(&self) -> &TableRef {
        &self.table
    }

    fn bytes(&self) -> usize {
        self.prepared_bytes
    }

    fn batch_id(&self) -> [u8; 16] {
        *self.batch_id.as_bytes()
    }
}

/// One command accepted by a fixed shard owner.
#[derive(Debug)]
pub(crate) enum ShardCommand {
    Append(Box<PreparedAppend>),
    FlushExpired {
        now: std::time::Instant,
    },
    /// Retire committed generations and acknowledge completion.
    ///
    /// Retirement is immediate: any `ImmutableState::Committed` generation is
    /// retired on this pass. Unlike [`ShardCommand::FlushExpired`], the
    /// `response` fires after the pass's physical WAL retirements finish, so
    /// a caller that must observe settled ownership has a definite boundary
    /// to await. The owner itself does not wait for them.
    RetireCommitted {
        /// Completes after the owner handles the retirement pass.
        response: tokio::sync::oneshot::Sender<Result<(), ScribeError>>,
    },
    PersistenceComplete {
        /// Durable persistence result awaiting shard-owned visibility publication.
        completion: Box<PersistenceCompletion>,
        /// Existing caller completion channel preserved independently of telemetry.
        waiter: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
        /// Private result returned after the shard completes its visibility transition.
        visibility_result: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    Replay {
        /// Complete synchronous replay handoff for one recorded shard lane.
        chunk: Box<crate::scribe::replay::ReplayChunk>,
        /// Settlement returned before the WAL scanner advances.
        response: tokio::sync::oneshot::Sender<
            Result<crate::scribe::replay::ReplayChunkResponse, ScribeError>,
        >,
    },
    /// Re-drive one replay generation after persistence queue progress.
    RetryReplayPersistence {
        /// Seal key whose FIFO front was unable to enter the bounded queue.
        seal_key: Box<crate::scribe::seal_key::SealKey>,
        /// Exact generation protected against stale retry notifications.
        generation_id: u64,
        /// Queue progress or terminal runtime-close result.
        progress: Result<(), ScribeError>,
    },
    FlushAll {
        response: tokio::sync::oneshot::Sender<Result<usize, ScribeError>>,
    },
    Shutdown,
}

/// Owns the mutable state machine for exactly one fixed Scribe shard.
///
/// The owner contains both the shard's dependencies and its scheduler, WAL
/// indexes, pending generations, retained generations, and lifecycle signals.
/// Keeping these values together makes FIFO, replay, memory release, and
/// shutdown transitions occur only at the shard boundary.
struct ShardOwner {
    /// Stable pod-local shard number used for routing and diagnostics.
    id: usize,
    /// Bounded command mailbox consumed in FIFO order.
    receiver: mpsc::Receiver<ShardCommand>,
    /// Coalescing memory/WAL pressure mailbox for this shard.
    pressure_receiver: watch::Receiver<Option<PressureSignal>>,
    /// Tenant-fair scheduler for admitted prepared appends.
    scheduler: TenantTableRoundRobin<PreparedAppend>,
    /// Whether this owner has received its shutdown command.
    shutting_down: bool,
    /// WAL segments currently associated with writable seal keys.
    wal_segments: WalSegmentsByKey,
    /// WAL-synced slices awaiting memtable insertion retry.
    synced_not_inserted: HashMap<AppendSliceId, WalSliceState>,
    /// Per-key immutable generations waiting for ordered persistence.
    pending_generations: PendingGenerationsByKey,
    /// Whole-shard automatic rotations that solely own closed WAL retirement.
    rotation_cohorts: VecDeque<ShardRotationCohort>,
    /// Retained WAL bytes the volume may hold before this shard flushes its
    /// keys pinning the oldest segment.
    wal_retained_bytes: u64,
    /// Pod-wide frozen bytes awaiting staging or upload past which a key
    /// selected by its size target or by memory pressure stays writable.
    freeze_limit_bytes: usize,
    /// At most one synchronous replay chunk advanced one generation at a time.
    replay_chunk: Option<ReplayChunkOwner>,
    /// Seal keys whose `flush_keys` attempt failed after the freeze but before
    /// the accounting move, leaving a stranded pending frozen generation
    /// (state A).
    ///
    /// Such a key is invisible to every writable-bucket enumeration (its bucket
    /// is gone) and to `pending_generations` (it was never queued), so a guard
    /// change alone could never re-drive it. `flush_keys` unions this set into
    /// its worked key list on entry, so every lifecycle signal that reaches
    /// `flush_keys` — age tick, pressure, explicit flush — retries the stranded
    /// seal even when the signal's own selection is empty. A key is removed on
    /// the attempt that completes it (or that finds nothing left to complete).
    seal_retry: HashSet<crate::scribe::seal_key::SealKey>,
    /// Published generations retained until grace-ordered WAL retirement.
    retained_generations: HashMap<u64, RetainedGeneration>,
    /// The oldest group, retained after unresolved SQL COMMIT ambiguity.
    ///
    /// Only the oldest dispatched group fences or inserts, so at most one
    /// group holds this slot. Once it is populated the shared governor is
    /// poisoned and the owner stops dispatching and fencing, so this group,
    /// any younger group retained in the pipeline, and already-admitted
    /// scheduler entries remain the complete bounded ambiguity set until
    /// process restart.
    retained_commit_ambiguity: Option<GroupWalState>,
    /// The bounded two-group write pipeline.
    pipeline: GroupPipeline,
    /// The volume writer this shard's groups are written, synced, and fenced
    /// through.
    volume: VolumeSender,
    /// This shard's memtable. Only this task writes it; live reads share it
    /// through [`ScribeShardRuntime::snapshot`] under the memtable's own locks.
    memtable: Arc<Memtable>,
    /// Bounded CPU lane for replay and persistence preparation.
    persistence_cpu: ScribePersistenceCpuPool,
    /// Admitted request-path CPU lane that shreds rows into a generation's layout before WAL.
    ingress_cpu: ScribeIngressCpuPool,
    /// Process-local learned Variant layouts a new generation pins when it opens.
    variant_layouts: Arc<crate::scribe::layout_cache::VariantLayoutCache>,
    /// Bounded WAL IO lane for append, sync, manifest, and retirement work.
    wal_io: ScribeWalIoPool,
    /// Optional immutable-generation persistence runtime.
    persistence: Option<Arc<PersistenceRuntime>>,
    /// Tenant-scoped Vala SQL pool used by WAL replay.
    control_postgres: Option<Arc<ValaPostgres>>,
    /// Operator session that fences this shard's groups; absent in WAL-only
    /// tests, where a group is accepted on its synced WAL alone.
    fence_operator: Option<OperatorPool>,
    /// Completion sender routed back to this owner's command mailbox.
    completion_tx: mpsc::Sender<ShardCommand>,
    /// Typed WAL stream identity for generations and replay.
    stream: StreamIdentity,
    /// WAL handle for this fixed shard.
    wal_handle: WalHandle,
    /// This shard's background WAL close and retirement backlog.
    cleanup: ScribeWalCleanup,
    /// Shared active/immutable memory ledger.
    memory_ownership: ScribeOwnership,
    /// Snapshot published for synchronous inspection callers.
    snapshot: Arc<Mutex<ShardMemtableSnapshot>>,
    /// Pod-global count of accepted appends not yet completed.
    pending: Arc<AtomicUsize>,
    /// Notification used by runtime drains to await accepted work.
    drained: Arc<Notify>,
    /// Pod-wide index this owner records its own committed, visible batches into.
    committed: Arc<crate::scribe::committed_batches::CommittedBatches>,
    /// One-shot retirement release fault used only by deterministic owner tests.
    #[cfg(test)]
    fail_next_retirement_release: bool,
    /// The isolated test owner's volume writer task, which a crash test
    /// aborts together with the owner.
    #[cfg(test)]
    volume_task: Option<tokio::task::JoinHandle<()>>,
    /// Pauses each group preparation until a test releases it: the sender
    /// reports that preparation was reached, then preparation takes one
    /// permit. Deterministic coordinator-ordering tests only.
    #[cfg(test)]
    preparation_hold: Option<(
        tokio::sync::mpsc::UnboundedSender<()>,
        Arc<tokio::sync::Semaphore>,
    )>,
}

/// Last owner-published state used by synchronous inspection surfaces.
#[derive(Debug, Clone, Default)]
pub(crate) struct ShardMemtableSnapshot {
    /// Aggregate writable, immutable, and pending-generation counters.
    pub(crate) stats: MemtableStats,
    /// Per-bucket memory totals used by inspection and pressure accounting.
    pub(crate) bucket_memory: Vec<BucketMemorySnapshot>,
    /// Writable buckets eligible for global pressure selection.
    pub(crate) pressure_candidates: Vec<PressureCandidate>,
}

/// The live fixed-shard Scribe runtime.
#[derive(Debug)]
pub(crate) struct ScribeShardRuntime {
    /// Fixed owner mailboxes used for internal and admitted commands.
    senders: Vec<ScribeShard<ShardCommand>>,
    /// Each owner's memtable, in shard order, read directly by live reads.
    memtables: Vec<Arc<Memtable>>,
    /// Coalescing pressure channels paired with the fixed owners.
    pressure_senders: Vec<watch::Sender<Option<PressureSignal>>>,
    /// Last snapshots published by the fixed owners.
    snapshots: Vec<Arc<Mutex<ShardMemtableSnapshot>>>,
    /// Retained owner tasks that graceful shutdown joins or abort shutdown cancels.
    tasks: tokio::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Abort handles used by the synchronous finalizer without acquiring the
    /// async join registry. Keeping these handles separate ensures a caller
    /// that has already exhausted its deadline can still cancel every owner
    /// even when graceful shutdown currently holds `tasks`.
    abort_handles: Mutex<Vec<tokio::task::AbortHandle>>,
    /// Accepted append commands that have not completed.
    pending: Arc<AtomicUsize>,
    /// Notification used to wake a drain when accepted work completes.
    drained: Arc<Notify>,
    /// Whether external shard admission has closed.
    closed: AtomicBool,
    /// Batches this pod's owners committed and made visible, consulted by the ingress
    /// to answer an honest retry without re-entering a shard.
    committed: Arc<crate::scribe::committed_batches::CommittedBatches>,
    /// Owner acknowledgements received through the graceful flush path.
    #[cfg(any(test, feature = "test-support"))]
    shutdown_flush_completions: AtomicUsize,
}

/// Configuration supplied to [`ScribeShardRuntime::start`].
///
/// All shard owners are started with this configuration. Committed generations
/// retire immediately at the first lifecycle sweep after their SQL commit; there
/// is no configurable grace period.
pub(crate) struct ScribeShardStartConfig {
    /// Validated independent geometry every shard rotation limit derives from.
    pub(crate) geometry: crate::scribe::geometry::ScribeGeometry,
    /// Active-generation max age consulted by the age seal predicate.
    ///
    /// Threaded from [`crate::scribe::ScribePressureConfig::seal_max_age`] into
    /// each owner's memtable the same way the size limit is, so the age trigger
    /// uses the configured seconds-scale value (D83 default 600 s).
    pub(crate) seal_max_age: std::time::Duration,
    /// Shared WAL writer used to create shard handles.
    pub(crate) wal: Arc<WalWriter>,
    /// Bounded CPU lane for replay and persistence preparation.
    pub(crate) persistence_cpu: ScribePersistenceCpuPool,
    /// Admitted request-path CPU lane that shreds rows into a generation's layout.
    pub(crate) ingress_cpu: ScribeIngressCpuPool,
    /// Process-local learned Variant layouts new generations pin.
    pub(crate) variant_layouts: Arc<crate::scribe::layout_cache::VariantLayoutCache>,
    /// Bounded WAL IO lane for append and retirement operations.
    pub(crate) wal_io: ScribeWalIoPool,
    /// Optional immutable-generation persistence runtime.
    pub(crate) persistence: Option<Arc<PersistenceRuntime>>,
    /// Tenant-scoped SQL owner used by WAL replay.
    pub(crate) control_postgres: Option<Arc<ValaPostgres>>,
    /// Operator session that fences each WAL group's batches across its
    /// tenants in one transaction; absent in WAL-only tests.
    pub(crate) fence_operator: Option<OperatorPool>,
    /// Typed pod stream identity.
    pub(crate) stream: StreamIdentity,
    /// Shared active/immutable memory ledger.
    pub(crate) memory_ownership: ScribeOwnership,
    /// Frozen bytes awaiting staging or upload past which a size or pressure
    /// freeze defers ([`crate::scribe::admission::AdmissionConfig::immutable_limit_bytes`]).
    pub(crate) freeze_limit_bytes: usize,
    /// Pod-wide registry every owner's memtable registers its generations in.
    pub(crate) hot_sources: Arc<crate::scribe::hot_source::ScribeHotSourceRegistry>,
}

/// Retains one task the shard runtime started, registering its abort handle
/// before its join handle so an abort reaches every retained task.
///
/// # Panics
///
/// Panics when the abort-handle registry is poisoned at startup.
fn retain_started_task(
    tasks: &mut Vec<tokio::task::JoinHandle<()>>,
    abort_handles: &Mutex<Vec<tokio::task::AbortHandle>>,
    task: tokio::task::JoinHandle<()>,
) {
    abort_handles
        .lock()
        .expect("Scribe shard abort-handle registry must not be poisoned at startup")
        .push(task.abort_handle());
    tasks.push(task);
}

impl ScribeShardRuntime {
    /// Returns every shard's memtable for one coherent live capture.
    ///
    /// A capture reads the memtables directly instead of asking the shard
    /// owners, so a query never waits behind an owner's queued writes. An
    /// owner inserts rows before it acknowledges them, so every acknowledged
    /// row is visible to a capture taken after the acknowledgement.
    ///
    /// # Errors
    /// Returns [`ScribeError::IngressClosed`] when the runtime has shut down.
    pub(crate) fn memtables(&self) -> Result<&[Arc<Memtable>], ScribeError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ScribeError::IngressClosed);
        }
        Ok(&self.memtables)
    }

    /// Closes shard admission before any potentially stalled graceful wait.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Aborts every retained shard owner that remains after graceful cleanup.
    ///
    /// This operation never awaits and does not depend on the async join
    /// registry lock. Graceful shutdown may still be joining owners when the
    /// process deadline expires; the retained abort handles therefore provide
    /// a bounded, observable cancellation path instead of silently leaving an
    /// owner alive after `try_lock` contention.
    pub(crate) fn abort_retained(&self) -> usize {
        let handles = match self.abort_handles.lock() {
            Ok(mut handles) => std::mem::take(&mut *handles),
            Err(poisoned) => {
                tracing::error!("Scribe shard abort-handle registry is poisoned");
                std::mem::take(&mut *poisoned.into_inner())
            }
        };
        let mut aborted = 0;
        for handle in handles {
            if !handle.is_finished() {
                handle.abort();
                aborted += 1;
            }
        }
        metrics::counter!("bifrost_scribe_shard_abort_total").increment(aborted as u64);
        aborted
    }

    /// Releases completed join handles when the async registry is available.
    ///
    /// This is bookkeeping only: owner cancellation is already guaranteed by
    /// [`Self::abort_retained`]'s lock-independent abort handles. Contention
    /// leaves the handles retained for their eventual owner drop and never
    /// delays the caller's deadline-expiry path.
    pub(crate) fn clear_retained_join_handles(&self) {
        if let Ok(mut tasks) = self.tasks.try_lock() {
            tasks.clear();
        }
    }

    /// Takes every retained owner's join handle, so a test can await the
    /// owners' termination after aborting them.
    #[cfg(test)]
    pub(crate) async fn take_owners_for_test(&self) -> Vec<tokio::task::JoinHandle<()>> {
        std::mem::take(&mut *self.tasks.lock().await)
    }

    /// Retains one never-completing owner and returns its abort probe.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn install_shutdown_stall_for_test(&self) -> tokio::task::AbortHandle {
        let task = tokio::spawn(std::future::pending::<()>());
        let abort = task.abort_handle();
        self.abort_handles
            .lock()
            .expect("Scribe shard abort-handle registry must not be poisoned")
            .push(abort.clone());
        self.tasks.lock().await.push(task);
        abort
    }
    /// Starts one shard owner and bounded command mailbox per configured shard.
    ///
    /// # Panics
    ///
    /// Panics if a shard cannot obtain its WAL handle; that is a construction
    /// invariant because geometry validation bounds the shard count by what
    /// the WAL can name.
    pub(crate) fn start(config: ScribeShardStartConfig, runtime: &Handle) -> Arc<Self> {
        let wal_retained_bytes = config.geometry.wal_retained_bytes();
        let key_target_bytes =
            usize::try_from(config.geometry.staging_target_file_size_bytes()).unwrap_or(usize::MAX);
        let shard_count = config.geometry.shard_count();
        let mut set = ScribeShardSet::<ShardCommand>::new(shard_count);
        let receivers = set.take_receivers().unwrap_or_default();
        let senders: Vec<ScribeShard<ShardCommand>> =
            (0..shard_count).map(|id| set.shard(id)).collect();
        let pending = Arc::new(AtomicUsize::new(0));
        let drained = Arc::new(Notify::new());
        let committed = Arc::new(crate::scribe::committed_batches::CommittedBatches::default());
        let mut tasks = Vec::with_capacity(shard_count + 1);
        let mut memtables = Vec::with_capacity(shard_count);
        let abort_handles = Mutex::new(Vec::with_capacity(shard_count + 1));
        let pressure_channels = (0..shard_count)
            .map(|_| watch::channel(None))
            .collect::<Vec<_>>();
        let pressure_senders = pressure_channels
            .iter()
            .map(|(sender, _)| sender.clone())
            .collect::<Vec<_>>();
        let snapshots = (0..shard_count)
            .map(|_| Arc::new(Mutex::new(ShardMemtableSnapshot::default())))
            .collect::<Vec<_>>();
        let (volume, volume_writer) = VolumeWriter::new();
        for (id, receiver) in receivers.into_iter().enumerate() {
            let wal_handle = config.wal.handle_for_shard(id).unwrap_or_else(|error| {
                panic!("fixed shard WAL handle must be constructible: {error}")
            });
            let (_, pressure_receiver) = &pressure_channels[id];
            let memtable = Arc::new(
                Memtable::new_with_config(key_target_bytes, config.seal_max_age)
                    .with_hot_sources(id, Arc::clone(&config.hot_sources)),
            );
            memtables.push(Arc::clone(&memtable));
            let owner = ShardOwner {
                id,
                receiver,
                pressure_receiver: pressure_receiver.clone(),
                scheduler: TenantTableRoundRobin::default(),
                shutting_down: false,
                wal_segments: WalSegmentsByKey::new(),
                synced_not_inserted: HashMap::new(),
                pending_generations: PendingGenerationsByKey::new(),
                rotation_cohorts: VecDeque::new(),
                wal_retained_bytes,
                freeze_limit_bytes: config.freeze_limit_bytes,
                replay_chunk: None,
                seal_retry: HashSet::new(),
                retained_generations: HashMap::new(),
                retained_commit_ambiguity: None,
                pipeline: GroupPipeline::default(),
                volume: volume.clone(),
                memtable: Arc::clone(&memtable),
                persistence_cpu: config.persistence_cpu.clone(),
                ingress_cpu: config.ingress_cpu.clone(),
                variant_layouts: Arc::clone(&config.variant_layouts),
                wal_io: config.wal_io.clone(),
                persistence: config.persistence.clone(),
                control_postgres: config.control_postgres.clone(),
                fence_operator: config.fence_operator.clone(),
                completion_tx: senders[id].sender.clone(),
                stream: config.stream,
                cleanup: ScribeWalCleanup::new(config.wal_io.clone(), wal_handle.clone()),
                wal_handle,
                memory_ownership: config.memory_ownership.clone(),
                snapshot: Arc::clone(&snapshots[id]),
                pending: Arc::clone(&pending),
                drained: Arc::clone(&drained),
                committed: Arc::clone(&committed),
                #[cfg(test)]
                fail_next_retirement_release: false,
                #[cfg(test)]
                volume_task: None,
                #[cfg(test)]
                preparation_hold: None,
            };
            retain_started_task(&mut tasks, &abort_handles, runtime.spawn(owner.run()));
        }
        drop(volume);
        // Listed last: it exits once every owner dropped its sender, so a
        // graceful join reaches it after the owners.
        retain_started_task(
            &mut tasks,
            &abort_handles,
            runtime.spawn(volume_writer.run()),
        );
        Arc::new(Self {
            senders,
            memtables,
            pressure_senders,
            snapshots,
            tasks: tokio::sync::Mutex::new(tasks),
            abort_handles,
            pending,
            drained,
            closed: AtomicBool::new(false),
            committed,
            #[cfg(any(test, feature = "test-support"))]
            shutdown_flush_completions: AtomicUsize::new(0),
        })
    }

    /// Returns the shard lane that owns one tenant/table in this runtime's
    /// topology.
    ///
    /// Admission attributes memory to this lane and [`Self::try_send`]
    /// dispatches to it, so both read the one running shard count.
    #[must_use]
    pub(crate) fn lane_for(&self, tenant: DataTenantId, table: &TableRef) -> usize {
        shard_for(tenant, table, self.senders.len())
    }

    /// Returns the number of running shard owners.
    #[must_use]
    pub(crate) fn shard_count(&self) -> usize {
        self.senders.len()
    }

    /// This pod's committed-batch mirror, shared with receipt cleanup.
    pub(crate) fn committed(&self) -> Arc<crate::scribe::committed_batches::CommittedBatches> {
        Arc::clone(&self.committed)
    }

    /// Rows of `append` when it is an honest retry of a batch some owner
    /// already fenced and made visible, so the ingress can acknowledge it with
    /// no first commit instead of queueing it behind fresh writes.
    ///
    /// The batch must match the recorded tenant, batch id, table, accepting
    /// table version, logical slice-set digest, and slice count. Anything else returns `None` and the
    /// append takes the shard path, whose durable fence decides it; a fresh
    /// batch costs one map probe and no digest.
    pub(crate) fn committed_duplicate_rows(&self, append: &PreparedAppend) -> Option<u64> {
        if !self.committed.knows(append.tenant, append.batch_id) {
            return None;
        }
        let (logical_digest, slice_count, rows) = append.logical_identity()?;
        let batch = crate::scribe::committed_batches::CommittedBatch {
            table_fqn: append.table.fqn(),
            table_version: append.table_version()?,
            logical_digest,
            slice_count,
        };
        self.committed
            .contains(append.tenant, append.batch_id, &batch)
            .then_some(rows)
    }

    /// Table version the pod-wide index recorded for `(tenant, batch_id)`
    /// in `table_fqn`, so a request that states no version is prepared under
    /// the one that accepted it.
    pub(crate) fn committed_version(
        &self,
        tenant: DataTenantId,
        batch_id: uuid::Uuid,
        table_fqn: &str,
    ) -> Option<wyrd_spec::vala::ids::TableVersion> {
        self.committed.version(tenant, batch_id, table_fqn)
    }

    /// Enqueue a prepared request onto its deterministic shard.
    ///
    /// The shard is selected by [`Self::lane_for`] so that
    /// distinct batch ids for one (tenant, table) spread across lanes while a
    /// client retry (same `batch_id`) lands on the lane holding its dedup state.
    ///
    /// # Errors
    /// Returns [`ScribeError::IngressClosed`] when the runtime has shut down, or
    /// [`ScribeError::IngestBusy`] when the target shard mailbox is full.
    pub(crate) fn try_send(&self, mut append: PreparedAppend) -> Result<(), ScribeError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ScribeError::IngressClosed);
        }
        let shard = self.lane_for(append.tenant, &append.table);
        let table_name = append.table.fqn();
        if let Some(memory) = append.memory.as_mut() {
            memory.transfer_category(MemoryCategory::Queued)?;
        }
        self.pending.fetch_add(1, Ordering::AcqRel);
        let result = self.senders[shard].try_send(ShardCommand::Append(Box::new(append)));
        if let Err(error) = result {
            self.pending.fetch_sub(1, Ordering::AcqRel);
            self.drained.notify_waiters();
            return Err(match error {
                mpsc::error::TrySendError::Full(ShardCommand::Append(_)) => {
                    ScribeError::IngestBusy { table: table_name }
                }
                mpsc::error::TrySendError::Closed(_) | mpsc::error::TrySendError::Full(_) => {
                    ScribeError::IngressClosed
                }
            });
        }
        Ok(())
    }

    /// Queue one age/pressure flush request per fixed shard owner.
    pub(crate) fn request_expired_flush(&self, now: std::time::Instant) {
        for sender in &self.senders {
            let _ = sender.try_send(ShardCommand::FlushExpired { now });
        }
    }

    /// Run one committed-generation retirement pass across every shard.
    ///
    /// Unlike [`ShardSet::request_expired_flush`], which coalesces a
    /// best-effort age signal, this waits until every owner has completed its
    /// pass. `Scribe::flush_staged` uses it to release the Arrow copies of the
    /// generations it just published rather than leaving them owned until the
    /// next age tick.
    ///
    /// Retirement is immediate: all `ImmutableState::Committed` generations are
    /// retired on this call.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngressClosed`] when an owner has stopped, or an
    /// owner-reported retirement error when one shard cannot process the pass.
    pub(crate) async fn retire_committed(&self) -> Result<(), ScribeError> {
        for sender in &self.senders {
            let (response, result) = tokio::sync::oneshot::channel();
            sender
                .sender
                .send(ShardCommand::RetireCommitted { response })
                .await
                .map_err(|_| ScribeError::IngressClosed)?;
            result.await.map_err(|_| ScribeError::Internal {
                detail: "shard dropped retirement response".to_owned(),
            })??;
        }
        Ok(())
    }

    /// Fan out a pressure-flush signal to every shard owner.
    ///
    /// After a shard-count change, replay can leave a seal key with buckets on
    /// more than one lane, so the pressure signal is broadcast to all
    /// shards. Each shard flushes from its own locally-held bucket set; shards
    /// with no bucket for a given key no-op (existing empty-bucket skip in
    /// `flush_keys`).
    pub(crate) fn request_pressure_flush(&self, keys: &[crate::scribe::seal_key::SealKey]) {
        if keys.is_empty() {
            return;
        }
        for sender in &self.pressure_senders {
            sender.send_replace(Some(PressureSignal {
                keys: keys.to_owned(),
            }));
        }
    }

    /// Flush every active bucket through its owning shard.
    ///
    /// Shards flush one after another. Returns the writable rows the shards
    /// froze, summed across shards.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a shard mailbox is closed or a shard
    /// cannot freeze its writable generations.
    pub(crate) async fn flush_all(&self) -> Result<usize, ScribeError> {
        let mut rows = 0;
        for sender in &self.senders {
            let (response, result) = tokio::sync::oneshot::channel();
            sender
                .sender
                .send(ShardCommand::FlushAll { response })
                .await
                .map_err(|_| ScribeError::IngressClosed)?;
            rows += result.await.map_err(|_| ScribeError::Internal {
                detail: "shard dropped shutdown flush response".to_owned(),
            })??;
            #[cfg(any(test, feature = "test-support"))]
            self.shutdown_flush_completions
                .fetch_add(1, Ordering::AcqRel);
        }
        Ok(rows)
    }

    /// Wait until all accepted shard commands have completed.
    pub(crate) async fn drain(&self) {
        loop {
            let notified = self.drained.notified();
            if self.pending.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Return the number of accepted append commands not yet completed.
    #[must_use]
    pub(crate) fn pending_items(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    /// Read owner-published state without touching any generation map.
    pub(crate) fn memtable_snapshots(&self) -> Result<Vec<ShardMemtableSnapshot>, ScribeError> {
        self.snapshots
            .iter()
            .map(|snapshot| {
                snapshot
                    .lock()
                    .map(|snapshot| snapshot.clone())
                    .map_err(|_| ScribeError::Internal {
                        detail: "shard inspection snapshot lock poisoned".to_owned(),
                    })
            })
            .collect()
    }

    /// Clone the fixed owner channels for synchronous WAL-lane replay routing.
    pub(crate) fn replay_senders(&self) -> Vec<mpsc::Sender<ShardCommand>> {
        self.senders
            .iter()
            .map(|sender| sender.sender.clone())
            .collect()
    }

    /// Drains accepted commands and joins shard owners until `deadline`.
    ///
    /// [`Self::close`] must run first. Cancellation or deadline expiry may
    /// leave partial graceful progress; [`Self::abort_retained`] remains the
    /// mandatory finalizer and ensures no Tokio owner survives shutdown.
    pub(crate) async fn shutdown(&self, deadline: std::time::Instant) {
        self.drain().await;
        for sender in &self.senders {
            let _ = sender.try_send(ShardCommand::Shutdown);
        }
        let Ok(mut tasks) =
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), self.tasks.lock())
                .await
        else {
            return;
        };
        for mut task in tasks.drain(..) {
            if tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
    }
}

mod commit_loop;
mod owner;
mod pipeline;
use commit_loop::{
    is_expected_wal_capacity, record_flush, record_retirement, record_seal, record_seal_failure,
};
#[cfg(test)]
use pipeline::{
    COLLECTION_TARGET, COLLECTION_WAIT, CONVERSION_WINDOW, DurableSlice, GroupCollection,
    PlannedConversion, run_conversions,
};
use pipeline::{
    FencedGroup, GroupCommit, GroupPipeline, GroupSlot, GroupStage, GroupWalLane, GroupWalState,
    PlannedGroupWrite, ShardWake, WalSliceState, WalStageResult, WrittenGroup,
};
#[cfg(test)]
mod tests;
