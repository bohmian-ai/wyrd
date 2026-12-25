//! In-memory row buffer keyed by seal-key with seal predicate.
//!
//! The memtable holds Arrow buffers + paired append metadata per
//! `SealKey = (DataTenantId, TableRef, TimePartition)`. Rotation is driven by
//! retained Arrow size, active-generation age, and global pressure. Automatic
//! writer rotation swaps every non-empty bucket as one shard cohort; selective
//! pressure and explicit seals continue to freeze individual keys.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use arrow::array::RecordBatch;
use arrow::datatypes::{DataType, FieldRef, Schema, SchemaRef};
use datafusion::common::stats::Precision;
use datafusion::common::{ColumnStatistics, ScalarValue, Statistics};
use uuid::Uuid;
use wyrd_spec::DataTenantId;

use crate::contracts::ScribeError;
use crate::scan_sizing::batch_statistics;
use crate::scribe::seal_key::SealKey;
use crate::scribe::wal::ScribeAppendMeta;
use crate::tables::fields::PARQUET_FIELD_ID;
use crate::tables::identity::ContentDigest;

/// Estimated Arrow bytes at which the active generation rotates.
pub const MEMTABLE_ROTATION_BYTES: usize = 512 * 1024 * 1024;
/// Fallback active-generation max age used by [`Memtable::new`] and
/// [`Memtable::new_with_rotation`] when no runtime value is supplied.
///
/// Production wiring threads the D83 seconds-scale
/// [`crate::scribe::ScribePressureConfig::seal_max_age`] (600 s) through the
/// shard runtime instead of reading this constant, so trickle workloads get
/// bounded visibility latency. This value is retained only so bare-`Memtable`
/// unit tests keep compiling.
pub const ACTIVE_GENERATION_MAX_AGE: Duration = Duration::from_mins(10);

/// Closed reason a memtable bucket was sealed/rotated (D83/D84 seam).
///
/// Every seal or rotation event classifies into exactly one variant.
/// `MemtableBucket::should_seal_at` distinguishes [`SealTriggerReason::Size`]
/// from [`SealTriggerReason::Age`]; the coordinated ingress-pressure path tags
/// [`SealTriggerReason::Pressure`]. T40 (18-H2) reads this to label the
/// `bifrost_scribe_seal_total{trigger}` counter, so the variant names are a
/// normative interface, not implementor latitude.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealTriggerReason {
    /// `bytes_accumulated >= rotation_bytes` (size trigger).
    Size,
    /// Active generation exceeded `seal_max_age` (age trigger).
    Age,
    /// Coordinated ingress-pressure seal toward the low-water mark.
    Pressure,
    /// The volume's retained WAL passed its cap and this key pins the
    /// oldest segment.
    WalCap,
}

impl SealTriggerReason {
    /// Return the stable lowercase label used by seal telemetry.
    ///
    /// The returned string is the value T40 attaches as the `trigger` label on
    /// `bifrost_scribe_seal_total`; keep it stable across changes.
    #[must_use]
    pub fn as_label(self) -> &'static str {
        match self {
            Self::Size => "size",
            Self::Age => "age",
            Self::Pressure => "pressure",
            Self::WalCap => "wal_cap",
        }
    }
}

/// Memtable — in-memory row buffer keyed by seal-key.
///
/// Each seal-key holds an Arrow buffer and its paired `ScribeAppendMeta`
/// list. Freezing a seal-key detaches an immutable snapshot.
///
/// Retirement is immediate: a generation is eligible the moment it enters
/// [`ImmutableState::Durable`], which is only reached after the fenced
/// `vala.file_list` transaction commits. Retired Arrow memory is
/// released before WAL segment retirement is submitted, preserving the
/// ordering contract in `ShardOwner::retire_committed`.
#[derive(Debug)]
pub struct Memtable {
    pub(crate) writable: Arc<RwLock<HashMap<SealKey, MemtableBucket>>>,
    pub(crate) immutable: Arc<RwLock<HashMap<SealKey, Vec<ImmutableEntry>>>>,
    next_seal_id: Arc<AtomicU64>,
    rotation_bytes: usize,
    /// Runtime active-generation max age consulted by the seal predicates.
    ///
    /// Threaded from [`crate::scribe::ScribePressureConfig::seal_max_age`]
    /// through the shard runtime the same way `rotation_bytes` is threaded, so
    /// the age trigger uses the configured seconds-scale value rather than the
    /// [`ACTIVE_GENERATION_MAX_AGE`] constant.
    seal_max_age: Duration,
    /// Pod-local shard lane this memtable belongs to, for registry identity.
    ///
    /// Zero for a bare memtable in a unit test, which registers nothing.
    shard_id: usize,
    /// Pod-wide authority registry, when this memtable belongs to a pod.
    ///
    /// Every immutable generation is registered here as memtable-authoritative
    /// and forgotten when it retires, which is what lets the staging and
    /// publication owners move that authority forward and what stops a
    /// generation's Arrow from being released while nothing durable holds its
    /// rows. A bare memtable in a unit test has no pod and therefore no
    /// registry; it tracks no authority and none is asked of it.
    hot_sources: Option<Arc<crate::scribe::hot_source::ScribeHotSourceRegistry>>,
}

/// Aggregate memory and generation state for a Scribe pod.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemtableStats {
    /// Rows in writable buckets.
    pub writable_rows: usize,
    /// Estimated bytes in writable buckets.
    pub writable_bytes: usize,
    /// Rows retained in immutable generations.
    pub immutable_rows: usize,
    /// Estimated bytes retained in immutable generations.
    pub immutable_bytes: usize,
    /// Total immutable generations.
    pub immutable_generations: usize,
    /// Immutable generations still awaiting post-commit completion.
    pub pending_generations: usize,
    /// Writable seal-key buckets currently present.
    pub writable_buckets: usize,
    /// Seal-key buckets with immutable generations currently present.
    pub immutable_buckets: usize,
    /// Earliest accepted usage instant among metered writable or immutable
    /// memtable generations, or `None` when none carry metered usage.
    pub oldest_unemitted_usage_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Memory owned by one exact seal-key bucket, used by test-tier inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BucketMemorySnapshot {
    /// Exact tenant/table/day identity of the bucket.
    pub seal_key: SealKey,
    /// Rows currently retained for this seal-key.
    pub row_count: usize,
    /// Bytes in the writable bucket.
    pub writable_bytes: usize,
    /// Bytes in immutable generations for the bucket.
    pub immutable_bytes: usize,
}

/// Scanner-only pressure metadata for one writable seal-key bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PressureCandidate {
    /// Exact tenant/table/day identity of the bucket.
    pub seal_key: SealKey,
    /// Arrow bytes eligible for a pressure rotation.
    pub writable_bytes: usize,
    /// Stable age tie-breaker.
    pub first_insert_at: Instant,
    /// Oldest WAL LSN currently retained by the bucket.
    pub oldest_wal_lsn: Option<crate::scribe::wal::WalLsn>,
}

/// Resolves one retained batch ID only when stable logical slice facts match.
///
/// # Errors
///
/// Returns [`ScribeError::BatchConflict`] when a caller reuses a retained
/// batch ID for a different schema/data, length, slice ordinal, or complete
/// slice count.
fn retained_identity_rows(
    meta: &ScribeAppendMeta,
    identity: crate::scribe::wal::ScribeAppendPayloadIdentity,
) -> Result<Option<u64>, ScribeError> {
    if meta.schema_fingerprint != identity.schema_fingerprint
        || meta.data_digest != identity.data_digest
        || meta.data_len != identity.data_len
        || meta.slice_index != identity.slice_index
        || meta.slice_count != identity.slice_count
    {
        return Err(ScribeError::BatchConflict);
    }
    Ok(Some(u64::try_from(meta.rows_accepted).unwrap_or(u64::MAX)))
}

impl Memtable {
    /// Construct a new empty memtable with the default active-bucket rotation threshold.
    ///
    /// Retirement is immediate: a [`ImmutableState::Durable`] generation is
    /// eligible at the first lifecycle sweep after its SQL commit.
    #[must_use]
    pub fn new() -> Self {
        Self::new_with_rotation(MEMTABLE_ROTATION_BYTES)
    }

    /// Construct a memtable with an explicit rotation threshold and the fallback
    /// [`ACTIVE_GENERATION_MAX_AGE`].
    ///
    /// The grace-period parameter that previously existed here has been removed.
    /// Committed generations are immediately retirement-eligible; there is no
    /// configurable delay. Production wiring uses [`Memtable::new_with_config`]
    /// to supply the runtime [`crate::scribe::ScribePressureConfig::seal_max_age`];
    /// this constructor retains the constant fallback for bare-`Memtable` tests.
    ///
    /// # Errors
    ///
    /// This constructor is infallible; it always returns a fresh, empty memtable.
    #[must_use]
    pub fn new_with_rotation(rotation_bytes: usize) -> Self {
        Self::new_with_config(rotation_bytes, ACTIVE_GENERATION_MAX_AGE)
    }

    /// Binds this memtable to its pod's hot-source authority registry.
    ///
    /// Production wiring calls this immediately after construction, before the
    /// memtable accepts a row, so every generation it ever freezes is tracked
    /// from its first moment as memtable-authoritative.
    #[must_use]
    pub(crate) fn with_hot_sources(
        mut self,
        shard_id: usize,
        hot_sources: Arc<crate::scribe::hot_source::ScribeHotSourceRegistry>,
    ) -> Self {
        self.shard_id = shard_id;
        self.hot_sources = Some(hot_sources);
        self
    }

    /// Returns this memtable's registry identity for one of its generations.
    ///
    /// The shard lane is part of the identity because every lane numbers its
    /// own generations from one: without it, two lanes serving the same seal
    /// key would claim the same registry entry.
    fn ordinal(&self, seal_id: u64) -> crate::scribe::hot_source::GenerationOrdinal {
        crate::scribe::hot_source::GenerationOrdinal::new(
            u16::try_from(self.shard_id).unwrap_or(u16::MAX),
            seal_id,
        )
    }

    /// Allocates the next generation number this lane may freeze under `key`.
    ///
    /// The counter is pod-local and starts at one, so on its own it would
    /// re-issue ordinals that startup recovery restored for members an earlier
    /// process froze. Every allocation therefore takes the counter forward past
    /// whatever the authority registry already owns for this lane and key,
    /// which keeps generations unique and in age order across a restart.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the authority registry is
    /// poisoned, because an unreadable registry cannot prove the ordinal is
    /// free.
    fn allocate_seal_id(&self, key: &SealKey) -> Result<u64, ScribeError> {
        let candidate = self.next_seal_id.fetch_add(1, Ordering::Relaxed);
        let Some(hot_sources) = &self.hot_sources else {
            return Ok(candidate);
        };
        let highest = hot_sources
            .highest_generation(key, u16::try_from(self.shard_id).unwrap_or(u16::MAX))
            .map_err(|error| ScribeError::Internal {
                detail: format!("read the highest registered generation for {key}: {error}"),
            })?;
        if candidate > highest {
            return Ok(candidate);
        }
        self.next_seal_id.fetch_max(highest + 1, Ordering::Relaxed);
        let reserved = self.next_seal_id.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(
            operation = "scribe_generation_reserved",
            shard = self.shard_id,
            seal_key = %key,
            restored_high_water = highest,
            allocated = reserved,
            "lane resumed generation numbering above the authorities recovery restored"
        );
        Ok(reserved)
    }

    /// Registers one newly frozen generation as memtable-authoritative.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the registry refuses the
    /// registration, which means the generation identity was reused — a
    /// reader following the older registration would look for rows in a
    /// generation that no longer holds them.
    fn register_hot_source(&self, key: &SealKey, seal_id: u64) -> Result<(), ScribeError> {
        let Some(hot_sources) = &self.hot_sources else {
            return Ok(());
        };
        hot_sources
            .register_memtable(key, self.ordinal(seal_id))
            .map_err(|error| ScribeError::Internal {
                detail: format!("register generation {seal_id} as memtable-authoritative: {error}"),
            })
    }

    /// Construct a memtable with an explicit rotation threshold and max age.
    ///
    /// This is the constructor production wiring uses: the shard runtime threads
    /// `rotation_bytes` (the active-bucket target) and the configured
    /// `seal_max_age` (D83 default 600 s) so the size and age seal predicates read
    /// runtime values rather than module constants.
    ///
    /// # Errors
    ///
    /// This constructor is infallible; it always returns a fresh, empty memtable.
    #[must_use]
    pub fn new_with_config(rotation_bytes: usize, seal_max_age: Duration) -> Self {
        Self {
            writable: Arc::new(RwLock::new(HashMap::new())),
            immutable: Arc::new(RwLock::new(HashMap::new())),
            next_seal_id: Arc::new(AtomicU64::new(1)),
            rotation_bytes,
            seal_max_age,
            shard_id: 0,
            hot_sources: None,
        }
    }

    /// Insert an append (metadata, Arrow batch) into the memtable.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] if the bucket lock is poisoned or if
    /// Arrow batch merging fails.
    pub fn insert(
        &self,
        seal_key: &SealKey,
        meta: ScribeAppendMeta,
        batch: RecordBatch,
    ) -> Result<(), ScribeError> {
        self.insert_with_layout(seal_key, meta, batch, None)
    }

    /// Inserts an append whose rows are already in `layout`, or canonical when `None`.
    ///
    /// A new generation pins `layout` for its whole life and keeps the
    /// layout's logical schema as its table schema, while its batches hold the
    /// physical rows. Every later append to that generation must carry the
    /// same layout; the shard chose it from [`Self::generation_layout`] before
    /// converting, so a difference is an ownership bug and is refused.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] if the bucket lock is poisoned or the
    /// append's layout is not the generation's pinned layout.
    pub(crate) fn insert_with_layout(
        &self,
        seal_key: &SealKey,
        meta: ScribeAppendMeta,
        batch: RecordBatch,
        layout: Option<Arc<crate::scribe::layout_cache::LearnedLayout>>,
    ) -> Result<(), ScribeError> {
        self.insert_with_layout_and_usage(seal_key, meta, batch, layout, None, 0)
    }

    /// Inserts `batch` with its pinned Variant `layout`, optional
    /// preparation-computed canonical `usage` summary, and append-time
    /// O(columns) `estimated_ingress_bytes` captured before any Variant
    /// shredding.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] if the bucket lock is poisoned or the
    /// append's layout is not the generation's pinned layout.
    pub(crate) fn insert_with_layout_and_usage(
        &self,
        seal_key: &SealKey,
        meta: ScribeAppendMeta,
        batch: RecordBatch,
        layout: Option<Arc<crate::scribe::layout_cache::LearnedLayout>>,
        usage: Option<crate::usage::UsageSummary>,
        estimated_ingress_bytes: u64,
    ) -> Result<(), ScribeError> {
        let mut buckets = self.writable.write().map_err(|e| ScribeError::Internal {
            detail: format!("memtable bucket lock poisoned: {e}"),
        })?;

        let bucket = buckets.entry(seal_key.clone()).or_insert_with(|| {
            let schema = layout
                .as_ref()
                .map_or_else(|| batch.schema(), |layout| Arc::clone(layout.logical()));
            MemtableBucket::new(seal_key.clone(), schema).with_layout(layout.clone())
        });
        let same_layout = match (&bucket.layout, &layout) {
            (None, None) => true,
            (Some(pinned), Some(layout)) => Arc::ptr_eq(pinned, layout),
            _ => false,
        };
        if !same_layout {
            return Err(ScribeError::Internal {
                detail: format!("append to {seal_key} is not in its generation's pinned layout"),
            });
        }

        bucket
            .estimated_ingress_by_batch
            .push(estimated_ingress_bytes);
        bucket.append_with_usage(meta, batch, usage);
        Ok(())
    }

    /// Returns the Variant layout rows of `seal_key` must take; `None` is canonical.
    ///
    /// An open generation keeps the layout it pinned. With none open, the
    /// generation the rows will open takes `fresh()`, which is called with
    /// the bucket lock released.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] if the bucket lock is poisoned.
    pub(crate) fn generation_layout(
        &self,
        seal_key: &SealKey,
        fresh: impl FnOnce() -> Option<Arc<crate::scribe::layout_cache::LearnedLayout>>,
    ) -> Result<Option<Arc<crate::scribe::layout_cache::LearnedLayout>>, ScribeError> {
        let pinned = self
            .writable
            .read()
            .map_err(|e| ScribeError::Internal {
                detail: format!("memtable bucket lock poisoned: {e}"),
            })?
            .get(seal_key)
            .map(|bucket| bucket.layout.clone());
        Ok(pinned.unwrap_or_else(fresh))
    }

    /// Reports, per writable bucket of `tenant`'s `table`, whether it pinned a learned layout.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] if the bucket lock is poisoned.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn writable_layouts_for_test(
        &self,
        tenant: DataTenantId,
        table: &crate::catalog::TableRef,
    ) -> Result<Vec<bool>, ScribeError> {
        let buckets = self.writable.read().map_err(|e| ScribeError::Internal {
            detail: format!("memtable bucket lock poisoned: {e}"),
        })?;
        Ok(buckets
            .iter()
            .filter(|(key, _)| key.tenant == tenant && &key.table == table)
            .map(|(_, bucket)| bucket.layout.is_some())
            .collect())
    }

    /// Return the row count for a batch that is still retained in the active
    /// or immutable grace state for this exact seal key.
    ///
    /// The lookup is the runtime idempotency index. It is intentionally
    /// derived from the bounded buckets instead of maintaining a process-wide
    /// append-ID set whose memory would grow with the lifetime of a shard.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::BatchConflict`] when the retained batch holds
    /// this ID with a different payload identity, and [`ScribeError::Internal`]
    /// when a memtable lock is poisoned.
    pub(crate) fn retained_batch_rows(
        &self,
        seal_key: &SealKey,
        identity: crate::scribe::wal::ScribeAppendPayloadIdentity,
    ) -> Result<Option<u64>, ScribeError> {
        let writable = self
            .writable
            .read()
            .map_err(|error| ScribeError::Internal {
                detail: format!("memtable writable lock poisoned: {error}"),
            })?;
        if let Some(bucket) = writable.get(seal_key)
            && let Some(meta) = bucket
                .metas
                .iter()
                .find(|meta| {
                    meta.batch_id == identity.batch_id && meta.slice_index == identity.slice_index
                })
                .or_else(|| {
                    bucket
                        .metas
                        .iter()
                        .find(|meta| meta.batch_id == identity.batch_id)
                })
        {
            return retained_identity_rows(meta, identity);
        }
        drop(writable);

        let immutable = self
            .immutable
            .read()
            .map_err(|error| ScribeError::Internal {
                detail: format!("memtable immutable lock poisoned: {error}"),
            })?;
        if let Some(meta) = immutable.get(seal_key).and_then(|entries| {
            entries.iter().find_map(|entry| {
                entry
                    .frozen
                    .metas
                    .iter()
                    .find(|meta| {
                        meta.batch_id == identity.batch_id
                            && meta.slice_index == identity.slice_index
                    })
                    .or_else(|| {
                        entry
                            .frozen
                            .metas
                            .iter()
                            .find(|meta| meta.batch_id == identity.batch_id)
                    })
            })
        }) {
            return retained_identity_rows(meta, identity);
        }
        Ok(None)
    }

    /// Restore one unretired WAL range as a pending immutable generation.
    ///
    /// Replay is intentionally conservative: every data payload must decode
    /// as Arrow IPC and line up one-for-one with its WAL metadata. The restored
    /// generation remains pending until the caller reconciles the exact
    /// `vala.file_list` commit key.
    pub fn restore_replayed(
        &self,
        replayed: &crate::scribe::replay::ReplayedSealKey,
    ) -> Result<FrozenMemtable, ScribeError> {
        let mut frozen = Self::decode_replayed(replayed)?;
        frozen.seal_id = self.allocate_seal_id(&frozen.seal_key)?;
        self.insert_replayed_frozen(frozen)
    }

    /// Decode one replayed WAL state without mutating owner state.
    pub(crate) fn decode_replayed(
        replayed: &crate::scribe::replay::ReplayedSealKey,
    ) -> Result<FrozenMemtable, ScribeError> {
        if replayed.data_records.len() != replayed.append_metas.len() {
            return Err(ScribeError::Internal {
                detail: format!(
                    "replayed data/meta count mismatch: {} data records, {} metadata records",
                    replayed.data_records.len(),
                    replayed.append_metas.len()
                ),
            });
        }

        let mut batches = Vec::with_capacity(replayed.data_records.len());
        let mut statistics = Vec::with_capacity(replayed.data_records.len());
        let mut metas = Vec::with_capacity(replayed.append_metas.len());
        for (payload, replayed_meta) in replayed.data_records.iter().zip(&replayed.append_metas) {
            let reader = arrow::ipc::reader::StreamReader::try_new(Cursor::new(payload), None)
                .map_err(|error| ScribeError::Internal {
                    detail: format!("replayed Arrow IPC reader init failed: {error}"),
                })?;
            let decoded: Vec<RecordBatch> =
                reader
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| ScribeError::Internal {
                        detail: format!("replayed Arrow IPC decode failed: {error}"),
                    })?;
            let schema =
                decoded
                    .first()
                    .map(RecordBatch::schema)
                    .ok_or_else(|| ScribeError::Internal {
                        detail: "replayed Arrow IPC payload contained no batches".to_owned(),
                    })?;
            let batch = arrow::compute::concat_batches(&schema, &decoded).map_err(|error| {
                ScribeError::Internal {
                    detail: format!("replayed Arrow batch merge failed: {error}"),
                }
            })?;
            let rows_accepted = batch.num_rows();
            let (data_digest, data_len) = if crate::scribe::preprocess::is_content_derived(
                Uuid::from_bytes(replayed_meta.batch_id),
            ) {
                (ContentDigest::default(), 0)
            } else {
                crate::tables::identity::logical_data_identity(&batch)?
            };
            statistics.push(batch_statistics(&batch));
            batches.push(batch);
            metas.push(ScribeAppendMeta {
                batch_id: replayed_meta.batch_id,
                schema_fingerprint: replayed_meta.schema_fingerprint,
                data_digest,
                data_len,
                payload_digest: replayed_meta.payload_digest,
                payload_len: replayed_meta.payload_len,
                slice_index: replayed_meta.append_slice_id.slice_index,
                slice_count: replayed_meta.slice_count,
                rows_accepted,
                wal_lsn_min: replayed_meta.wal_lsn,
                wal_lsn_max: replayed_meta.wal_lsn,
                seal_key: replayed.seal_key.canonical_key(),
            });
        }

        let schema =
            batches
                .first()
                .map(RecordBatch::schema)
                .ok_or_else(|| ScribeError::Internal {
                    detail: "replayed seal range contained no data".to_owned(),
                })?;
        let arrow_bytes = batches
            .iter()
            .map(crate::scribe::memory::retained_arrow_bytes)
            .sum();
        let oldest_usage_at_micros = min_usage_ingested_at_micros(&replayed.seal_key, &batches);
        Ok(FrozenMemtable {
            seal_id: 0,
            // Both identities are stamped by the memtable that adopts this
            // decoded generation, in `insert_replayed_frozen`.
            shard_id: 0,
            seal_key: replayed.seal_key.clone(),
            schema,
            batches: batches.into(),
            statistics: statistics.into(),
            metas,
            opened_at: Instant::now(),
            closed_at: Instant::now(),
            arrow_bytes,
            charge: Arc::default(),
            usage: None,
            oldest_usage_at_micros,
        })
    }

    /// Insert a decoded replay generation into this owner-local memtable.
    pub(crate) fn insert_replayed_frozen(
        &self,
        mut frozen: FrozenMemtable,
    ) -> Result<FrozenMemtable, ScribeError> {
        if frozen.seal_id == 0 {
            frozen.seal_id = self.allocate_seal_id(&frozen.seal_key)?;
        }
        frozen.shard_id = self.shard_id;
        let mut immutable = self.immutable.write().map_err(|e| ScribeError::Internal {
            detail: format!("memtable immutable lock poisoned: {e}"),
        })?;
        immutable
            .entry(frozen.seal_key.clone())
            .or_default()
            .push(ImmutableEntry::pending(frozen.clone()));
        drop(immutable);
        self.register_hot_source(&frozen.seal_key, frozen.seal_id)?;
        Ok(frozen)
    }

    /// Check seal predicate for a specific seal-key.
    ///
    /// Returns `true` if the seal-key should be frozen.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] if the bucket lock is poisoned.
    pub fn should_seal(&self, seal_key: &SealKey) -> Result<bool, ScribeError> {
        Ok(self.should_seal_reason(seal_key)?.is_some())
    }

    /// Returns the size/age trigger that would seal this key, if any.
    ///
    /// This is the reason-carrying form of [`Self::should_seal`]: it applies the
    /// same size-then-age precedence as `MemtableBucket::should_seal_at` and
    /// returns the [`SealTriggerReason`] that fired so the caller (the shard
    /// rotation sweep) can split keys by trigger and label the
    /// `bifrost_scribe_seal_total{trigger}` counter (D84). Only `Size` and `Age`
    /// are ever returned here; `Pressure` originates from the coordinated
    /// ingress-pressure path, not this per-key rotation check.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] if the bucket lock is poisoned.
    pub fn should_seal_reason(
        &self,
        seal_key: &SealKey,
    ) -> Result<Option<SealTriggerReason>, ScribeError> {
        let buckets = self.writable.read().map_err(|e| ScribeError::Internal {
            detail: format!("memtable bucket lock poisoned: {e}"),
        })?;

        if let Some(bucket) = buckets.get(seal_key) {
            Ok(bucket.should_seal_at(Instant::now(), self.rotation_bytes, self.seal_max_age))
        } else {
            Ok(None)
        }
    }

    /// Reports whether an append would push a non-empty writable bucket past rotation.
    ///
    /// Empty and absent buckets return `false`, allowing one oversized append
    /// to land before the existing post-insert rotation seals it.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] if the writable-bucket lock is poisoned.
    pub fn would_cross_rotation(
        &self,
        seal_key: &SealKey,
        incoming: &RecordBatch,
    ) -> Result<bool, ScribeError> {
        let buckets = self
            .writable
            .read()
            .map_err(|error| ScribeError::Internal {
                detail: format!("memtable bucket lock poisoned: {error}"),
            })?;
        Ok(buckets.get(seal_key).is_some_and(|bucket| {
            bucket.bytes_accumulated > 0
                && bucket
                    .bytes_accumulated
                    .saturating_add(estimate_batch_bytes(incoming))
                    > self.rotation_bytes
        }))
    }

    /// Freeze a seal-key and return the immutable snapshot.
    ///
    /// Detaches the bucket's state into a pending immutable generation.
    ///
    /// A pending generation remains readable and is returned again when a
    /// caller retries the same seal before completing its transaction. This
    /// keeps encode/PUT/SQL failures retryable without losing the WAL-backed
    /// in-memory snapshot.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] if the bucket lock is poisoned or if
    /// the seal-key does not exist.
    pub fn freeze(&self, seal_key: &SealKey) -> Result<FrozenMemtable, ScribeError> {
        let mut buckets = self.writable.write().map_err(|e| ScribeError::Internal {
            detail: format!("memtable bucket lock poisoned: {e}"),
        })?;

        let Some(bucket) = buckets.remove(seal_key) else {
            drop(buckets);
            let immutable = self.immutable.read().map_err(|e| ScribeError::Internal {
                detail: format!("memtable immutable lock poisoned: {e}"),
            })?;
            return immutable
                .get(seal_key)
                .and_then(|entries| entries.iter().find(|entry| entry.is_pending()))
                .map(|entry| entry.frozen.clone())
                .ok_or_else(|| ScribeError::Internal {
                    detail: format!("seal-key not found: {seal_key}"),
                });
        };

        let seal_id = self.allocate_seal_id(seal_key)?;
        let frozen = bucket.freeze(seal_id, self.shard_id);

        let mut immutable = self.immutable.write().map_err(|e| ScribeError::Internal {
            detail: format!("memtable immutable lock poisoned: {e}"),
        })?;
        immutable
            .entry(seal_key.clone())
            .or_default()
            .push(ImmutableEntry::pending(frozen.clone()));
        drop(immutable);
        self.register_hot_source(seal_key, frozen.seal_id)?;
        Ok(frozen)
    }

    /// Get the current row count for a seal-key.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] if the bucket lock is poisoned.
    pub fn row_count(&self, seal_key: &SealKey) -> Result<usize, ScribeError> {
        let buckets = self.writable.read().map_err(|e| ScribeError::Internal {
            detail: format!("memtable bucket lock poisoned: {e}"),
        })?;

        Ok(buckets.get(seal_key).map_or(0, |b| b.row_count))
    }

    /// Returns exact writable Arrow ownership for one seal-key before freeze.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the writable-bucket lock is poisoned.
    pub(crate) fn writable_bytes(&self, seal_key: &SealKey) -> Result<usize, ScribeError> {
        let buckets = self
            .writable
            .read()
            .map_err(|error| ScribeError::Internal {
                detail: format!("memtable bucket lock poisoned: {error}"),
            })?;
        Ok(buckets
            .get(seal_key)
            .map_or(0, |bucket| bucket.bytes_accumulated))
    }

    /// Report whether a stranded pending frozen generation exists for a key.
    ///
    /// The shard seal-retry path uses this to tell a genuinely stranded
    /// state-A generation — one [`Self::freeze`] produced but a downstream
    /// persistence-prep step failed to queue — apart from a stale retry mark
    /// whose generation was already completed and discarded. Returning `false`
    /// lets the caller drop the stale mark as a safe no-op instead of calling
    /// [`Self::freeze`], which would fail with "seal-key not found" when no
    /// writable bucket and no pending entry remain. Only entries still in the
    /// pending state are counted; committing or aborting a generation clears
    /// its pending flag, so a completed seal reports `false`.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] if the immutable-entry lock is
    /// poisoned.
    pub(crate) fn has_pending_frozen(&self, seal_key: &SealKey) -> Result<bool, ScribeError> {
        let immutable = self.immutable.read().map_err(|e| ScribeError::Internal {
            detail: format!("memtable immutable lock poisoned: {e}"),
        })?;
        Ok(immutable
            .get(seal_key)
            .is_some_and(|entries| entries.iter().any(ImmutableEntry::is_pending)))
    }

    /// Snapshot all active seal-keys held by this shard's memtable.
    ///
    /// After a shard-count change, replay can leave a shard holding buckets
    /// its key no longer routes to, so this method returns every bucket the
    /// shard actually holds rather than filtering by a recomputed routing key.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] if the bucket lock is poisoned.
    pub(crate) fn active_seal_keys_for_shard(
        &self,
        _shard: usize,
    ) -> Result<Vec<SealKey>, ScribeError> {
        let buckets = self.writable.read().map_err(|e| ScribeError::Internal {
            detail: format!("memtable bucket lock poisoned: {e}"),
        })?;
        Ok(buckets.keys().cloned().collect())
    }

    /// Snapshot age-expired buckets held by this shard's memtable.
    ///
    /// After a shard-count change, replay can leave a shard holding buckets
    /// its key no longer routes to. This method returns all age-expired
    /// buckets the shard actually holds rather than filtering by a recomputed routing key.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] if the writable bucket lock is poisoned.
    pub(crate) fn expired_seal_keys_for_shard(
        &self,
        _shard: usize,
        now: Instant,
    ) -> Result<Vec<SealKey>, ScribeError> {
        let buckets = self
            .writable
            .read()
            .map_err(|error| ScribeError::Internal {
                detail: format!("memtable writable lock poisoned: {error}"),
            })?;
        Ok(buckets
            .iter()
            .filter(|(_, bucket)| bucket.is_age_expired(now, self.seal_max_age))
            .map(|(seal_key, _)| seal_key.clone())
            .collect())
    }

    /// Scan writable pressure metadata without mutating any bucket state.
    pub(crate) fn pressure_candidates(&self) -> Result<Vec<PressureCandidate>, ScribeError> {
        let buckets = self
            .writable
            .read()
            .map_err(|error| ScribeError::Internal {
                detail: format!("memtable writable lock poisoned: {error}"),
            })?;
        Ok(buckets
            .iter()
            .filter(|(_, bucket)| bucket.bytes_accumulated > 0)
            .map(|(seal_key, bucket)| PressureCandidate {
                seal_key: seal_key.clone(),
                writable_bytes: bucket.bytes_accumulated,
                first_insert_at: bucket.first_insert_at,
                oldest_wal_lsn: bucket.metas.iter().map(|meta| meta.wal_lsn_min).min(),
            })
            .collect())
    }

    /// Select the globally deterministic largest writable victims.
    pub(crate) fn select_pressure_victims(
        mut candidates: Vec<PressureCandidate>,
        bytes_to_release: usize,
    ) -> Vec<SealKey> {
        if bytes_to_release == 0 {
            return Vec::new();
        }
        candidates.sort_by(|left, right| {
            right
                .writable_bytes
                .cmp(&left.writable_bytes)
                .then_with(|| left.first_insert_at.cmp(&right.first_insert_at))
                .then_with(|| left.seal_key.to_string().cmp(&right.seal_key.to_string()))
        });
        let mut selected = Vec::new();
        let mut selected_bytes = 0_usize;
        for candidate in candidates {
            selected_bytes = selected_bytes.saturating_add(candidate.writable_bytes);
            selected.push(candidate.seal_key);
            if selected_bytes >= bytes_to_release {
                break;
            }
        }
        selected
    }

    /// Captures one atomic active-plus-immutable live-read cut for one exact
    /// partition range.
    ///
    /// Both maps stay locked while the cut is selected, so the answer is one
    /// consistent moment rather than two, and live reads may call this from any
    /// task without the owning shard. Tenant, table, and time partition are
    /// compared under the locks and only the requested columns are projected,
    /// so a cut never exposes an unrelated bucket or an unrequested column.
    ///
    /// Publication is not decided here and is not inferred from WAL positions.
    /// A generation already marked [`ImmutableState::Durable`] is skipped and
    /// every other immutable batch is tagged with its generation. A member's
    /// runs become readable before the shard marks its generation durable, so
    /// the live reader resolves staged runs after this cut and skips the
    /// generations it tagged. WAL records are numbered from one node-global
    /// counter while generations are sealed per tenant, table, partition, and
    /// shard, so a published member's bounds routinely enclose positions a live
    /// generation owns; treating that containment as ownership would drop
    /// acknowledged rows no object ever carried.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the requested range is inverted,
    /// or when locks, column selection, or Arrow projection fail.
    #[cfg(test)]
    pub(crate) fn readable_batches_for_range(
        &self,
        tenant: DataTenantId,
        table: &crate::catalog::TableRef,
        start_partition: crate::catalog::layout::TimePartition,
        end_partition: crate::catalog::layout::TimePartition,
        required: &[FieldRef],
    ) -> Result<Vec<ReadableBatch>, ScribeError> {
        if start_partition > end_partition {
            return Err(ScribeError::Internal {
                detail: "live-tail start partition is after end partition".to_owned(),
            });
        }
        self.collect_readable_batches(
            tenant,
            table,
            Some(&(start_partition..=end_partition)),
            required,
        )
    }

    /// Collects readable batches, optionally restricted to one partition range.
    ///
    /// `partitions` is `None` for a whole-table scan; production tail reads
    /// always supply an exact inclusive range. Keeping the option here means a
    /// whole-table scan does not need a synthetic minimum/maximum partition,
    /// which would be wrong anyway because partition ordering is keyed on
    /// granularity before start.
    ///
    /// The locks are held only while each selected bucket and generation is
    /// captured as reference-counted batches and bounds; column selection and
    /// projection run after both are released, so concurrent reads share the
    /// read locks briefly and an insert never waits behind a projection.
    ///
    /// # Errors
    ///
    /// Returns an internal error when locks, column selection, or Arrow
    /// projection fail.
    #[cfg(test)]
    fn collect_readable_batches(
        &self,
        tenant: DataTenantId,
        table: &crate::catalog::TableRef,
        partitions: Option<&std::ops::RangeInclusive<crate::catalog::layout::TimePartition>>,
        required: &[FieldRef],
    ) -> Result<Vec<ReadableBatch>, ScribeError> {
        let mut batches = Vec::new();
        let unbounded: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
            Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
        let query = Arc::new(
            datafusion::execution::memory_pool::MemoryConsumer::new("test read")
                .register(&unbounded),
        );
        let mut retained = Vec::new();
        for source in self.readable_sources(tenant, table, partitions)? {
            source.prepare(required, None, None, &query, &mut retained)?;
        }
        for batch in retained {
            batches.extend(batch.readable()?);
        }
        Ok(batches)
    }

    /// Captures every bucket and generation a live read serves for one tenant
    /// table, optionally restricted to one partition range.
    ///
    /// This is the one live-selection rule: every writable bucket, and every
    /// immutable generation not yet [`ImmutableState::Durable`]. Both maps
    /// stay locked only while the selected sources are captured by reference.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] if either memtable lock is poisoned.
    #[cfg(test)]
    fn readable_sources(
        &self,
        tenant: DataTenantId,
        table: &crate::catalog::TableRef,
        partitions: Option<&std::ops::RangeInclusive<crate::catalog::layout::TimePartition>>,
    ) -> Result<Vec<ReadableSource>, ScribeError> {
        let guards = self.read_guards()?;
        let mut sources = Vec::new();
        self.select_sources(&guards, tenant, table, partitions, &mut sources);
        drop(guards);
        Ok(sources)
    }

    /// Read-locks both maps, writable first, the order freeze locks them in.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] if either memtable lock is poisoned.
    fn read_guards(&self) -> Result<MemtableReadGuards<'_>, ScribeError> {
        let writable = self.writable.read().map_err(|e| ScribeError::Internal {
            detail: format!("memtable bucket lock poisoned: {e}"),
        })?;
        let immutable = self.immutable.read().map_err(|e| ScribeError::Internal {
            detail: format!("memtable immutable lock poisoned: {e}"),
        })?;
        Ok((writable, immutable))
    }

    /// Appends the live-selection rule's sources under `guards` to `sources`.
    ///
    /// Every writable bucket and every immutable generation not yet
    /// [`ImmutableState::Durable`] is captured by reference.
    fn select_sources(
        &self,
        (writable, immutable): &MemtableReadGuards<'_>,
        tenant: DataTenantId,
        table: &crate::catalog::TableRef,
        partitions: Option<&std::ops::RangeInclusive<crate::catalog::layout::TimePartition>>,
        sources: &mut Vec<ReadableSource>,
    ) {
        let selects = |seal_key: &SealKey| {
            seal_key.tenant == tenant
                && seal_key.table == *table
                && partitions.is_none_or(|range| range.contains(&seal_key.partition.time()))
        };
        for (seal_key, bucket) in writable.iter() {
            if selects(seal_key) {
                sources.push(bucket.readable_source());
            }
        }
        for (seal_key, entries) in immutable.iter() {
            if selects(seal_key) {
                for entry in entries {
                    // A durable generation's rows are already served by the
                    // staged member the registry advanced it onto, and the
                    // staging owner registers that authority before it marks
                    // the generation durable here. Reading the retained Arrow
                    // copy as well would return every one of those rows twice
                    // until the retirement sweep happens to drop it.
                    if matches!(entry.state, ImmutableState::Durable { .. }) {
                        continue;
                    }
                    sources.push(entry.readable_source(self.ordinal(entry.seal_id)));
                }
            }
        }
    }

    /// Return all readable batches for a table, preserving the old unit-test
    /// convenience while applying the full table scope and schema.
    #[cfg(test)]
    pub fn readable_batches(
        &self,
        tenant: DataTenantId,
        table: &crate::catalog::TableRef,
    ) -> Result<Vec<ReadableBatch>, ScribeError> {
        self.collect_readable_batches(tenant, table, None, &[])
    }

    /// Mark a prepared generation durable after its staged member is published.
    ///
    /// This is the boundary Scribe normally retires against: the member's runs
    /// are fsynced, checksum-validated, and named by a record that makes them a
    /// query source, so the rows survive without the WAL long before the claim
    /// that publishes them is due. Repeating the operation is idempotent, and a
    /// generation that is already durable keeps its first evidence.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the immutable-generation lock is
    /// poisoned or no generation carries `seal_id`, which would mean a shard
    /// retired a generation the staged boundary never covered.
    pub fn complete_staged(
        &self,
        seal_id: u64,
        member: crate::scribe::assembly::StagedMemberId,
    ) -> Result<(), ScribeError> {
        self.complete_durable(seal_id, DurableEvidence::Staged(member))
    }

    /// Mark a prepared generation durable with `evidence` of what holds its
    /// rows; see [`Self::complete_staged`].
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the immutable-generation lock is
    /// poisoned or no generation carries `seal_id`.
    pub fn complete_durable(
        &self,
        seal_id: u64,
        evidence: DurableEvidence,
    ) -> Result<(), ScribeError> {
        let mut immutable = self.immutable.write().map_err(|e| ScribeError::Internal {
            detail: format!("memtable immutable lock poisoned: {e}"),
        })?;
        for entries in immutable.values_mut() {
            if let Some(entry) = entries.iter_mut().find(|entry| entry.seal_id() == seal_id) {
                entry.record_durable(evidence);
                return Ok(());
            }
        }
        Err(ScribeError::Internal {
            detail: format!("staged token references unknown seal generation {seal_id}"),
        })
    }

    /// Retire all committed immutable generations at the current sweep.
    ///
    /// A generation is retirement-eligible the moment its state is
    /// [`ImmutableState::Durable`], which is reached once its rows are a staged
    /// member on the staging volume, so retired data is always readable from
    /// that member or, after publication, from published Parquet. The
    /// returned WAL ranges are the
    /// only ranges eligible for WAL retirement on this sweep.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the immutable-generation lock is
    /// poisoned.
    pub fn sweep_once(&self) -> Result<Vec<(SealKey, WalRange)>, ScribeError> {
        Ok(self
            .sweep_once_with_sizes()?
            .into_iter()
            .map(|(seal_key, wal_range, _arrow_bytes)| (seal_key, wal_range))
            .collect())
    }

    /// Retire all committed immutable generations and return their exact Arrow sizes.
    ///
    /// This shared primitive keeps ordinary WAL retirement and test-only memory
    /// accounting aligned: both consume exactly the generations removed here.
    /// Eligibility is immediate for any generation in [`ImmutableState::Durable`];
    /// [`ImmutableState::PendingCommit`] generations are never retired.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the immutable-generation lock is poisoned.
    fn sweep_once_with_sizes(&self) -> Result<Vec<(SealKey, WalRange, usize)>, ScribeError> {
        let mut immutable = self.immutable.write().map_err(|e| ScribeError::Internal {
            detail: format!("memtable immutable lock poisoned: {e}"),
        })?;
        let mut retired = Vec::new();
        for (seal_key, entries) in immutable.iter_mut() {
            let mut kept = Vec::with_capacity(entries.len());
            for entry in entries.drain(..) {
                // A committed generation is immediately retirement-eligible:
                // `Committed` is only entered after the fenced file-list
                // transaction commits, so parquet is already readable.
                if matches!(entry.state, ImmutableState::Durable { .. }) {
                    retired.push((
                        seal_key.clone(),
                        entry.wal_range(),
                        entry.frozen.arrow_bytes,
                    ));
                } else {
                    kept.push(entry);
                }
            }
            *entries = kept;
        }
        immutable.retain(|_, entries| !entries.is_empty());
        Ok(retired)
    }

    /// Retire eligible committed generations and return their total Arrow bytes.
    ///
    /// This test-support helper reports only bytes removed from the immutable
    /// map, so callers cannot double-release memory for a still-pending
    /// generation. Eligibility is immediate: any [`ImmutableState::Durable`]
    /// generation is retired on the first call after its commit completes.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the immutable-generation lock is poisoned.
    #[cfg(test)]
    pub(crate) fn sweep_once_for_test(&self) -> Result<usize, ScribeError> {
        Ok(self
            .sweep_once_with_sizes()?
            .into_iter()
            .fold(0_usize, |total, (_, _, arrow_bytes)| {
                total.saturating_add(arrow_bytes)
            }))
    }

    /// Inspect one committed generation without removing its ownership.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] when the immutable map lock is poisoned.
    pub(crate) fn plan_committed_retirement(
        &self,
        seal_id: u64,
    ) -> Result<Option<CommittedRetirement>, ScribeError> {
        let immutable = self
            .immutable
            .read()
            .map_err(|error| ScribeError::Internal {
                detail: format!("memtable immutable lock poisoned: {error}"),
            })?;
        Ok(immutable.values().flatten().find_map(|entry| {
            if entry.seal_id == seal_id && matches!(entry.state, ImmutableState::Durable { .. }) {
                Some(CommittedRetirement {
                    seal_id,
                    arrow_bytes: entry.frozen.arrow_bytes,
                    wal_range: entry.wal_range(),
                })
            } else {
                None
            }
        }))
    }

    /// Commit a previously planned retirement and remove exactly that entry.
    ///
    /// `retained` is the generation's exact root-backed bytes, already detached
    /// from the shard ledger. It moves into the generation's
    /// [`crate::scribe::memory::RetainedArrowCharge`], so the bytes are returned
    /// only when the last live capture or opened read of the generation's
    /// batches drops, or here, outside the lock, when nothing else holds them.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] when the token no longer matches a
    /// committed immutable generation, its charge already holds a retired
    /// lease, or its lock is poisoned. `retained` is dropped, returning its
    /// bytes, on every error.
    pub(crate) fn commit_retirement(
        &self,
        token: CommittedRetirement,
        retained: crate::resources::ScribeMemoryLease,
    ) -> Result<WalRange, ScribeError> {
        let mut immutable = self
            .immutable
            .write()
            .map_err(|error| ScribeError::Internal {
                detail: format!("memtable immutable lock poisoned: {error}"),
            })?;
        for entries in immutable.values_mut() {
            let Some(index) = entries.iter().position(|entry| {
                entry.seal_id == token.seal_id
                    && entry.frozen.arrow_bytes == token.arrow_bytes
                    && matches!(entry.state, ImmutableState::Durable { .. })
            }) else {
                continue;
            };
            let range = entries[index].wal_range();
            if range != token.wal_range {
                return Err(ScribeError::Internal {
                    detail: format!(
                        "retirement token WAL range changed for seal {}",
                        token.seal_id
                    ),
                });
            }
            let retired = entries.remove(index);
            retired.frozen.charge.hold(retained)?;
            immutable.retain(|_, values| !values.is_empty());
            drop(immutable);
            // A staged generation's authority is not released here. Dropping
            // this Arrow copy is not a handover: the staged run is already
            // authoritative for these rows and stays so until the published
            // object replaces it, so the registry entry is released by the
            // publication owner once the member is retired from the volume.
            // A directly published generation has no run; its rows were
            // suppressed here only by its `Published` authority, so that
            // authority leaves with this copy.
            let published = matches!(
                retired.state,
                ImmutableState::Durable {
                    evidence: DurableEvidence::Published,
                    ..
                }
            );
            let (seal_key, seal_id) = (retired.frozen.seal_key.clone(), retired.seal_id);
            drop(retired);
            if published && let Some(hot_sources) = &self.hot_sources {
                hot_sources
                    .release(&seal_key, self.ordinal(seal_id))
                    .map_err(|error| ScribeError::Internal {
                        detail: format!(
                            "release published generation {seal_id} with its Arrow copy: {error}"
                        ),
                    })?;
            }
            return Ok(token.wal_range);
        }
        Err(ScribeError::Internal {
            detail: format!("retirement token no longer matches seal {}", token.seal_id),
        })
    }

    /// Number of immutable generations currently retained.
    pub fn immutable_generation_count(&self) -> Result<usize, ScribeError> {
        let immutable = self.immutable.read().map_err(|e| ScribeError::Internal {
            detail: format!("memtable immutable lock poisoned: {e}"),
        })?;
        Ok(immutable.values().map(Vec::len).sum())
    }

    /// Number of immutable generations still pending post-commit.
    pub fn pending_generation_count(&self) -> Result<usize, ScribeError> {
        let immutable = self.immutable.read().map_err(|e| ScribeError::Internal {
            detail: format!("memtable immutable lock poisoned: {e}"),
        })?;
        Ok(immutable
            .values()
            .flatten()
            .filter(|entry| entry.is_pending())
            .count())
    }

    /// Remove a replay generation when boot-time memory admission rejects it.
    pub(crate) fn discard_pending_generation(&self, seal_id: u64) -> Result<(), ScribeError> {
        let mut immutable = self
            .immutable
            .write()
            .map_err(|error| ScribeError::Internal {
                detail: format!("memtable immutable lock poisoned: {error}"),
            })?;
        let mut discarded = None;
        for entries in immutable.values_mut() {
            if let Some(index) = entries
                .iter()
                .position(|entry| entry.seal_id == seal_id && entry.is_pending())
            {
                discarded = Some(entries[index].frozen.seal_key.clone());
                entries.remove(index);
                break;
            }
        }
        immutable.retain(|_, entries| !entries.is_empty());
        drop(immutable);
        if let Some(key) = discarded
            && let Some(hot_sources) = &self.hot_sources
        {
            hot_sources
                .discard(&key, self.ordinal(seal_id))
                .map_err(|error| ScribeError::Internal {
                    detail: format!("forget abandoned generation {seal_id}: {error}"),
                })?;
        }
        Ok(())
    }

    /// Return aggregate writable and immutable state without exposing buckets.
    pub fn stats(&self) -> Result<MemtableStats, ScribeError> {
        let writable = self.writable.read().map_err(|e| ScribeError::Internal {
            detail: format!("memtable writable lock poisoned: {e}"),
        })?;
        let writable_rows = writable.values().map(|bucket| bucket.row_count).sum();
        let writable_bytes = writable
            .values()
            .map(|bucket| bucket.bytes_accumulated)
            .sum();
        let writable_buckets = writable.len();
        let writable_oldest_usage = writable
            .values()
            .filter_map(|bucket| bucket.oldest_usage_at_micros)
            .min();
        drop(writable);

        let immutable = self.immutable.read().map_err(|e| ScribeError::Internal {
            detail: format!("memtable immutable lock poisoned: {e}"),
        })?;
        let immutable_rows = immutable
            .values()
            .flatten()
            .map(|entry| entry.frozen.row_count())
            .sum();
        let immutable_bytes = immutable
            .values()
            .flatten()
            .map(|entry| entry.frozen.arrow_bytes)
            .sum();
        let immutable_generations = immutable.values().map(Vec::len).sum();
        let pending_generations = immutable
            .values()
            .flatten()
            .filter(|entry| entry.is_pending())
            .count();
        let immutable_oldest_usage = immutable
            .values()
            .flatten()
            .filter_map(|entry| entry.frozen.oldest_usage_at_micros)
            .min();
        let oldest_unemitted_usage_at = match (writable_oldest_usage, immutable_oldest_usage) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
        .and_then(chrono::DateTime::from_timestamp_micros);

        Ok(MemtableStats {
            writable_rows,
            writable_bytes,
            immutable_rows,
            immutable_bytes,
            immutable_generations,
            pending_generations,
            writable_buckets,
            immutable_buckets: immutable.len(),
            oldest_unemitted_usage_at,
        })
    }

    /// Return exact writable and immutable byte ownership by seal-key.
    pub(crate) fn bucket_memory(&self) -> Result<Vec<BucketMemorySnapshot>, ScribeError> {
        let writable = self
            .writable
            .read()
            .map_err(|error| ScribeError::Internal {
                detail: format!("memtable writable lock poisoned: {error}"),
            })?;
        let immutable = self
            .immutable
            .read()
            .map_err(|error| ScribeError::Internal {
                detail: format!("memtable immutable lock poisoned: {error}"),
            })?;
        let mut by_key = HashMap::<SealKey, BucketMemorySnapshot>::new();
        for (seal_key, bucket) in writable.iter() {
            by_key.insert(
                seal_key.clone(),
                BucketMemorySnapshot {
                    seal_key: seal_key.clone(),
                    row_count: bucket.row_count,
                    writable_bytes: bucket.bytes_accumulated,
                    immutable_bytes: 0,
                },
            );
        }
        for (seal_key, entries) in immutable.iter() {
            let entry = by_key
                .entry(seal_key.clone())
                .or_insert_with(|| BucketMemorySnapshot {
                    seal_key: seal_key.clone(),
                    row_count: 0,
                    writable_bytes: 0,
                    immutable_bytes: 0,
                });
            entry.row_count = entry
                .row_count
                .saturating_add(entries.iter().map(|entry| entry.frozen.row_count()).sum());
            entry.immutable_bytes = entries.iter().map(|entry| entry.frozen.arrow_bytes).sum();
        }
        Ok(by_key.into_values().collect())
    }
}

impl Default for Memtable {
    fn default() -> Self {
        Self::new()
    }
}

/// Earliest `wyrd_ingested_at` timestamp (microseconds) across `batches` when
/// `seal_key` belongs to a metered usage table, or `None` for excluded tables.
fn min_usage_ingested_at_micros(seal_key: &SealKey, batches: &[RecordBatch]) -> Option<i64> {
    crate::usage::usage_source(seal_key.tenant, &seal_key.table)?;
    let mut oldest: Option<i64> = None;
    for batch in batches {
        let Some(column) = batch.column_by_name(wyrd_spec::vala::managed_columns::WYRD_INGESTED_AT)
        else {
            continue;
        };
        let Some(timestamps) = column
            .as_any()
            .downcast_ref::<arrow::array::TimestampMicrosecondArray>()
        else {
            continue;
        };
        if let Some(min_ts) = arrow::compute::min(timestamps) {
            oldest = Some(oldest.map_or(min_ts, |current| current.min(min_ts)));
        }
    }
    oldest
}

/// Per-seal-key bucket holding Arrow buffers + metadata.
#[derive(Debug)]
pub(crate) struct MemtableBucket {
    seal_key: SealKey,
    /// Logical table schema of the generation's rows.
    schema: SchemaRef,
    /// Variant layout the generation pinned when it opened; `None` is canonical.
    ///
    /// Every batch is in this layout's physical schema, which may differ from
    /// `schema` only in shredded Variant storage.
    layout: Option<Arc<crate::scribe::layout_cache::LearnedLayout>>,
    /// Sealed runs of [`APPEND_RUN_LEN`] appends each, oldest first, shared
    /// by reference with every live capture.
    runs: Vec<AppendRun>,
    /// The appends after the last sealed run, copied by a live capture.
    tail: AppendTail,
    metas: Vec<ScribeAppendMeta>,
    row_count: usize,
    bytes_accumulated: usize,
    first_insert_at: Instant,
    last_insert_at: Instant,
    /// Accounting owner shared by every holder of this bucket's batches,
    /// carried into its frozen generation.
    charge: Arc<crate::scribe::memory::RetainedArrowCharge>,
    /// Combined canonical usage summary across this bucket's batches when
    /// every batch arrived pre-metered from the preparation CPU lane.
    usage: Option<crate::usage::UsageSummary>,
    /// True while every batch appended to this bucket carried pre-computed usage.
    all_batches_metered: bool,
    /// Earliest accepted usage instant among metered rows in this bucket.
    oldest_usage_at_micros: Option<i64>,
    /// Ordered append-time O(columns) ingress byte estimates per appended batch,
    /// mutated directly while this bucket is exclusively held and sealed once on
    /// freeze without any extra lock.
    estimated_ingress_by_batch: Vec<u64>,
}

impl MemtableBucket {
    fn new(seal_key: SealKey, schema: SchemaRef) -> Self {
        let now = Instant::now();
        Self {
            seal_key,
            schema,
            layout: None,
            runs: Vec::new(),
            tail: AppendTail::default(),
            metas: Vec::new(),
            row_count: 0,
            bytes_accumulated: 0,
            first_insert_at: now,
            last_insert_at: now,
            charge: Arc::default(),
            usage: None,
            all_batches_metered: true,
            oldest_usage_at_micros: None,
            estimated_ingress_by_batch: Vec::new(),
        }
    }

    /// Pins the Variant layout this generation's rows are retained in.
    fn with_layout(
        mut self,
        layout: Option<Arc<crate::scribe::layout_cache::LearnedLayout>>,
    ) -> Self {
        self.layout = layout;
        self
    }

    /// Retains one append batch with its metadata and exact column bounds.
    ///
    /// The bounds are computed here, once per batch, so a live read prunes
    /// the batch without scanning its rows. The tail seals into a shared run
    /// once it holds [`APPEND_RUN_LEN`] appends.
    fn append_with_usage(
        &mut self,
        meta: ScribeAppendMeta,
        batch: RecordBatch,
        usage: Option<crate::usage::UsageSummary>,
    ) {
        if let Some(summary) = usage {
            if let Some(min_accepted) = summary
                .entries
                .iter()
                .map(|entry| entry.accepted_at_micros)
                .min()
            {
                self.oldest_usage_at_micros = Some(
                    self.oldest_usage_at_micros
                        .map_or(min_accepted, |current| current.min(min_accepted)),
                );
            }
            if self.all_batches_metered {
                self.usage = match self.usage.take() {
                    None => Some(summary),
                    Some(existing) => crate::usage::UsageSummary::combine([&existing, &summary])
                        .ok()
                        .or_else(|| {
                            self.all_batches_metered = false;
                            None
                        }),
                };
            }
        } else {
            self.all_batches_metered = false;
            self.usage = None;
            if let Some(min_ts) =
                min_usage_ingested_at_micros(&self.seal_key, std::slice::from_ref(&batch))
            {
                self.oldest_usage_at_micros = Some(
                    self.oldest_usage_at_micros
                        .map_or(min_ts, |current| current.min(min_ts)),
                );
            }
        }
        self.row_count += batch.num_rows();
        self.bytes_accumulated += estimate_batch_bytes(&batch);
        self.tail.statistics.push(batch_statistics(&batch));
        self.tail.batches.push(batch);
        #[cfg(test)]
        self.tail.wal_lsns.push(meta.wal_lsn_max);
        self.metas.push(meta);
        if self.tail.batches.len() == APPEND_RUN_LEN {
            self.runs.push(self.tail.seal());
        }
        self.last_insert_at = Instant::now();
    }

    /// Classify whether this bucket should seal, and why, at `now`.
    ///
    /// Returns [`SealTriggerReason::Size`] when accumulated Arrow bytes have
    /// reached `rotation_bytes`, otherwise [`SealTriggerReason::Age`] when the
    /// active generation has lived at least `seal_max_age`, otherwise `None`.
    /// Size takes precedence so a bucket that is both full and old is labelled
    /// by the primary (size) trigger. The pressure path does not flow through
    /// this predicate; it tags [`SealTriggerReason::Pressure`] directly.
    fn should_seal_at(
        &self,
        now: Instant,
        rotation_bytes: usize,
        seal_max_age: Duration,
    ) -> Option<SealTriggerReason> {
        if self.bytes_accumulated >= rotation_bytes {
            Some(SealTriggerReason::Size)
        } else if self.is_age_expired(now, seal_max_age) {
            Some(SealTriggerReason::Age)
        } else {
            None
        }
    }

    /// Report whether the active generation has reached `seal_max_age` at `now`.
    fn is_age_expired(&self, now: Instant, seal_max_age: Duration) -> bool {
        now.saturating_duration_since(self.first_insert_at) >= seal_max_age
    }

    /// Detaches this bucket as one frozen generation of `shard_id`'s lane.
    ///
    /// The lane is stamped here rather than by the caller because the same
    /// `(shard_id, seal_id)` pair is what the memtable registers in the
    /// hot-source registry. Producing both from one value is what keeps a
    /// published member's ordinal equal to its registered one.
    ///
    /// The generation's batches and bounds are concatenated from the sealed
    /// runs and the tail once here, so the generation is shared by reference
    /// from then on.
    fn freeze(mut self, seal_id: u64, shard_id: usize) -> FrozenMemtable {
        self.runs.push(self.tail.seal());
        let batches = self
            .runs
            .iter()
            .flat_map(|run| run.batches.iter().cloned())
            .collect();
        let statistics = self
            .runs
            .iter()
            .flat_map(|run| run.statistics.iter().cloned())
            .collect();

        let opened_at = self.first_insert_at;
        let closed_at = Instant::now();
        let arrow_bytes = self.bytes_accumulated;
        if !self.estimated_ingress_by_batch.is_empty() {
            self.charge.freeze_estimated_ingress_by_batch(
                self.estimated_ingress_by_batch.into_boxed_slice(),
            );
        }

        FrozenMemtable {
            seal_id,
            shard_id,
            seal_key: self.seal_key,
            schema: self.schema,
            batches,
            statistics,
            metas: self.metas,
            opened_at,
            closed_at,
            arrow_bytes,
            charge: self.charge,
            usage: self.usage,
            oldest_usage_at_micros: self.oldest_usage_at_micros,
        }
    }

    /// Captures this active bucket's batches for projection outside the lock.
    ///
    /// The sealed runs are shared by reference; only the tail's fewer than
    /// [`APPEND_RUN_LEN`] appends are copied.
    fn readable_source(&self) -> ReadableSource {
        let mut runs = Vec::with_capacity(self.runs.len() + 1);
        runs.extend(self.runs.iter().cloned());
        if !self.tail.batches.is_empty() {
            runs.push(self.tail.run());
        }
        ReadableSource::capture(
            &self.schema,
            runs,
            self.seal_key.clone(),
            None,
            &self.charge,
        )
    }
}

/// What makes one immutable generation's rows survive without its WAL.
///
/// Both variants are equally authoritative for retirement; they differ only in
/// who serves the rows. A staged member is Parquet this pod fsynced,
/// checksum-validated, and registered as a query source, and it becomes a
/// published object later when its assembly claim is due.
#[derive(Debug, Clone)]
pub enum DurableEvidence {
    /// Rows are durable and servable as a staged member on this pod's volume.
    Staged(crate::scribe::assembly::StagedMemberId),
    /// Rows are already in the fenced file list: the generation reached the
    /// staging target and published as its own direct claim, so its
    /// authority is released when its Arrow copy retires.
    Published,
}

/// The lifecycle state of one immutable generation.
///
/// The two variants govern retirement eligibility: only [`Durable`] generations
/// are retirement-eligible, and they are eligible immediately — there is no
/// timed grace period. [`PendingCommit`] generations are never retired until
/// their rows survive without the WAL behind them.
///
/// [`Durable`]: ImmutableState::Durable
/// [`PendingCommit`]: ImmutableState::PendingCommit
#[derive(Debug)]
pub enum ImmutableState {
    /// The generation's rows do not yet survive without their WAL.
    ///
    /// A generation in this state is never retirement-eligible, even if the
    /// lifecycle sweep runs. Retirement would release accounting before the
    /// rows are readable from anything else, violating the invariant that
    /// retired data is always accessible without the WAL.
    PendingCommit,
    /// The generation's rows survive and are servable without their WAL.
    ///
    /// A generation in this state is immediately retirement-eligible: the
    /// evidence naming where its rows now live is durable before this variant
    /// is entered. The `observed_at` timestamp records when that was
    /// acknowledged locally, for observability and tracing.
    Durable {
        /// Local time at which the durable boundary was acknowledged.
        observed_at: Instant,
        /// Exact durable identity used for replay reconciliation.
        evidence: DurableEvidence,
    },
}

/// One detached immutable generation.
#[derive(Debug)]
pub struct ImmutableEntry {
    /// Monotonic local identity for post-commit tokens.
    pub seal_id: u64,
    /// Frozen Arrow snapshot.
    pub frozen: FrozenMemtable,
    /// Inclusive minimum WAL LSN in the generation.
    pub wal_lsn_min: crate::scribe::wal::WalLsn,
    /// Inclusive maximum WAL LSN in the generation.
    pub wal_lsn_max: crate::scribe::wal::WalLsn,
    /// Lifecycle state.
    pub state: ImmutableState,
    /// The frozen generation's appends as one run, built once so every live
    /// capture shares it and its alignment is checked at insertion.
    run: AppendRun,
}

impl ImmutableEntry {
    /// Records the first durable evidence this generation earned.
    ///
    /// A generation that is already durable keeps the evidence it entered that
    /// state with: overwriting it would move the retirement boundary a shard
    /// may already have acted on, and both evidences authorize retirement
    /// equally, so there is nothing to gain by replacing one with the other.
    fn record_durable(&mut self, evidence: DurableEvidence) {
        match &self.state {
            ImmutableState::PendingCommit => {
                self.state = ImmutableState::Durable {
                    observed_at: Instant::now(),
                    evidence,
                };
            }
            ImmutableState::Durable { .. } => {}
        }
    }

    /// Tracks `frozen` as a generation awaiting its durable commit.
    ///
    /// # Panics
    ///
    /// In test builds, panics when `frozen` does not carry one append meta
    /// per batch, since tests name each batch by its meta's WAL position.
    fn pending(frozen: FrozenMemtable) -> Self {
        Self {
            seal_id: frozen.seal_id,
            wal_lsn_min: frozen
                .metas
                .iter()
                .map(|meta| meta.wal_lsn_min)
                .min()
                .unwrap_or_else(|| crate::scribe::wal::WalLsn::new(0)),
            wal_lsn_max: frozen
                .metas
                .iter()
                .map(|meta| meta.wal_lsn_max)
                .max()
                .unwrap_or_else(|| crate::scribe::wal::WalLsn::new(0)),
            run: {
                let run =
                    AppendRun::new(Arc::clone(&frozen.batches), Arc::clone(&frozen.statistics));
                #[cfg(test)]
                let run =
                    run.with_wal_lsns(frozen.metas.iter().map(|meta| meta.wal_lsn_max).collect());
                run
            },
            frozen,
            state: ImmutableState::PendingCommit,
        }
    }

    /// Captures this immutable generation's batches for projection outside
    /// the lock, sharing its batches, bounds, and WAL positions by reference.
    ///
    /// Every batch is tagged with `generation`, the registry identity of this
    /// generation, so a caller can tell which generations the cut served and
    /// must not also read from their staged runs.
    fn readable_source(
        &self,
        generation: crate::scribe::hot_source::GenerationOrdinal,
    ) -> ReadableSource {
        ReadableSource::capture(
            &self.frozen.schema,
            vec![self.run.clone()],
            self.frozen.seal_key.clone(),
            Some(generation),
            &self.frozen.charge,
        )
    }

    fn is_pending(&self) -> bool {
        matches!(self.state, ImmutableState::PendingCommit)
    }

    fn seal_id(&self) -> u64 {
        self.seal_id
    }

    fn wal_range(&self) -> WalRange {
        WalRange {
            min: self.wal_lsn_min,
            max: self.wal_lsn_max,
        }
    }
}

/// An append batch that can be projected into a tail frame.
#[derive(Debug, Clone)]
pub struct ReadableBatch {
    /// Exact partition day owning the batch.
    pub partition_day: crate::catalog::layout::TimePartition,
    /// Maximum WAL LSN of the append.
    pub wal_lsn_max: crate::scribe::wal::WalLsn,
    /// Arrow rows for the append.
    pub batch: RecordBatch,
    /// Exact column bounds of `batch`, in its projected column order.
    pub statistics: Arc<Statistics>,
    /// Registry identity of the immutable generation serving the rows, or
    /// `None` for rows still in a writable bucket.
    ///
    /// A generation's staged runs become readable before the shard learns its
    /// member is durable, so for a moment both sources hold the same rows. The
    /// reader uses this to take such a generation from exactly one of them.
    pub generation: Option<crate::scribe::hot_source::GenerationOrdinal>,
}

/// Inclusive WAL range eligible for retirement after a committed sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalRange {
    /// Inclusive lower LSN.
    pub min: crate::scribe::wal::WalLsn,
    /// Inclusive upper LSN.
    pub max: crate::scribe::wal::WalLsn,
}

/// Private no-mutation retirement plan used by the shard owner preflight.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CommittedRetirement {
    /// Exact generation identity being retired.
    pub(crate) seal_id: u64,
    /// Arrow bytes that must be released with this generation.
    pub(crate) arrow_bytes: usize,
    /// WAL range released after ownership is removed.
    pub(crate) wal_range: WalRange,
}

/// Frozen memtable snapshot for one seal-key.
///
/// Immutable snapshot detached from the writable bucket. It retains the original
/// append batches so live tail reads preserve WAL/append granularity. A merged
/// batch is materialized only inside the bounded persistence encoder; retaining
/// both forms here would double the Arrow memory charged to Scribe.
///
/// The `shard_id` field carries the pod-local shard lane that froze this
/// generation. It is stamped by the freezing memtable itself, which is the
/// same owner that registers the generation's hot-source ordinal, so
/// post-commit routing and authority lookup can never disagree about the lane.
#[derive(Debug, Clone)]
pub struct FrozenMemtable {
    /// Local immutable-generation identity.
    pub seal_id: u64,
    /// The seal-key this snapshot belongs to.
    pub seal_key: SealKey,
    /// Pod-local shard lane that owns this frozen generation.
    ///
    /// Stamped by the freezing memtable from its bound lane identity, which is
    /// the same value its hot-source ordinals carry. Post-commit routing MUST
    /// use this field rather than recomputing the route from `seal_key`.
    pub shard_id: usize,
    /// Logical table schema of every append batch.
    pub schema: SchemaRef,
    /// Original append batches, preserved for LSN-granular live tail reads
    /// and shared by reference with every live capture.
    ///
    /// All batches share one physical schema: `schema` for a canonical
    /// generation, or the layout the generation pinned when it opened, which
    /// differs from `schema` only in shredded Variant storage.
    pub batches: Arc<[RecordBatch]>,
    /// Exact column bounds of each batch, index-aligned with `batches`.
    ///
    /// A batch without an entry, as in a hand-built test generation, reads
    /// with unknown bounds and is never pruned.
    pub statistics: Arc<[Arc<Statistics>]>,
    /// Per-append metadata derived from WAL record headers.
    pub metas: Vec<ScribeAppendMeta>,
    /// Monotonic time at which the active generation first received a row.
    pub opened_at: Instant,
    /// Monotonic time at which the generation was detached.
    pub closed_at: Instant,
    /// Estimated Arrow memory retained by the generation.
    pub arrow_bytes: usize,
    /// Accounting owner shared by every holder of `batches`; retirement moves
    /// the generation's charged bytes into it (see
    /// [`crate::scribe::memory::RetainedArrowCharge`]).
    pub(crate) charge: Arc<crate::scribe::memory::RetainedArrowCharge>,
    /// Pre-computed canonical usage summary from the preparation CPU lane,
    /// when every batch in this generation was metered there.
    pub usage: Option<crate::usage::UsageSummary>,
    /// Earliest accepted usage instant among metered rows in this generation.
    pub oldest_usage_at_micros: Option<i64>,
}

impl FrozenMemtable {
    /// Return the rows retained by this immutable generation.
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.batches.iter().map(RecordBatch::num_rows).sum()
    }
}

/// Both memtable maps, read-locked together for one consistent selection.
type MemtableReadGuards<'a> = (
    std::sync::RwLockReadGuard<'a, HashMap<SealKey, MemtableBucket>>,
    std::sync::RwLockReadGuard<'a, HashMap<SealKey, Vec<ImmutableEntry>>>,
);

mod live_read;
use live_read::APPEND_RUN_LEN;
#[cfg(test)]
use live_read::CapturedRead;
pub(crate) use live_read::LiveCapture;
#[cfg(test)]
pub(crate) use live_read::on_capture_selected_for_test;
use live_read::{AppendRun, AppendTail, ReadableSource, estimate_batch_bytes};
#[cfg(test)]
use live_read::{
    IDENTITY_BOUND_BYTES, PROJECTED_BOUNDS, identity_bounds, physical_projection,
    projection_indices,
};
pub use live_read::{LiveBatch, LiveReadOwners, ReadRequirements};
#[cfg(any(test, feature = "test-support"))]
pub use live_read::{live_scan_for_test, variant_reconstructions_for_test};
#[cfg(test)]
pub(crate) mod tests;
