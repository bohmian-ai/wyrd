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
use datafusion::functions_aggregate::min_max::{MaxAccumulator, MinAccumulator};
use datafusion::logical_expr::Accumulator as _;
use uuid::Uuid;
use wyrd_spec::DataTenantId;

use crate::contracts::ScribeError;
use crate::scribe::seal_key::SealKey;
use crate::scribe::wal::{ContentDigest, ScribeAppendMeta};
use crate::tables::fields::PARQUET_FIELD_ID;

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
        self.insert_with_layout_and_usage(seal_key, meta, batch, layout, None)
    }

    /// Inserts `batch` with its pinned Variant `layout` and optional
    /// preparation-computed canonical `usage` summary.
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
                crate::scribe::preprocess::logical_data_identity(&batch)?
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

    /// Atomically freezes every non-empty writable key in stable identity order.
    ///
    /// The writable and immutable locks are held across the complete swap, so
    /// readers observe either the old active generation or every new immutable
    /// member. No Arrow batch or lease is duplicated.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when either memtable lock is poisoned.
    pub(crate) fn freeze_all_nonempty(&self) -> Result<Vec<FrozenMemtable>, ScribeError> {
        let mut writable = self
            .writable
            .write()
            .map_err(|error| ScribeError::Internal {
                detail: format!("memtable writable lock poisoned: {error}"),
            })?;
        let mut immutable = self
            .immutable
            .write()
            .map_err(|error| ScribeError::Internal {
                detail: format!("memtable immutable lock poisoned: {error}"),
            })?;
        let mut buckets: Vec<_> = writable
            .drain()
            .filter(|(_, bucket)| bucket.row_count != 0)
            .collect();
        buckets.sort_by_key(|(key, _)| key.to_string());
        let mut frozen = Vec::with_capacity(buckets.len());
        for (key, bucket) in buckets {
            let seal_id = self.allocate_seal_id(&key)?;
            let member = bucket.freeze(seal_id, self.shard_id);
            self.register_hot_source(&key, seal_id)?;
            immutable
                .entry(key)
                .or_default()
                .push(ImmutableEntry::pending(member.clone()));
            frozen.push(member);
        }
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
    /// Under batch-spread routing a shard may hold buckets for any (tenant,
    /// table) combination, so this method returns every bucket the shard
    /// actually holds rather than filtering by a recomputed routing key.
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
    /// Under batch-spread routing a shard may hold buckets for any (tenant,
    /// table) combination. This method returns all age-expired buckets the
    /// shard actually holds rather than filtering by a recomputed routing key.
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
        let mut immutable = self.immutable.write().map_err(|e| ScribeError::Internal {
            detail: format!("memtable immutable lock poisoned: {e}"),
        })?;
        for entries in immutable.values_mut() {
            if let Some(entry) = entries.iter_mut().find(|entry| entry.seal_id() == seal_id) {
                entry.record_durable(DurableEvidence::Staged(member));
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
            drop(retired);
            // The generation's authority is not released here. Dropping this
            // Arrow copy is not a handover: the staged run is already
            // authoritative for these rows and stays so until the published
            // object replaces it, so the registry entry is released by the
            // publication owner once the member is retired from the volume.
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
            if let Some(min_hour) = summary
                .entries
                .iter()
                .map(|entry| entry.hour_start_micros)
                .min()
            {
                self.oldest_usage_at_micros = Some(
                    self.oldest_usage_at_micros
                        .map_or(min_hour, |current| current.min(min_hour)),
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
/// published object later when its assembly claim is due. A published key names
/// rows already in the fenced file list.
#[derive(Debug, Clone)]
pub enum DurableEvidence {
    /// Rows are durable and servable as a staged member on this pod's volume.
    Staged(crate::scribe::assembly::StagedMemberId),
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

/// One coherent whole-table live capture over a pod's memtables and staged
/// runs.
///
/// Taken while every memtable's maps are read-locked, with the staged half
/// leased in the same registry critical section that decides which memory
/// generations stay readable. A freeze must write-lock the memtable it
/// detaches from, so no row can move from a writable bucket to staged runs
/// between the two halves, and each generation is served by exactly one of
/// its memory copy, its staged runs, or a published object. The capture keeps
/// its batches by reference and its staged runs leased until the last holder
/// drops it; each read filters and projects it without re-reading live state.
#[derive(Debug)]
pub(crate) struct LiveCapture {
    /// Memory sources the capture serves, in memtable order.
    memory: Vec<ReadableSource>,
    /// Lease over the staged members the memory half did not serve.
    staged: Option<Arc<crate::scribe::hot_source::StagedSourceLease>>,
    /// Revision of this node's last locally completed publication of the
    /// table, read with the staged boundary; 0 without a registry.
    publication_revision: i64,
}

impl LiveCapture {
    /// Captures one tenant table across `memtables` and `registry`.
    ///
    /// Returns `None`, holding nothing, while the registry refuses the table
    /// because a publication outcome is unsettled (see
    /// [`crate::scribe::hot_source::ScribeHotSourceRegistry::capture_staged`]).
    /// Without a registry there is no staged boundary and the capture is the
    /// memory half alone.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a memtable lock or the registry
    /// lock is poisoned.
    pub(crate) fn take<'a>(
        memtables: impl IntoIterator<Item = &'a Memtable>,
        tenant: DataTenantId,
        table: &crate::catalog::TableRef,
        registry: Option<&Arc<crate::scribe::hot_source::ScribeHotSourceRegistry>>,
    ) -> Result<Option<Self>, ScribeError> {
        let memtables: Vec<&Memtable> = memtables.into_iter().collect();
        let guards = memtables
            .iter()
            .map(|memtable| memtable.read_guards())
            .collect::<Result<Vec<_>, _>>()?;
        let mut memory = Vec::new();
        for (memtable, guards) in memtables.iter().zip(&guards) {
            memtable.select_sources(guards, tenant, table, None, &mut memory);
        }
        #[cfg(test)]
        if let Some(hook) = CAPTURE_SELECTED.with(|hook| hook.borrow_mut().take()) {
            hook();
        }
        let mut publication_revision = 0;
        let staged = if let Some(registry) = registry {
            let served = memory
                .iter()
                .filter_map(|source| source.generation.map(|g| (source.seal_key.clone(), g)))
                .collect();
            let Some(capture) =
                registry
                    .capture_staged(tenant, table, &served)
                    .map_err(|error| ScribeError::Internal {
                        detail: format!("capture the staged members of a live-tail read: {error}"),
                    })?
            else {
                return Ok(None);
            };
            memory.retain(|source| {
                source.generation.is_none_or(|generation| {
                    !capture
                        .superseded
                        .contains(&(source.seal_key.clone(), generation))
                })
            });
            publication_revision = capture.publication_revision;
            Some(Arc::new(capture.lease))
        } else {
            None
        };
        drop(guards);
        Ok(Some(Self {
            memory,
            staged,
            publication_revision,
        }))
    }

    /// Returns the revision of this node's last locally completed
    /// publication of the table as of the capture.
    ///
    /// The Oracle compares it against its cut: a higher revision means the
    /// cut predates a publication whose rows the capture no longer serves.
    pub(crate) fn publication_revision(&self) -> i64 {
        self.publication_revision
    }

    /// Reports whether the capture holds no memory source and no staged run.
    pub(crate) fn is_empty(&self) -> bool {
        self.memory.is_empty()
            && self
                .staged
                .as_ref()
                .is_none_or(|lease| lease.sources().is_empty())
    }

    /// Returns each captured partition once, sorted, with the bytes `scope`
    /// reads from its memory batches and staged-run row groups.
    pub(crate) fn partition_bytes(
        &self,
        scope: &crate::scan_sizing::ScanScope,
    ) -> Vec<(crate::catalog::layout::TimePartition, u64)> {
        let mut partitions =
            std::collections::BTreeMap::<crate::catalog::layout::TimePartition, u64>::new();
        let memory = self
            .memory
            .iter()
            .map(|source| (source.seal_key.partition.time(), source.scoped_bytes(scope)));
        let staged = self.staged.iter().flat_map(|lease| {
            lease.sources().iter().map(|source| {
                (
                    source.key.partition.time(),
                    source.footers.scoped_bytes(scope),
                )
            })
        });
        for (partition, bytes) in memory.chain(staged) {
            let total = partitions.entry(partition).or_default();
            *total = total.saturating_add(bytes);
        }
        partitions.into_iter().collect()
    }

    /// Reads one partition range of the capture: its memory batches `pruning`
    /// keeps, retained for evaluation to `required` or, with `requirements`,
    /// to their outputs over `required`, the accounting owners of those
    /// batches, its staged run paths in merge order, and the lease that keeps
    /// those runs on disk. Opening evaluates no row: each batch is filtered,
    /// projected, and reconstructed only when its consumer calls
    /// [`LiveBatch::evaluate`].
    ///
    /// The batch list is sized once from the in-range sources, so a read
    /// never regrows it.
    ///
    /// Pruning never changes which generations the read serves: the staged
    /// half was fixed when the capture was taken, so a generation whose every
    /// batch is pruned is still not read again from its staged runs.
    ///
    /// Evaluation shares the captured Arrow buffers, and each retained batch
    /// holds its source's charge; the caller must still hold the returned
    /// owners for as long as any evaluated batch lives, and the returned
    /// lease for as long as it reads any returned run path.
    ///
    /// Buffers evaluation allocates for the query, such as filtered, computed
    /// or reconstructed columns, are reserved from `memory`, the querying
    /// session's pool, as each batch is evaluated: only allocations the batch
    /// does not share with its captured generation, whose bytes the
    /// generation's charge already holds. One batch's logical fallback rows
    /// are reserved there too while it evaluates. Growth the pool refuses
    /// fails that evaluation; what earlier ones reserved stays reserved until
    /// the read's batches and owners drop.
    ///
    /// # Errors
    ///
    /// Returns the column-selection error unchanged, or an internal error
    /// when `requirements` do not plan over the required fields.
    pub(crate) fn read(
        &self,
        partitions: &std::ops::RangeInclusive<crate::catalog::layout::TimePartition>,
        required: &[FieldRef],
        pruning: Option<&crate::scan_sizing::BatchPruning>,
        requirements: Option<&ReadRequirements>,
        memory: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> Result<CapturedRead, ScribeError> {
        let in_range: Vec<&ReadableSource> = self
            .memory
            .iter()
            .filter(|source| partitions.contains(&source.seal_key.partition.time()))
            .collect();
        // Sized once: growing one batch at a time reallocates into fresh
        // pages on every query while writes keep many batches live.
        let mut batches =
            Vec::with_capacity(in_range.iter().map(|source| source.batch_count()).sum());
        let mut charges = Vec::with_capacity(in_range.len());
        let query = Arc::new(
            datafusion::execution::memory_pool::MemoryConsumer::new("Scribe live read")
                .register(memory),
        );
        for source in in_range {
            source.prepare(required, pruning, requirements, &query, &mut batches)?;
            charges.push(Arc::clone(&source.charge));
        }
        let runs = self
            .staged
            .iter()
            .flat_map(|lease| lease.sources())
            .filter(|source| partitions.contains(&source.key.partition.time()))
            .flat_map(|source| source.runs.iter().cloned())
            .collect();
        Ok(CapturedRead {
            batches,
            owners: LiveReadOwners {
                _sources: charges,
                _query: Some(query),
            },
            runs,
            lease: self.staged.clone(),
        })
    }
}

#[cfg(test)]
thread_local! {
    /// One-shot hook run by [`LiveCapture::take`] on this thread between its
    /// memory selection and its staged lease, with every guard still held.
    static CAPTURE_SELECTED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Arms `hook` to run inside the next capture taken on this thread, at the
/// point a concurrent rollover would split its memory and staged halves.
#[cfg(test)]
pub(crate) fn on_capture_selected_for_test(hook: Box<dyn FnOnce()>) {
    CAPTURE_SELECTED.with(|slot| *slot.borrow_mut() = Some(hook));
}

/// One partition range read from a [`LiveCapture`].
#[derive(Debug)]
pub(crate) struct CapturedRead {
    /// Memory batches the read retained, each evaluated to the read's
    /// columns only when its consumer asks for it.
    pub(crate) batches: Vec<LiveBatch>,
    /// Accounting owners of `batches`, which keep their bytes charged while
    /// the read holds them.
    pub(crate) owners: LiveReadOwners,
    /// Staged run paths, in merge order.
    pub(crate) runs: Vec<std::path::PathBuf>,
    /// Lease keeping `runs` on disk while the read holds it.
    pub(crate) lease: Option<Arc<crate::scribe::hot_source::StagedSourceLease>>,
}

#[cfg(test)]
impl CapturedRead {
    /// Evaluates every retained memory batch, in capture order, dropping
    /// those whose rows the read's filter all removes.
    ///
    /// # Errors
    ///
    /// Returns the first batch's evaluation error.
    pub(crate) fn evaluated(&self) -> Result<Vec<ReadableBatch>, ScribeError> {
        let mut batches = Vec::with_capacity(self.batches.len());
        for batch in &self.batches {
            batches.extend(batch.readable()?);
        }
        Ok(batches)
    }
}

/// Accounting owners of one live read's memory batches, held for as long as
/// any of the batches, or a projection of one, lives.
///
/// The two never cover the same bytes: a batch's buffers shared with its
/// captured generation stay charged to the Scribe root by that generation,
/// however many reads share them, and only what a read allocated for its
/// query is reserved from that query's pool.
#[derive(Debug, Default)]
pub(crate) struct LiveReadOwners {
    /// Charges of the captured generations the batches share buffers with.
    pub(crate) _sources: Vec<Arc<crate::scribe::memory::RetainedArrowCharge>>,
    /// The querying session's reservation of the buffers the read allocated
    /// for it, or `None` for batches that allocated nothing.
    pub(crate) _query: Option<Arc<datafusion::execution::memory_pool::MemoryReservation>>,
}

/// Most appends a writable bucket's tail holds before it seals into a shared
/// [`AppendRun`].
///
/// A live capture shares every sealed run and copies only the tail, so this
/// bounds the per-capture copy while keeping a bucket's run count small.
const APPEND_RUN_LEN: usize = 64;

/// Consecutive appends shared by reference between the bucket or generation
/// that retains them and every live capture of them.
///
/// Cloning a run clones three handles, never a batch, so a capture taken
/// under the memtable read locks costs a few pointer copies per run.
#[derive(Debug, Clone)]
struct AppendRun {
    /// The appended batches, in append order.
    batches: Arc<[RecordBatch]>,
    /// Exact bounds of each batch, index-aligned with `batches`; a batch
    /// without an entry reads with unknown bounds.
    statistics: Arc<[Arc<Statistics>]>,
    /// Maximum WAL LSN of each append, index-aligned with `batches`, kept
    /// only so tests can name each batch a read returns.
    #[cfg(test)]
    wal_lsns: Arc<[crate::scribe::wal::WalLsn]>,
}

impl AppendRun {
    /// Builds a run over index-aligned appends.
    ///
    /// `statistics` may be shorter than `batches`, as in a hand-built test
    /// generation; those batches read with unknown bounds.
    fn new(batches: Arc<[RecordBatch]>, statistics: Arc<[Arc<Statistics>]>) -> Self {
        Self {
            batches,
            statistics,
            #[cfg(test)]
            wal_lsns: Arc::from([]),
        }
    }

    /// Returns this run naming each batch by its append's maximum WAL LSN.
    ///
    /// # Panics
    ///
    /// Panics when `wal_lsns` does not carry exactly one WAL position per
    /// batch, which would make a test name the wrong batch.
    #[cfg(test)]
    fn with_wal_lsns(self, wal_lsns: Arc<[crate::scribe::wal::WalLsn]>) -> Self {
        assert_eq!(
            self.batches.len(),
            wal_lsns.len(),
            "an append run carries exactly one WAL position per batch"
        );
        Self { wal_lsns, ..self }
    }
}

/// A writable bucket's appends after its last sealed [`AppendRun`].
#[derive(Debug, Default)]
struct AppendTail {
    /// The appended batches, in append order.
    batches: Vec<RecordBatch>,
    /// Exact bounds of each batch, index-aligned with `batches`.
    statistics: Vec<Arc<Statistics>>,
    /// Maximum WAL LSN of each append, index-aligned with `batches`, kept
    /// only so tests can name each batch a read returns.
    #[cfg(test)]
    wal_lsns: Vec<crate::scribe::wal::WalLsn>,
}

impl AppendTail {
    /// Copies the tail into a run a capture holds while the bucket keeps
    /// appending.
    fn run(&self) -> AppendRun {
        let run = AppendRun::new(
            self.batches.as_slice().into(),
            self.statistics.as_slice().into(),
        );
        #[cfg(test)]
        let run = run.with_wal_lsns(self.wal_lsns.as_slice().into());
        run
    }

    /// Moves the tail into a sealed run, leaving it empty.
    fn seal(&mut self) -> AppendRun {
        let run = AppendRun::new(
            std::mem::take(&mut self.batches).into(),
            std::mem::take(&mut self.statistics).into(),
        );
        #[cfg(test)]
        let run = run.with_wal_lsns(std::mem::take(&mut self.wal_lsns).into());
        run
    }
}

/// A capture's recorded batch bounds, read through one projection.
///
/// A pruning predicate planned over the projected fields asks for a projected
/// column; it is answered from the source column the projection reads
/// unchanged (`kept`), and a cast or null-filled column is unknown, exactly as
/// the projected bounds [`ReadableSource::prepare`] builds would answer.
struct RecordedBounds<'a> {
    /// Every captured batch's recorded bounds under the source schema.
    recorded: datafusion::common::pruning::PrunableStatistics,
    /// The schema the predicate was planned over.
    projected: &'a Schema,
    /// The schema the bounds were recorded under.
    source: &'a Schema,
    /// Per projected column, the source column it reads unchanged.
    kept: &'a [Option<usize>],
}

impl RecordedBounds<'_> {
    /// Returns the source column answering projected `column`, if any.
    fn source(&self, column: &datafusion::common::Column) -> Option<datafusion::common::Column> {
        let at = self.projected.index_of(column.name()).ok()?;
        let source = (*self.kept.get(at)?)?;
        Some(datafusion::common::Column::new_unqualified(
            self.source.field(source).name(),
        ))
    }
}

impl datafusion::common::pruning::PruningStatistics for RecordedBounds<'_> {
    fn min_values(&self, column: &datafusion::common::Column) -> Option<arrow::array::ArrayRef> {
        self.recorded.min_values(&self.source(column)?)
    }

    fn max_values(&self, column: &datafusion::common::Column) -> Option<arrow::array::ArrayRef> {
        self.recorded.max_values(&self.source(column)?)
    }

    fn min_values_for_path(
        &self,
        column: &datafusion::common::Column,
        field_path: &[String],
    ) -> Option<arrow::array::ArrayRef> {
        self.recorded
            .min_values_for_path(&self.source(column)?, field_path)
    }

    fn max_values_for_path(
        &self,
        column: &datafusion::common::Column,
        field_path: &[String],
    ) -> Option<arrow::array::ArrayRef> {
        self.recorded
            .max_values_for_path(&self.source(column)?, field_path)
    }

    fn null_counts_for_path(
        &self,
        column: &datafusion::common::Column,
        field_path: &[String],
    ) -> Option<arrow::array::ArrayRef> {
        self.recorded
            .null_counts_for_path(&self.source(column)?, field_path)
    }

    fn num_containers(&self) -> usize {
        self.recorded.num_containers()
    }

    fn null_counts(&self, column: &datafusion::common::Column) -> Option<arrow::array::ArrayRef> {
        self.recorded.null_counts(&self.source(column)?)
    }

    fn row_counts(&self) -> Option<arrow::array::ArrayRef> {
        self.recorded.row_counts()
    }

    fn contained(
        &self,
        column: &datafusion::common::Column,
        values: &std::collections::HashSet<ScalarValue>,
    ) -> Option<arrow::array::BooleanArray> {
        self.recorded.contained(&self.source(column)?, values)
    }
}

#[cfg(test)]
thread_local! {
    // Projected batch bounds `ReadableSource::prepare` built on this thread.
    static PROJECTED_BOUNDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One bucket's or generation's batches, captured under the memtable read
/// locks and projected only after they are released.
///
/// Capturing shares each [`AppendRun`] by reference and copies only a
/// writable bucket's tail, never row data, so the locks are held for a few
/// pointer copies per run.
#[derive(Debug, Clone)]
struct ReadableSource {
    /// Arrow schema shared by every batch.
    schema: SchemaRef,
    /// The captured appends, in append order.
    runs: Vec<AppendRun>,
    /// Complete seal key owning every batch; its generation ordinals are
    /// unique only within it.
    seal_key: SealKey,
    /// Serving immutable generation, or `None` for a writable bucket.
    generation: Option<crate::scribe::hot_source::GenerationOrdinal>,
    /// Accounting owner of `batches`, shared with the bucket or generation
    /// they were captured from so retirement cannot uncharge them.
    charge: Arc<crate::scribe::memory::RetainedArrowCharge>,
}

impl ReadableSource {
    /// Captures `runs`, sharing `charge`, the accounting owner of their
    /// batches.
    fn capture(
        schema: &SchemaRef,
        runs: Vec<AppendRun>,
        seal_key: SealKey,
        generation: Option<crate::scribe::hot_source::GenerationOrdinal>,
        charge: &Arc<crate::scribe::memory::RetainedArrowCharge>,
    ) -> Self {
        Self {
            schema: Arc::clone(schema),
            runs,
            seal_key,
            generation,
            charge: Arc::clone(charge),
        }
    }

    /// Returns how many batches the source captured.
    fn batch_count(&self) -> usize {
        self.runs.iter().map(|run| run.batches.len()).sum()
    }

    /// Returns the bytes `scope` reads from the captured batches, measured by
    /// [`crate::scan_sizing::ScanSizer::batch_bytes`] run by run.
    fn scoped_bytes(&self, scope: &crate::scan_sizing::ScanScope) -> u64 {
        let sizer = crate::scan_sizing::ScanSizer::new(scope, &self.schema);
        self.runs
            .iter()
            .map(|run| sizer.batch_bytes(&run.statistics))
            .fold(0_u64, u64::saturating_add)
    }

    /// Retains each captured batch `pruning` keeps for a read of `required`,
    /// appending one [`LiveBatch`] per kept batch to `output` with its bounds
    /// projected like its columns, and evaluating none of its rows: each
    /// batch is filtered, projected, and reconstructed only when its consumer
    /// asks for it (see [`LiveBatch::evaluate`]).
    ///
    /// Each required field resolves by field id (see [`projection_indices`]),
    /// so rows admitted under an earlier schema revision are emitted under the
    /// required field's current name and type. A required field the batch
    /// predates is filled with nulls and has unknown bounds. An empty
    /// `required` keeps every column.
    ///
    /// `pruning` is planned over `required` and runs here on the projected
    /// bounds of every captured batch, so a batch the query's predicate rules
    /// out is never retained. `None` keeps every batch. Bounds are shared
    /// unchanged when the projection reads every written column, in order and
    /// uncast.
    ///
    /// One generation pins one layout, so `requirements`, or `pruning`'s
    /// predicate for a generation retained in a learned Variant layout, adapt
    /// here once, to the first kept batch's physical columns, and serve every
    /// batch of the source. A kept batch's bounds are inexact whenever its
    /// evaluation may drop rows, since which rows it drops is unknown until
    /// it runs.
    ///
    /// # Errors
    ///
    /// Returns the column-selection error unchanged, or an internal error
    /// when `requirements` do not plan over the required fields.
    fn prepare(
        &self,
        required: &[FieldRef],
        pruning: Option<&crate::scan_sizing::BatchPruning>,
        requirements: Option<&ReadRequirements>,
        query: &Arc<datafusion::execution::memory_pool::MemoryReservation>,
        output: &mut Vec<LiveBatch>,
    ) -> Result<(), ScribeError> {
        let projection = projection_indices(&self.schema, required)?;
        let schema = Arc::new(Schema::new_with_metadata(
            projection
                .iter()
                .map(|(field, _)| Arc::clone(field))
                .collect::<Vec<_>>(),
            self.schema.metadata().clone(),
        ));
        // A source column keeps its recorded bounds only when it is read
        // unchanged; a cast or null-filled column's bounds are unknown.
        let kept: Vec<Option<usize>> = projection
            .iter()
            .map(|(field, source)| {
                source.filter(|column| self.schema.field(*column).data_type() == field.data_type())
            })
            .collect();
        let whole = kept.len() == self.schema.fields().len()
            && kept
                .iter()
                .enumerate()
                .all(|(at, column)| *column == Some(at));
        let batches = self.batch_count();
        // Prune first on each batch's recorded bounds, read through the
        // projection, so only a batch the predicate may match pays for its
        // projected bounds below.
        let recorded = pruning.map(|pruning| {
            let unknown = Arc::new(Statistics::new_unknown(&self.schema));
            let recorded = self
                .runs
                .iter()
                .flat_map(|run| (0..run.batches.len()).map(|index| run.statistics.get(index)))
                .map(|bounds| Arc::clone(bounds.unwrap_or(&unknown)))
                .collect();
            pruning.keep_with(&RecordedBounds {
                recorded: datafusion::common::pruning::PrunableStatistics::new(
                    recorded,
                    Arc::clone(&self.schema),
                ),
                projected: &schema,
                source: &self.schema,
                kept: &kept,
            })
        });
        let pruned = Arc::new(Statistics::new_unknown(&schema));
        let mut statistics: Vec<Arc<Statistics>> = self
            .runs
            .iter()
            .flat_map(|run| (0..run.batches.len()).map(|index| run.statistics.get(index)))
            .enumerate()
            .map(|(index, bounds)| {
                if recorded.as_ref().is_some_and(|keep| !keep[index]) {
                    return Arc::clone(&pruned);
                }
                match bounds {
                    Some(bounds) if whole => Arc::clone(bounds),
                    Some(bounds) => {
                        #[cfg(test)]
                        PROJECTED_BOUNDS.with(|built| built.set(built.get() + 1));
                        Arc::new(Statistics {
                            num_rows: bounds.num_rows,
                            total_byte_size: Precision::Absent,
                            column_statistics: kept
                                .iter()
                                .map(|column| {
                                    column.map_or_else(ColumnStatistics::new_unknown, |column| {
                                        bounds.column_statistics[column].clone()
                                    })
                                })
                                .collect(),
                        })
                    }
                    None => Arc::new(Statistics::new_unknown(&schema)),
                }
            })
            .collect();
        let keep = pruning.zip(recorded).map(|(pruning, keep)| {
            if self.bound_identities(pruning, &schema, &kept, &keep, &mut statistics) {
                pruning
                    .keep(&statistics, batches)
                    .into_iter()
                    .zip(&keep)
                    .map(|(identity, recorded)| identity && *recorded)
                    .collect()
            } else {
                keep
            }
        });
        let mut selected = self
            .runs
            .iter()
            .enumerate()
            .flat_map(|(run, appends)| (0..appends.batches.len()).map(move |at| (run, at)))
            .zip(statistics)
            .enumerate()
            .filter(|(index, _)| keep.as_ref().is_none_or(|keep| keep[*index]))
            .map(|(_, selected)| selected)
            .peekable();
        let Some(((run, at), _)) = selected.peek() else {
            return Ok(());
        };
        let first = physical_projection(&self.runs[*run].batches[*at], &schema, &projection, None);
        let requirements = requirements
            .map(|requirements| {
                requirements
                    .adapt(&schema, first.schema_ref())
                    .map(|adapted| (requirements.clone(), adapted))
            })
            .transpose()?;
        let mut source = PreparedSource {
            source: self.clone(),
            physical: Arc::clone(first.schema_ref()),
            schema,
            projection,
            requirements,
            predicate: None,
            query: Arc::clone(query),
        };
        if source.requirements.is_none() && source.shredded(&self.runs[*run].batches[*at]) {
            source.predicate = pruning.and_then(|pruning| {
                use datafusion::physical_expr_adapter::PhysicalExprAdapterFactory as _;
                datafusion::physical_expr_adapter::DefaultPhysicalExprAdapterFactory
                    .create(Arc::clone(&source.schema), first.schema())
                    .ok()?
                    .rewrite(Arc::clone(pruning.predicate().orig_expr()))
                    .ok()
            });
        }
        let source = Arc::new(source);
        for ((run, at), bounds) in selected {
            let statistics = source.output_statistics(&self.runs[run].batches[at], &bounds)?;
            output.push(LiveBatch {
                source: Arc::clone(&source),
                run,
                at,
                bounds,
                statistics,
            });
        }
        Ok(())
    }

    /// Adds the bounds of the identity columns `pruning` reads to every
    /// batch's `statistics` that `keep` still keeps, returning whether any
    /// bound was added.
    ///
    /// Recorded bounds cover only primitive columns, so a UTF8 or
    /// fixed-size binary identity is bounded here, per query, and only when
    /// the predicate reads it: appends pay nothing, and a query without an
    /// identity predicate scans no identity values. A column is bounded only
    /// when it is read uncast (`kept`) and stored in the type `schema` reads;
    /// [`identity_bounds`] leaves a column holding an over-long value
    /// unknown. `statistics` index-align with the captured batches and
    /// `schema`'s columns.
    fn bound_identities(
        &self,
        pruning: &crate::scan_sizing::BatchPruning,
        schema: &SchemaRef,
        kept: &[Option<usize>],
        keep: &[bool],
        statistics: &mut [Arc<Statistics>],
    ) -> bool {
        let columns: Vec<(usize, usize)> =
            datafusion::physical_expr::utils::collect_columns(pruning.predicate().orig_expr())
                .iter()
                .map(datafusion::physical_expr::expressions::Column::index)
                .filter_map(|at| {
                    let field = schema.fields().get(at)?;
                    matches!(
                        field.data_type(),
                        DataType::Utf8
                            | DataType::LargeUtf8
                            | DataType::Utf8View
                            | DataType::FixedSizeBinary(_)
                    )
                    .then_some((at, (*kept.get(at)?)?))
                })
                .collect();
        if columns.is_empty() || keep.len() != statistics.len() {
            return false;
        }
        let mut bounded = false;
        let batches = self.runs.iter().flat_map(|run| run.batches.iter());
        for ((batch, bounds), _) in batches
            .zip(statistics.iter_mut())
            .zip(keep)
            .filter(|(_, keep)| **keep)
        {
            let mut added: Option<Statistics> = None;
            for &(at, source) in &columns {
                let Some(column) = batch.columns().get(source) else {
                    continue;
                };
                if column.data_type() != schema.field(at).data_type() {
                    continue;
                }
                if let Some((min, max)) = identity_bounds(column.as_ref()) {
                    let column = &mut added
                        .get_or_insert_with(|| Statistics::clone(bounds))
                        .column_statistics[at];
                    column.min_value = Precision::Exact(min);
                    column.max_value = Precision::Exact(max);
                }
            }
            if let Some(added) = added {
                *bounds = Arc::new(added);
                bounded = true;
            }
        }
        bounded
    }

    /// Returns column `column` of `physical`, a [`physical_projection`] of
    /// one captured batch, in its logical type: a shredded Variant
    /// reconstructed from its typed leaves and residual, and a field the
    /// batch stored under an earlier type cast to the required one.
    ///
    /// `projection` is the [`physical_projection`] that built `physical`, so
    /// both index the same required fields, and each source ordinal it holds
    /// indexes this generation's schema.
    ///
    /// # Errors
    ///
    /// Returns an internal error when Variant reconstruction or the cast fails.
    ///
    /// # Panics
    ///
    /// Panics when `column` is not a column of both `projection` and
    /// `physical`, or a source ordinal is outside this generation's schema;
    /// callers pass only the projection that built `physical`.
    fn logical_column(
        &self,
        projection: &[(FieldRef, Option<usize>)],
        physical: &RecordBatch,
        column: usize,
    ) -> Result<arrow::array::ArrayRef, ScribeError> {
        let (field, source) = &projection[column];
        let stored = physical.column(column);
        let Some(source) = source else {
            return Ok(Arc::clone(stored));
        };
        #[cfg(feature = "test-support")]
        if stored.data_type() != self.schema.field(*source).data_type() {
            VARIANT_RECONSTRUCTIONS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        let logical = crate::schema::logical_column(
            &physical.schema_ref().fields()[column],
            stored,
            self.schema.field(*source),
        )
        .map_err(|detail| ScribeError::Internal {
            detail: format!("live-tail Variant reconstruction failed: {detail}"),
        })?;
        if logical.data_type() == field.data_type() {
            Ok(logical)
        } else {
            arrow::compute::cast(&logical, field.data_type()).map_err(|error| {
                ScribeError::Internal {
                    detail: format!("live-tail Arrow projection failed: {error}"),
                }
            })
        }
    }

    /// Returns `physical`, a [`physical_projection`] of one captured batch,
    /// in the logical `schema` of the required fields, every column
    /// converted by [`Self::logical_column`].
    ///
    /// # Errors
    ///
    /// Returns an internal error when a column does not convert or Arrow
    /// rejects the batch.
    fn logical_batch(
        &self,
        schema: &SchemaRef,
        projection: &[(FieldRef, Option<usize>)],
        physical: &RecordBatch,
    ) -> Result<RecordBatch, ScribeError> {
        let columns = (0..projection.len())
            .map(|column| self.logical_column(projection, physical, column))
            .collect::<Result<Vec<_>, _>>()?;
        RecordBatch::try_new_with_options(
            Arc::clone(schema),
            columns,
            &arrow::array::RecordBatchOptions::new().with_row_count(Some(physical.num_rows())),
        )
        .map_err(|error| ScribeError::Internal {
            detail: format!("live-tail Arrow projection failed: {error}"),
        })
    }
}

/// Shredded Variant columns this process's live reads have reconstructed into
/// their logical storage, across every read.
#[cfg(feature = "test-support")]
static VARIANT_RECONSTRUCTIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Returns how many shredded Variant batch columns live reads have
/// reconstructed in this process.
///
/// A read that serves a covered path from typed leaves adds nothing, so a
/// journey can tell leaf execution from a whole-root reconstruction that
/// happens to return the same answer.
#[cfg(feature = "test-support")]
#[must_use]
pub fn variant_reconstructions_for_test() -> usize {
    VARIANT_RECONSTRUCTIONS.load(std::sync::atomic::Ordering::Acquire)
}

/// Returns the rows and decoded bytes of the captured batches live reads on
/// this thread examined, as [`crate::scribe::profile::record_live_scan`]
/// counts them.
#[cfg(feature = "test-support")]
#[must_use]
pub fn live_scan_for_test() -> (u64, u64) {
    crate::scribe::profile::LIVE_SCAN.with(std::cell::Cell::get)
}

/// The ordered outputs and exact filter one live read evaluates in place of
/// returning its required fields whole.
///
/// Both are planned over the read's required fields, in order, so a read
/// returns exactly the rows `filter` keeps and exactly the columns `outputs`
/// names, repeated or reordered as they are listed. An input only `filter`
/// reads never reaches the output, and an empty `outputs` returns each kept
/// batch's row count with no column.
#[derive(Debug, Clone)]
pub(crate) struct ReadRequirements {
    /// Predicate every returned row satisfies, or `None` to keep every row.
    pub(crate) filter: Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    /// Expressions the read returns, in order, under their aliases.
    pub(crate) outputs: datafusion::physical_expr::projection::ProjectionExprs,
}

impl ReadRequirements {
    /// Adapts the filter and every computed output to one generation's
    /// `physical` layout of the `logical` required fields, through
    /// `DataFusion`'s [`DefaultPhysicalExprAdapterFactory`], so a Variant
    /// path reads its typed leaves. An expression that does not adapt is kept
    /// for evaluation over the logical rows.
    ///
    /// [`DefaultPhysicalExprAdapterFactory`]: datafusion::physical_expr_adapter::DefaultPhysicalExprAdapterFactory
    ///
    /// # Errors
    ///
    /// Returns an internal error when `outputs` do not plan over `logical`.
    fn adapt(
        &self,
        logical: &SchemaRef,
        physical: &SchemaRef,
    ) -> Result<AdaptedRequirements, ScribeError> {
        use datafusion::physical_expr_adapter::PhysicalExprAdapterFactory as _;
        let schema =
            self.outputs
                .project_schema(logical)
                .map_err(|error| ScribeError::Internal {
                    detail: format!(
                        "live-tail outputs do not plan over the required fields: {error}"
                    ),
                })?;
        let adapter = datafusion::physical_expr_adapter::DefaultPhysicalExprAdapterFactory
            .create(Arc::clone(logical), Arc::clone(physical))
            .ok();
        let adapt = |expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>| {
            adapter
                .as_ref()
                .and_then(|adapter| adapter.rewrite(Arc::clone(expr)).ok())
        };
        Ok(AdaptedRequirements {
            filter: self.filter.as_ref().and_then(adapt),
            outputs: self
                .outputs
                .iter()
                .map(|output| {
                    output
                        .expr
                        .downcast_ref::<datafusion::physical_expr::expressions::Column>()
                        .is_none()
                        .then(|| adapt(&output.expr))
                        .flatten()
                })
                .collect(),
            schema: Arc::new(schema),
        })
    }
}

/// One generation's [`ReadRequirements`], adapted once to its physical layout.
#[derive(Debug)]
struct AdaptedRequirements {
    /// The filter over the physical layout, or `None` when there is no filter
    /// or it did not adapt.
    filter: Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    /// Each output over the physical layout, index-aligned with the
    /// requirements' outputs; `None` for a bare column, which is converted
    /// alone, or an output that did not adapt.
    outputs: Vec<Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>>>,
    /// The output schema, planned over the logical required fields.
    schema: SchemaRef,
}

impl AdaptedRequirements {
    /// Filters one `physical` batch exactly and evaluates the outputs over
    /// the rows it keeps, with `statistics` projected alongside and inexact
    /// once a row was dropped; `None` when no row is kept.
    ///
    /// Adapted expressions read the physical layout. A bare column output is
    /// converted on its own by `column`, so only the roots an output names
    /// whole are reconstructed. An expression that did not adapt, did not
    /// evaluate, or returned another type is evaluated over the logical rows
    /// `logical` builds, once per batch, so it keeps exact semantics.
    ///
    /// `self` was adapted from `requirements`, so its outputs and schema are
    /// index-aligned with the requirements' outputs, and `physical` and the
    /// batches `logical` builds carry the required fields in the order the
    /// outputs' bare columns index.
    ///
    /// Whenever it builds logical rows or filters, it passes `hold` every
    /// batch it then keeps, so the caller can charge that workspace while it
    /// is held; the workspace ends when this returns.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the logical fallback fails to build or
    /// evaluate, or the output batch cannot be assembled, and `hold`'s error
    /// when it refuses the workspace.
    ///
    /// # Panics
    ///
    /// Panics when a bare column output indexes past `physical` or the
    /// logical rows `logical` builds, through this indexing or `column`'s;
    /// the follower validates every ordinal against the signed closure first.
    fn evaluate(
        &self,
        requirements: &ReadRequirements,
        mut physical: RecordBatch,
        statistics: &Arc<Statistics>,
        logical: impl Fn(&RecordBatch) -> Result<RecordBatch, ScribeError>,
        column: impl Fn(&RecordBatch, usize) -> Result<arrow::array::ArrayRef, ScribeError>,
        hold: impl Fn(&[RecordBatch]) -> Result<(), ScribeError>,
    ) -> Result<Option<(RecordBatch, Arc<Statistics>)>, ScribeError> {
        let internal = |error: datafusion::error::DataFusionError| ScribeError::Internal {
            detail: format!("live-tail requirement evaluation failed: {error}"),
        };
        let arrow_internal = |error: arrow::error::ArrowError| ScribeError::Internal {
            detail: format!("live-tail requirement evaluation failed: {error}"),
        };
        let mask = |expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                    batch: &RecordBatch| {
            expr.evaluate(batch)
                .and_then(|value| value.into_array(batch.num_rows()))
                .and_then(|mask| datafusion::common::cast::as_boolean_array(&mask).cloned())
        };
        let mut restored: Option<RecordBatch> = None;
        let mut statistics = Statistics::clone(statistics);
        if let Some(filter) = &requirements.filter {
            let kept = if let Some(kept) = self
                .filter
                .as_ref()
                .and_then(|adapted| mask(adapted, &physical).ok())
            {
                kept
            } else {
                let rows = logical(&physical)?;
                hold(&[physical.clone(), rows.clone()])?;
                let kept = mask(filter, &rows).map_err(internal)?;
                restored = Some(rows);
                kept
            };
            let rows = physical.num_rows();
            physical =
                arrow::compute::filter_record_batch(&physical, &kept).map_err(arrow_internal)?;
            restored = restored
                .map(|rows| arrow::compute::filter_record_batch(&rows, &kept))
                .transpose()
                .map_err(arrow_internal)?;
            hold(
                &[Some(physical.clone()), restored.clone()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>(),
            )?;
            if physical.num_rows() == 0 {
                return Ok(None);
            }
            if physical.num_rows() != rows {
                statistics = statistics.to_inexact();
            }
        }
        let rows = physical.num_rows();
        let mut columns = Vec::with_capacity(self.outputs.len());
        for ((output, adapted), field) in requirements
            .outputs
            .iter()
            .zip(&self.outputs)
            .zip(self.schema.fields())
        {
            if let Some(source) = output
                .expr
                .downcast_ref::<datafusion::physical_expr::expressions::Column>()
            {
                columns.push(match &restored {
                    Some(rows) => Arc::clone(rows.column(source.index())),
                    None => column(&physical, source.index())?,
                });
                continue;
            }
            if let Some(value) = adapted
                .as_ref()
                .and_then(|adapted| adapted.evaluate(&physical).ok())
                .and_then(|value| value.into_array(rows).ok())
                .filter(|value| value.data_type() == field.data_type())
            {
                columns.push(value);
                continue;
            }
            let rows_batch = if let Some(rows) = &restored {
                rows
            } else {
                let rows = restored.insert(logical(&physical)?);
                hold(&[physical.clone(), rows.clone()])?;
                rows
            };
            columns.push(
                output
                    .expr
                    .evaluate(rows_batch)
                    .and_then(|value| value.into_array(rows))
                    .map_err(internal)?,
            );
        }
        let statistics = requirements
            .outputs
            .project_statistics(statistics, &self.schema)
            .map_err(internal)?;
        let batch = RecordBatch::try_new_with_options(
            Arc::clone(&self.schema),
            columns,
            &arrow::array::RecordBatchOptions::new().with_row_count(Some(rows)),
        )
        .map_err(arrow_internal)?;
        Ok(Some((batch, Arc::new(statistics))))
    }
}

/// One captured source's live read, prepared when the read opens: the
/// source's appends, the required fields' projection, and the expressions
/// adapted once to the source's layout, shared by every [`LiveBatch`] the
/// read retained from it.
///
/// It holds the source's accounting charge and the query's reservation, so
/// the captured buffers stay charged, and what evaluation allocates stays
/// reserved, while any of its batches lives.
#[derive(Debug)]
struct PreparedSource {
    /// The captured appends and their accounting owner.
    source: ReadableSource,
    /// The required fields in their logical types, the schema every
    /// evaluated batch is emitted in before `requirements` apply.
    schema: SchemaRef,
    /// Each required field and the source column it reads, if any.
    projection: Vec<(FieldRef, Option<usize>)>,
    /// The first kept batch's physical projection schema, reused for every
    /// batch that stores its projected columns in the same fields.
    physical: SchemaRef,
    /// The read's requirements and their adaptation to the source's layout.
    requirements: Option<(ReadRequirements, AdaptedRequirements)>,
    /// The pruning predicate adapted to a learned Variant layout, filtering
    /// such a batch before reconstruction; `None` for a canonical layout, a
    /// read with requirements, or a predicate that did not adapt.
    predicate: Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    /// The querying session's reservation of what evaluation allocates.
    query: Arc<datafusion::execution::memory_pool::MemoryReservation>,
}

impl PreparedSource {
    /// Whether `batch` stores a projected column in another type than the
    /// source schema's, as a learned Variant layout does.
    fn shredded(&self, batch: &RecordBatch) -> bool {
        self.projection.iter().any(|(_, source)| {
            source.is_some_and(|column| {
                batch.column(column).data_type() != self.source.schema.field(column).data_type()
            })
        })
    }

    /// Returns the bounds `batch`'s evaluation is known to keep, from its
    /// projected `bounds`: projected onto the requirements' outputs, and
    /// inexact when a requirement filter or a shredded batch's predicate may
    /// drop rows.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the bounds do not project onto the
    /// outputs.
    fn output_statistics(
        &self,
        batch: &RecordBatch,
        bounds: &Arc<Statistics>,
    ) -> Result<Arc<Statistics>, ScribeError> {
        if let Some((requirements, adapted)) = &self.requirements {
            let bounds = if requirements.filter.is_some() {
                Statistics::clone(bounds).to_inexact()
            } else {
                Statistics::clone(bounds)
            };
            return requirements
                .outputs
                .project_statistics(bounds, &adapted.schema)
                .map(Arc::new)
                .map_err(|error| ScribeError::Internal {
                    detail: format!("live-tail requirement evaluation failed: {error}"),
                });
        }
        Ok(if self.predicate.is_some() && self.shredded(batch) {
            Arc::new(Statistics::clone(bounds).to_inexact())
        } else {
            Arc::clone(bounds)
        })
    }

    /// Evaluates append `at` of run `run`, whose projected bounds are
    /// `statistics`: projects it to the required fields, filters it exactly
    /// and emits the requirements' outputs when the read has requirements,
    /// and otherwise filters a learned-layout batch by the adapted predicate
    /// before reconstructing its logical columns. Returns the batch with its
    /// bounds, inexact once a row was dropped, or `None` when no row is kept.
    ///
    /// A shredded Variant column is reconstructed from its typed leaves and
    /// residual, so memory unions with staged and published rows value for
    /// value; with requirements, a covered Variant path reads its typed
    /// leaves and only a root an output names whole is reconstructed (see
    /// [`AdaptedRequirements::evaluate`]). A predicate that does not evaluate
    /// filters nothing here; the query's own filter still runs.
    ///
    /// The batches at `ats` of `run` evaluate together: their physical
    /// projections are concatenated into one batch first, so each step below
    /// runs once for all of them. Every one of them stores its columns in
    /// [`Self::physical`]'s layout (see [`LiveBatch::joins`]).
    ///
    /// The output grows the query's reservation by the allocations it does
    /// not share with its captured batches. While the batches are joined,
    /// filtered, or reconstructed, workspace reservations beside them hold
    /// the batches evaluation copies; they are released before the output is
    /// reserved, so an allocation the output keeps from them is charged once.
    ///
    /// # Errors
    ///
    /// Returns an internal error when concatenation, Variant reconstruction,
    /// Arrow cast, requirement evaluation, or batch assembly fails, or the
    /// query's pool refuses a workspace or the output.
    ///
    /// # Panics
    ///
    /// Panics when `ats` is empty or names a batch `run` does not hold.
    fn evaluate(
        &self,
        run: usize,
        ats: &[usize],
        mut statistics: Arc<Statistics>,
    ) -> Result<Option<(RecordBatch, Arc<Statistics>)>, ScribeError> {
        let source = &self.source;
        let appends = &source.runs[run];
        for &at in ats {
            count_examined(
                &appends.batches[at],
                appends.statistics.get(at).map(AsRef::as_ref),
                &self.projection,
            );
        }
        let batch = &appends.batches[ats[0]];
        let refused = |error: datafusion::error::DataFusionError| ScribeError::Internal {
            detail: format!("live-tail query memory refused: {error}"),
        };
        // Every batch the output keeps derives from the source columns the
        // projection reads, so only their allocations can be shared with it;
        // they are collected once for every charge against these batches.
        let captured = crate::scribe::memory::allocations(ats.iter().flat_map(|&at| {
            self.projection.iter().filter_map(move |(_, source)| {
                source.map(|column| appends.batches[at].column(column))
            })
        }));
        let projected = |at: usize| {
            physical_projection(
                &appends.batches[at],
                &self.schema,
                &self.projection,
                Some(&self.physical),
            )
        };
        let joined = self.query.new_empty();
        let (mut physical, held) = if let [at] = ats {
            (projected(*at), captured.clone())
        } else {
            let parts: Vec<RecordBatch> = ats.iter().map(|&at| projected(at)).collect();
            let physical =
                arrow::compute::concat_batches(&self.physical, &parts).map_err(|error| {
                    ScribeError::Internal {
                        detail: format!("live-tail batch concatenation failed: {error}"),
                    }
                })?;
            joined
                .try_resize(crate::scribe::memory::unshared_beyond(
                    std::slice::from_ref(&physical),
                    captured.clone(),
                ))
                .map_err(refused)?;
            // `joined` charges the concatenation, so a batch held below
            // shares its allocations as it shares the captured ones.
            let mut held = captured.clone();
            held.extend(crate::scribe::memory::allocations(physical.columns()));
            held.sort_unstable();
            held.dedup();
            (physical, held)
        };
        let workspace = self.query.new_empty();
        let hold = |batches: &[RecordBatch]| {
            workspace
                .try_resize(crate::scribe::memory::unshared_beyond(
                    batches,
                    held.clone(),
                ))
                .map_err(refused)
        };
        let batch = if let Some((requirements, adapted)) = &self.requirements {
            let Some((batch, evaluated)) = adapted.evaluate(
                requirements,
                physical,
                &statistics,
                |physical| source.logical_batch(&self.schema, &self.projection, physical),
                |physical, column| source.logical_column(&self.projection, physical, column),
                hold,
            )?
            else {
                return Ok(None);
            };
            statistics = evaluated;
            batch
        } else {
            if let Some(kept) = self
                .predicate
                .as_ref()
                .filter(|_| self.shredded(batch))
                .and_then(|predicate| {
                    datafusion::physical_plan::filter::batch_filter(&physical, predicate).ok()
                })
            {
                if kept.num_rows() == 0 {
                    return Ok(None);
                }
                hold(std::slice::from_ref(&kept))?;
                if kept.num_rows() != physical.num_rows() {
                    statistics = Arc::new(Statistics::clone(&statistics).to_inexact());
                }
                physical = kept;
            }
            source.logical_batch(&self.schema, &self.projection, &physical)?
        };
        // The workspaces are gone once the output exists, so the query takes
        // over whatever allocations the output kept from them.
        drop(workspace);
        drop(joined);
        self.query
            .try_grow(crate::scribe::memory::unshared_beyond(
                std::slice::from_ref(&batch),
                captured,
            ))
            .map_err(refused)?;
        Ok(Some((batch, statistics)))
    }
}

/// One captured memory batch a live read retained, evaluated only when its
/// consumer asks for it.
///
/// Cloning shares the prepared source; the batch's rows are never copied
/// until [`Self::evaluate`] runs, and each evaluation works from the exact
/// captured snapshot, never from the memtable's current state.
#[derive(Debug, Clone)]
pub(crate) struct LiveBatch {
    /// The prepared read of the source holding the batch.
    source: Arc<PreparedSource>,
    /// The append run holding the batch.
    run: usize,
    /// The batch's position in `run`.
    at: usize,
    /// The batch's bounds projected to the required fields.
    bounds: Arc<Statistics>,
    /// The bounds of the rows evaluation emits, inexact when it may drop rows.
    statistics: Arc<Statistics>,
}

impl LiveBatch {
    /// Returns the bounds of the rows [`Self::evaluate`] emits, column for
    /// column with its output; inexact when evaluation may drop rows.
    pub(crate) fn statistics(&self) -> &Arc<Statistics> {
        &self.statistics
    }

    /// Returns the rows the captured batch holds before evaluation.
    pub(crate) fn rows(&self) -> usize {
        self.source.source.runs[self.run].batches[self.at].num_rows()
    }

    /// Whether [`Self::evaluate_joined`] can evaluate `other` together with
    /// this batch: both are batches of one prepared read and append run, and
    /// both store the read's columns in its physical layout, so their
    /// physical projections concatenate.
    pub(crate) fn joins(&self, other: &Self) -> bool {
        let stores_like = |batch: &Self| {
            stores_like(
                &self.source.source.runs[batch.run].batches[batch.at],
                &self.source.projection,
                &self.source.physical,
            )
        };
        Arc::ptr_eq(&self.source, &other.source)
            && self.run == other.run
            && stores_like(self)
            && stores_like(other)
    }

    /// Evaluates `batches`, each joining the first (see [`Self::joins`]), as
    /// one: their rows, in order, filtered, projected, and reconstructed in
    /// one pass, or `None` when no row is kept or `batches` is empty. A lone
    /// batch evaluates in whatever layout it stores.
    ///
    /// # Errors
    ///
    /// Returns an internal error when one of several batches does not join
    /// the first, or
    /// [`Self::evaluate`]'s error.
    pub(crate) fn evaluate_joined(batches: &[Self]) -> Result<Option<RecordBatch>, ScribeError> {
        let Some(first) = batches.first() else {
            return Ok(None);
        };
        if batches.len() > 1 && !batches.iter().all(|batch| first.joins(batch)) {
            return Err(ScribeError::Internal {
                detail: "live-tail batches evaluated together do not join".to_owned(),
            });
        }
        let ats: Vec<usize> = batches.iter().map(|batch| batch.at).collect();
        Ok(first
            .source
            .evaluate(first.run, &ats, Arc::clone(&first.bounds))?
            .map(|(batch, _)| batch))
    }

    /// Filters, projects, and reconstructs the batch now, returning its rows
    /// in the read's output columns, or `None` when no row is kept.
    ///
    /// # Errors
    ///
    /// Returns an internal error when evaluation fails or the query's pool
    /// refuses what it allocates (see [`PreparedSource::evaluate`]).
    #[cfg(test)]
    pub(crate) fn evaluate(&self) -> Result<Option<RecordBatch>, ScribeError> {
        Ok(self
            .source
            .evaluate(self.run, &[self.at], Arc::clone(&self.bounds))?
            .map(|(batch, _)| batch))
    }

    /// Evaluates the batch as a [`ReadableBatch`] carrying its evaluated
    /// bounds, or `None` when no row is kept.
    ///
    /// # Errors
    ///
    /// Returns [`Self::evaluate`]'s error.
    #[cfg(test)]
    pub(crate) fn readable(&self) -> Result<Option<ReadableBatch>, ScribeError> {
        let source = &self.source.source;
        Ok(self
            .source
            .evaluate(self.run, &[self.at], Arc::clone(&self.bounds))?
            .map(|(batch, statistics)| ReadableBatch {
                partition_day: source.seal_key.partition.time(),
                wal_lsn_max: source.runs[self.run].wal_lsns[self.at],
                batch,
                statistics,
                generation: source.generation,
            }))
    }
}

/// Counts `batch`, one captured batch a live read is about to evaluate, as
/// examined (see [`crate::scribe::profile::record_live_scan`]): all its rows,
/// before any row filter, and the byte size `recorded` holds for each column
/// `projection` reads, measured from the batch only when none was recorded.
/// A required field the batch predates reads no stored column and adds no
/// bytes. Outside a benchmark or test-support build nothing is counted, so
/// an ordinary read does no accounting.
fn count_examined(
    batch: &RecordBatch,
    recorded: Option<&Statistics>,
    projection: &[(FieldRef, Option<usize>)],
) {
    if !(wyrd_benchmark::enabled() || cfg!(feature = "test-support")) {
        return;
    }
    let bytes = projection
        .iter()
        .filter_map(|(_, source)| *source)
        .map(|column| {
            recorded
                .and_then(|bounds| bounds.column_statistics.get(column))
                .and_then(|bounds| bounds.byte_size.get_value().copied())
                .or_else(|| batch.column(column).to_data().get_slice_memory_size().ok())
                .unwrap_or(0) as u64
        })
        .fold(0_u64, u64::saturating_add);
    crate::scribe::profile::record_live_scan(batch.num_rows() as u64, bytes);
}

/// Returns `batch`'s columns `projection` reads, unconverted, under the names
/// of `schema`, with a projected field the batch predates filled with nulls:
/// the stored layout a capture filters before reconstructing it in `schema`.
///
/// `cached` is a schema an earlier batch's projection built; it is reused,
/// rather than rebuilt, when `batch` stores every projected column in a field
/// of the same type, nullability, and metadata.
///
/// # Panics
///
/// Never in practice: every column comes from `batch` or is built at its row
/// count, under its own field.
fn physical_projection(
    batch: &RecordBatch,
    schema: &SchemaRef,
    projection: &[(FieldRef, Option<usize>)],
    cached: Option<&SchemaRef>,
) -> RecordBatch {
    let stored = batch.schema_ref();
    let columns = projection
        .iter()
        .map(|(field, source)| match source {
            Some(column) => Arc::clone(batch.column(*column)),
            None => arrow::array::new_null_array(field.data_type(), batch.num_rows()),
        })
        .collect();
    let physical = cached
        .filter(|cached| stores_like(batch, projection, cached))
        .map_or_else(
            || {
                Arc::new(Schema::new(
                    projection
                        .iter()
                        .zip(schema.fields())
                        .map(|((_, source), named)| match source {
                            Some(column) => {
                                Arc::new(stored.field(*column).clone().with_name(named.name()))
                            }
                            None => Arc::clone(named),
                        })
                        .collect::<Vec<_>>(),
                ))
            },
            Arc::clone,
        );
    RecordBatch::try_new_with_options(
        physical,
        columns,
        &arrow::array::RecordBatchOptions::new().with_row_count(Some(batch.num_rows())),
    )
    .expect("columns taken from one batch share its row count and their own fields")
}

/// Whether `batch` stores every column `projection` reads in a field of the
/// type, nullability, and metadata of `physical`'s field for it, so its
/// [`physical_projection`] is in `physical`'s layout.
fn stores_like(
    batch: &RecordBatch,
    projection: &[(FieldRef, Option<usize>)],
    physical: &Schema,
) -> bool {
    let stored = batch.schema_ref();
    projection
        .iter()
        .zip(physical.fields())
        .all(|((_, source), field)| {
            source.is_none_or(|column| {
                let stored = stored.field(column);
                stored.data_type() == field.data_type()
                    && stored.is_nullable() == field.is_nullable()
                    && stored.metadata() == field.metadata()
            })
        })
}

/// Computes one append batch's exact row count, every column's byte size,
/// and primitive-column bounds.
///
/// This is the one producer of memtable batch statistics, at append and at
/// replay; projection and the follower carry them unchanged.
///
/// Each column's byte size is its Arrow data, sliced to the batch, as
/// [`arrow::array::ArrayData::get_slice_memory_size`] counts it: the decoded
/// bytes a scan of that column reads, independent of how many columns share
/// one received allocation. Recorded once here, it lets
/// [`crate::scan_sizing::ScanSizer::batch_bytes`] size every query by adding
/// numbers. A size Arrow cannot compute stays unknown, which sizing counts
/// as a fallback.
///
/// Only primitive columns (integers, floats, decimals, dates, times,
/// timestamps) get a minimum and maximum: they cost one vectorized pass at
/// insert, which a live read then saves on every query that can rule the
/// batch out. Other columns, and a primitive column whose bound cannot be
/// computed, stay unknown, which never prunes.
pub(crate) fn batch_statistics(batch: &RecordBatch) -> Arc<Statistics> {
    let mut statistics = Statistics::new_unknown(batch.schema_ref());
    statistics.num_rows = Precision::Exact(batch.num_rows());
    for (column, bounds) in batch
        .columns()
        .iter()
        .zip(statistics.column_statistics.iter_mut())
    {
        bounds.null_count = Precision::Exact(column.null_count());
        if let Ok(bytes) = column.to_data().get_slice_memory_size() {
            bounds.byte_size = Precision::Exact(bytes);
        }
        if !column.data_type().is_primitive() {
            continue;
        }
        let values = std::slice::from_ref(column);
        let min = MinAccumulator::try_new(column.data_type())
            .and_then(|mut min| min.update_batch(values).and_then(|()| min.evaluate()));
        let max = MaxAccumulator::try_new(column.data_type())
            .and_then(|mut max| max.update_batch(values).and_then(|()| max.evaluate()));
        if let (Ok(min), Ok(max)) = (min, max) {
            bounds.min_value = Precision::Exact(min);
            bounds.max_value = Precision::Exact(max);
        }
    }
    Arc::new(statistics)
}

/// Longest identity value, in bytes, a query-time bound holds.
///
/// Trace, span, and parent ids are at most 32 hex characters; a column holding
/// a longer value is free text, whose bounds would cost a long comparison per
/// row and rarely prune.
const IDENTITY_BOUND_BYTES: usize = 64;

/// Returns a UTF8 or fixed-size binary `column`'s minimum and maximum in one
/// pass, or `None` when it holds no non-null value, holds a value longer than
/// [`IDENTITY_BOUND_BYTES`], or has another type.
///
/// Values compare as bytes, which is `DataFusion`'s string and binary order.
fn identity_bounds(column: &dyn arrow::array::Array) -> Option<(ScalarValue, ScalarValue)> {
    use arrow::array::AsArray as _;
    fn extrema<'a, T: AsRef<[u8]> + Ord + ?Sized + 'a>(
        values: impl IntoIterator<Item = Option<&'a T>>,
    ) -> Option<(&'a T, &'a T)> {
        let mut bounds: Option<(&T, &T)> = None;
        for value in values.into_iter().flatten() {
            if value.as_ref().len() > IDENTITY_BOUND_BYTES {
                return None;
            }
            bounds = Some(bounds.map_or((value, value), |(min, max)| {
                (min.min(value), max.max(value))
            }));
        }
        bounds
    }
    let text = |(min, max): (&str, &str)| (min.to_owned(), max.to_owned());
    match column.data_type() {
        DataType::Utf8 => extrema(column.as_string::<i32>())
            .map(text)
            .map(|(min, max)| (ScalarValue::Utf8(Some(min)), ScalarValue::Utf8(Some(max)))),
        DataType::LargeUtf8 => extrema(column.as_string::<i64>())
            .map(text)
            .map(|(min, max)| {
                (
                    ScalarValue::LargeUtf8(Some(min)),
                    ScalarValue::LargeUtf8(Some(max)),
                )
            }),
        DataType::Utf8View => extrema(column.as_string_view())
            .map(text)
            .map(|(min, max)| {
                (
                    ScalarValue::Utf8View(Some(min)),
                    ScalarValue::Utf8View(Some(max)),
                )
            }),
        DataType::FixedSizeBinary(width) => {
            extrema(column.as_fixed_size_binary()).map(|(min, max)| {
                (
                    ScalarValue::FixedSizeBinary(*width, Some(min.to_vec())),
                    ScalarValue::FixedSizeBinary(*width, Some(max.to_vec())),
                )
            })
        }
        _ => None,
    }
}

/// Resolves each required field to its column in one captured schema.
///
/// A required field carrying a `PARQUET:field_id` matches the column with the
/// same id when the captured schema carries ids, so a column renamed after the
/// rows were admitted still resolves, and a column added after them resolves
/// to `None`. A field without an id selects the captured column of that name
/// unchanged, and that column must be present. An empty `required` selects
/// every captured column.
///
/// # Errors
///
/// Returns an internal error when a field without an id is absent, or when
/// two required fields resolve to the same column.
fn projection_indices(
    schema: &SchemaRef,
    required: &[FieldRef],
) -> Result<Vec<(FieldRef, Option<usize>)>, ScribeError> {
    if required.is_empty() {
        return Ok(schema
            .fields()
            .iter()
            .enumerate()
            .map(|(index, field)| (Arc::clone(field), Some(index)))
            .collect());
    }
    let field_id = |field: &FieldRef| field.metadata().get(PARQUET_FIELD_ID).cloned();
    let schema_has_ids = schema
        .fields()
        .iter()
        .any(|field| field_id(field).is_some());
    let mut projection: Vec<(FieldRef, Option<usize>)> = Vec::with_capacity(required.len());
    for field in required {
        let (target, index) = if let Some(id) = field_id(field).filter(|_| schema_has_ids) {
            (
                Arc::clone(field),
                schema
                    .fields()
                    .iter()
                    .position(|column| field_id(column).as_ref() == Some(&id)),
            )
        } else {
            let index = schema
                .index_of(field.name())
                .map_err(|_| ScribeError::Internal {
                    detail: format!(
                        "live-tail required column is not in the table schema: {}",
                        field.name()
                    ),
                })?;
            (Arc::clone(&schema.fields()[index]), Some(index))
        };
        if index.is_some() && projection.iter().any(|(_, kept)| *kept == index) {
            return Err(ScribeError::Internal {
                detail: format!("live-tail required column is duplicated: {}", field.name()),
            });
        }
        projection.push((target, index));
    }
    Ok(projection)
}

/// Returns the bytes one batch adds to the memtable's charged ownership.
///
/// This is the same measure preprocessing charged when it admitted the rows,
/// so the freeze that moves a generation from active to immutable ownership
/// transfers exactly what the insert reserved. Summing Arrow's per-column
/// allocation instead would charge a zero-copy native frame once per column and
/// break that transfer.
fn estimate_batch_bytes(batch: &RecordBatch) -> usize {
    crate::scribe::memory::retained_arrow_bytes(batch)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A pool that admits every reservation, for reads whose query memory a
    /// test does not govern.
    pub(crate) fn unbounded_pool() -> Arc<dyn datafusion::execution::memory_pool::MemoryPool> {
        Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default())
    }
    use crate::catalog::TableRef;

    use crate::namespaces::BifrostNamespace;
    use crate::scribe::wal::WalLsn;
    use arrow::array::Int64Array;
    use arrow::datatypes::{DataType, Field, Schema};

    use std::sync::Arc;
    use std::sync::Barrier;

    fn make_test_batch(num_rows: usize) -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let array = Int64Array::from(vec![1i64; num_rows]);
        RecordBatch::try_new(schema, vec![Arc::new(array)]).expect("batch")
    }

    /// A required field resolves by field id across a rename, an added field
    /// resolves to no column, and an id-less field selects by name unchanged.
    ///
    /// # Panics
    ///
    /// Panics when a field resolves to the wrong column or a duplicate is
    /// accepted.
    #[test]
    fn projection_indices_resolve_by_field_id() {
        let with_id = |name: &str, id: &str| {
            Arc::new(
                Field::new(name, DataType::Utf8, true)
                    .with_metadata([(PARQUET_FIELD_ID.to_owned(), id.to_owned())]),
            )
        };
        let captured: SchemaRef = Arc::new(Schema::new(vec![
            with_id("id", "1"),
            with_id("customer", "2"),
        ]));
        let required = [with_id("client", "2"), with_id("note", "3")];

        let projection = projection_indices(&captured, &required).expect("projection");

        assert_eq!(
            projection
                .iter()
                .map(|(field, index)| (field.name().as_str(), *index))
                .collect::<Vec<_>>(),
            [("client", Some(1)), ("note", None)]
        );
        let by_name = projection_indices(
            &captured,
            &[Arc::new(Field::new("id", DataType::Null, true))],
        )
        .expect("named projection");
        assert_eq!(by_name[0].0.data_type(), &DataType::Utf8);
        assert!(projection_indices(&captured, &[with_id("a", "2"), with_id("b", "2")]).is_err());
    }

    /// A learned generation serves covered Variant paths from its typed
    /// leaves: a scalar projection, a filter-only count, null and mixed-type
    /// paths, `IN`, nested and list paths, and repeated or reordered outputs
    /// return the same values as the canonical generation of the same rows
    /// without reconstructing a shredded column, while whole-root output
    /// reconstructs the complete logical value.
    ///
    /// Each read covers a learned and a canonical generation of identical
    /// documents, so both batches must agree with the expected values, and
    /// the learned batch's reconstruction count is observed directly.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot learn or shred its layout, a read
    /// fails, a value or schema differs, or a covered path reconstructs.
    #[test]
    fn covered_variant_paths_avoid_unrelated_reconstruction() {
        use arrow::array::{Array as _, AsArray as _};
        use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};

        let documents = [
            Some(r#"{"region":"eu-west","nested":{"k":"a"},"tags":["x","y"]}"#),
            Some(r#"{"region":"us-east","nested":{"k":"b"},"tags":["z"]}"#),
            Some(r#"{"region":"eu-west","extra":true,"nested":{"k":"c"},"tags":[]}"#),
            Some(r#"{"nested":{},"tags":["w"]}"#),
            None,
            Some(r#"{"region":7,"nested":{"k":"d"},"tags":["v"]}"#),
        ];
        let text: arrow::array::ArrayRef =
            Arc::new(arrow::array::StringArray::from(documents.to_vec()));
        let attrs: arrow::array::ArrayRef = parquet_variant_compute::json_to_variant(&text)
            .expect("valid JSON")
            .into();
        let attrs = arrow::compute::cast(&attrs, &wyrd_types::variant::variant_storage_type())
            .expect("Variant storage casts to the stored shape");
        let rows = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("value", DataType::Int64, false),
                wyrd_types::variant::variant_field("attrs", true),
            ])),
            vec![Arc::new(Int64Array::from_iter_values(0..6)), attrs],
        )
        .expect("logical rows");
        let logical = rows.schema();

        let learned_key = make_test_seal_key();
        let canonical_key = SealKey::new(
            learned_key.tenant,
            learned_key.table.clone(),
            crate::test_support::day_partition(2026, 7, 15),
        );
        let resources = crate::resources::ScribeResources::for_test();
        let mut sampler = iceberg::writer::file_writer::variant_shredding::VariantSampler::new(
            &logical,
            crate::parquet::writer_properties::BIFROST_VARIANT_SHREDDING,
            0,
            &[rows.num_rows()],
        );
        sampler
            .offer(&rows, &vec![0; rows.num_rows()], 0)
            .expect("sample offer");
        resources.variant_layouts().install(
            &resources,
            (
                learned_key.tenant,
                learned_key.table.clone(),
                learned_key.table_version,
            ),
            Arc::clone(&logical),
            sampler.layout(),
        );
        let layout = resources
            .variant_layouts()
            .get(
                learned_key.tenant,
                &learned_key.table,
                learned_key.table_version,
            )
            .expect("the sample shreds `attrs`");
        let memtable = Memtable::new();
        memtable
            .insert_with_layout(
                &learned_key,
                make_test_meta(1),
                layout.shred(&rows).expect("shredded rows"),
                Some(layout),
            )
            .expect("learned insert");
        memtable
            .insert(&canonical_key, make_test_meta(2), rows.clone())
            .expect("canonical insert");
        let capture = LiveCapture::take([&memtable], learned_key.tenant, &learned_key.table, None)
            .expect("locks")
            .expect("no registry to wait on");
        let partitions = learned_key.partition.time()..=canonical_key.partition.time();

        let context = datafusion::prelude::SessionContext::new();
        let df_schema =
            datafusion::common::DFSchema::try_from(Arc::clone(&logical)).expect("logical schema");
        let plan = |sql: &str| {
            context
                .create_physical_expr(
                    context
                        .parse_sql_expr(sql, &df_schema)
                        .expect("expression parses"),
                    &df_schema,
                )
                .expect("expression plans")
        };
        // Reads both generations and returns each batch with the shredded
        // columns the read reconstructed.
        let read = |filter: Option<&str>, outputs: &[(&str, &str)]| {
            let requirements = ReadRequirements {
                filter: filter.map(plan),
                outputs: ProjectionExprs::new(
                    outputs
                        .iter()
                        .map(|(sql, alias)| ProjectionExpr::new(plan(sql), *alias)),
                ),
            };
            let before = variant_reconstructions_for_test();
            let read = capture
                .read(
                    &partitions,
                    logical.fields(),
                    None,
                    Some(&requirements),
                    &unbounded_pool(),
                )
                .expect("capture read");
            let batches = read
                .evaluated()
                .expect("batches evaluate")
                .into_iter()
                .map(|readable| readable.batch)
                .collect::<Vec<_>>();
            assert_eq!(batches.len(), 2, "one batch per generation");
            (batches, variant_reconstructions_for_test() - before)
        };
        let texts = |batch: &RecordBatch, column: usize| {
            batch
                .column(column)
                .as_string::<i32>()
                .iter()
                .map(|value| value.map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let values = |batch: &RecordBatch, column: usize| {
            batch
                .column(column)
                .as_primitive::<arrow::datatypes::Int64Type>()
                .values()
                .to_vec()
        };
        let owned = |values: &[Option<&str>]| {
            values
                .iter()
                .map(|value| value.map(str::to_owned))
                .collect::<Vec<_>>()
        };

        let (batches, reconstructed) = read(None, &[("attrs ->> 'region'", "r")]);
        for batch in &batches {
            assert_eq!(batch.schema().field(0).name(), "r");
            assert_eq!(batch.schema().field(0).data_type(), &DataType::Utf8);
            assert_eq!(
                texts(batch, 0),
                owned(&[
                    Some("eu-west"),
                    Some("us-east"),
                    Some("eu-west"),
                    None,
                    None,
                    Some("7"),
                ])
            );
        }
        assert_eq!(reconstructed, 0, "a scalar path reads its leaf");

        let (batches, reconstructed) = read(Some("attrs ->> 'region' = 'eu-west'"), &[]);
        for batch in &batches {
            assert_eq!(batch.num_columns(), 0, "a filter-only input is not output");
            assert_eq!(batch.num_rows(), 2, "the count keeps its cardinality");
        }
        assert_eq!(reconstructed, 0, "a filter-only count reads its leaf");

        let (batches, reconstructed) = read(
            Some("attrs ->> 'region' IS NULL"),
            &[("value", "v"), ("attrs ->> 'region'", "r"), ("value", "v")],
        );
        for batch in &batches {
            let names = batch
                .schema()
                .fields()
                .iter()
                .map(|field| field.name().clone())
                .collect::<Vec<_>>();
            assert_eq!(
                names,
                ["v", "r", "v"],
                "outputs keep their order and repeats"
            );
            assert_eq!(values(batch, 0), [3, 4]);
            assert_eq!(texts(batch, 1), owned(&[None, None]));
            assert_eq!(values(batch, 2), [3, 4]);
        }
        assert_eq!(reconstructed, 0, "a null test reads its leaf");

        let (batches, reconstructed) = read(
            Some("attrs ->> 'region' IN ('us-east', '7')"),
            &[
                ("variant_get_text(attrs, 'nested', 'k')", "k"),
                ("variant_get_text(attrs, 'tags', 0)", "tag"),
            ],
        );
        for batch in &batches {
            assert_eq!(texts(batch, 0), owned(&[Some("b"), Some("d")]));
            assert_eq!(texts(batch, 1), owned(&[Some("z"), Some("v")]));
        }
        assert_eq!(reconstructed, 0, "nested, list, and IN paths read leaves");

        let (batches, reconstructed) = read(Some("attrs IS NOT NULL"), &[("attrs", "attrs")]);
        for batch in &batches {
            let attrs = batch.column(0);
            assert_eq!(
                attrs.data_type(),
                &wyrd_types::variant::variant_storage_type(),
                "a whole root is its complete logical value"
            );
            let json = parquet_variant_compute::variant_to_json(attrs).expect("Variant JSON");
            let parsed = json
                .iter()
                .map(|value| {
                    serde_json::from_str::<serde_json::Value>(value.expect("non-null"))
                        .expect("JSON")
                })
                .collect::<Vec<_>>();
            let expected = documents
                .iter()
                .flatten()
                .map(|document| serde_json::from_str::<serde_json::Value>(document).expect("JSON"))
                .collect::<Vec<_>>();
            assert_eq!(parsed, expected, "residual fields survive");
        }
        assert_eq!(reconstructed, 1, "only the learned whole root reconstructs");
    }

    /// A capture read prunes its memory batches by the query's predicate,
    /// planned over the required fields, before projecting them: a batch
    /// whose bounds exclude the key is never returned, the matching one is,
    /// and every batch is kept without a predicate.
    ///
    /// # Panics
    ///
    /// Panics when the capture cannot be taken or read, the excluded batch is
    /// kept, or the matching batch is dropped.
    #[test]
    fn capture_read_prunes_batches_before_projecting() {
        let memtable = Memtable::new();
        let key = make_test_seal_key();
        memtable
            .insert(&key, make_test_meta(1), make_test_batch(2))
            .expect("generation insert");
        memtable.freeze(&key).expect("frozen generation");
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let matching = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![50_i64]))],
        )
        .expect("matching batch");
        memtable
            .insert(&key, make_test_meta(2), matching)
            .expect("active insert");
        let pruning = crate::scan_sizing::BatchPruning::try_new(
            &schema,
            Arc::new(datafusion::physical_expr::expressions::BinaryExpr::new(
                datafusion::physical_expr::expressions::col("id", &schema).expect("id column"),
                datafusion::logical_expr::Operator::Eq,
                datafusion::physical_expr::expressions::lit(50_i64),
            )),
        )
        .expect("pruning plans");
        let capture = LiveCapture::take([&memtable], key.tenant, &key.table, None)
            .expect("locks")
            .expect("no registry to wait on");
        let partitions = key.partition.time()..=key.partition.time();
        let lsns = |pruning| {
            let mut lsns = capture
                .read(
                    &partitions,
                    schema.fields(),
                    pruning,
                    None,
                    &unbounded_pool(),
                )
                .expect("capture read")
                .evaluated()
                .expect("batches evaluate")
                .iter()
                .map(|batch| batch.wal_lsn_max.as_u64())
                .collect::<Vec<_>>();
            lsns.sort_unstable();
            lsns
        };

        assert_eq!(lsns(Some(&pruning)), vec![2]);
        assert_eq!(lsns(None), vec![1, 2]);
    }

    /// A capture read prunes on each batch's recorded bounds before building
    /// projected bounds, so only the batch the predicate may match pays for
    /// its projected statistics, and the read returns exactly that batch.
    ///
    /// # Panics
    ///
    /// Panics when the capture cannot be taken or read, the wrong batches are
    /// returned, or projected bounds are built for a pruned batch.
    #[test]
    fn capture_read_projects_bounds_only_for_batches_recorded_bounds_keep() {
        let memtable = Memtable::new();
        let key = make_test_seal_key();
        let written = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("payload", DataType::Int64, false),
        ]));
        for (lsn, id) in [(1, 10_i64), (2, 50), (3, 90)] {
            let batch = RecordBatch::try_new(
                Arc::clone(&written),
                vec![
                    Arc::new(Int64Array::from(vec![id])),
                    Arc::new(Int64Array::from(vec![id])),
                ],
            )
            .expect("batch");
            memtable
                .insert(&key, make_test_meta(lsn), batch)
                .expect("insert");
        }
        let required = Arc::new(Schema::new(vec![written.field(0).clone()]));
        let pruning = crate::scan_sizing::BatchPruning::try_new(
            &required,
            Arc::new(datafusion::physical_expr::expressions::BinaryExpr::new(
                datafusion::physical_expr::expressions::col("id", &required).expect("id column"),
                datafusion::logical_expr::Operator::Eq,
                datafusion::physical_expr::expressions::lit(50_i64),
            )),
        )
        .expect("pruning plans");
        let capture = LiveCapture::take([&memtable], key.tenant, &key.table, None)
            .expect("locks")
            .expect("no registry to wait on");
        let partitions = key.partition.time()..=key.partition.time();
        PROJECTED_BOUNDS.with(|built| built.set(0));

        let batches = capture
            .read(
                &partitions,
                required.fields(),
                Some(&pruning),
                None,
                &unbounded_pool(),
            )
            .expect("capture read")
            .evaluated()
            .expect("batches evaluate");

        let lsns: Vec<u64> = batches
            .iter()
            .map(|batch| batch.wal_lsn_max.as_u64())
            .collect();
        assert_eq!(lsns, vec![2]);
        assert_eq!(PROJECTED_BOUNDS.with(std::cell::Cell::get), 1);
    }

    /// A batch storing its projected columns as the first batch did reuses
    /// that batch's physical schema; one storing a column in another type
    /// gets a schema of its own.
    ///
    /// # Panics
    ///
    /// Panics when the schema is rebuilt for a matching batch or reused for
    /// a differing one.
    #[test]
    fn physical_projection_reuses_a_matching_schema_only() {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, true)]));
        let projection = vec![(Arc::clone(schema.fields().first().expect("field")), Some(0))];
        let batch = |data_type: DataType| {
            let column =
                arrow::compute::cast(&Int64Array::from(vec![1_i64]), &data_type).expect("casts");
            RecordBatch::try_new(
                Arc::new(Schema::new(vec![Field::new("stored", data_type, true)])),
                vec![column],
            )
            .expect("batch")
        };
        let first = physical_projection(&batch(DataType::Int64), &schema, &projection, None);
        let cached = first.schema();

        let same =
            physical_projection(&batch(DataType::Int64), &schema, &projection, Some(&cached));
        let other =
            physical_projection(&batch(DataType::Utf8), &schema, &projection, Some(&cached));

        assert!(Arc::ptr_eq(&same.schema(), &cached));
        assert!(!Arc::ptr_eq(&other.schema(), &cached));
        assert_eq!(other.schema().field(0).name(), "id");
        assert_eq!(other.schema().field(0).data_type(), &DataType::Utf8);
    }

    /// Appends of one source and run join, and evaluate together as one
    /// batch holding every row in the order given, examining each row once;
    /// an append of another generation joins none of them, evaluates alone,
    /// and is refused in a group with them.
    ///
    /// # Panics
    ///
    /// Panics when the joins differ, the joined rows differ from the appends'
    /// rows, a row is examined other than once, the lone batch does not
    /// evaluate, or the mixed group evaluates.
    #[test]
    fn appends_of_one_run_evaluate_joined_as_one_batch() {
        use arrow::array::AsArray as _;

        let memtable = Memtable::new();
        let key = make_test_seal_key();
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let insert = |lsn: u64, ids: Vec<i64>| {
            let batch =
                RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(Int64Array::from(ids))])
                    .expect("batch");
            memtable
                .insert(&key, make_test_meta(lsn), batch)
                .expect("insert");
        };
        insert(1, vec![0]);
        memtable.freeze(&key).expect("older generation");
        insert(2, vec![1, 2]);
        insert(3, vec![3]);
        insert(4, vec![4, 5]);
        let capture = LiveCapture::take([&memtable], key.tenant, &key.table, None)
            .expect("locks")
            .expect("no registry to wait on");
        let partitions = key.partition.time()..=key.partition.time();
        let read = capture
            .read(&partitions, schema.fields(), None, None, &unbounded_pool())
            .expect("capture read");
        let lsn = |batch: &LiveBatch| {
            batch
                .readable()
                .expect("evaluates")
                .expect("rows")
                .wal_lsn_max
                .as_u64()
        };
        let (older, current): (Vec<&LiveBatch>, Vec<&LiveBatch>) =
            read.batches.iter().partition(|batch| lsn(batch) == 1);
        let current: Vec<LiveBatch> = current.into_iter().cloned().collect();

        assert!(current.iter().all(|batch| current[0].joins(batch)));
        assert!(!current.iter().any(|batch| older[0].joins(batch)));
        let before = live_scan_for_test().0;
        let joined = LiveBatch::evaluate_joined(&current)
            .expect("evaluates")
            .expect("rows");
        assert_eq!(live_scan_for_test().0 - before, 5);
        assert_eq!(
            joined
                .column(0)
                .as_primitive::<arrow::datatypes::Int64Type>()
                .values(),
            &[1, 2, 3, 4, 5]
        );
        let alone = LiveBatch::evaluate_joined(&[older[0].clone()])
            .expect("a lone batch evaluates")
            .expect("rows");
        assert_eq!(alone.num_rows(), 1);
        assert!(LiveBatch::evaluate_joined(&[current[0].clone(), older[0].clone()]).is_err());
    }

    /// Identity bounds are each column's byte-ordered extremes, skipping
    /// nulls, and unknown for a column holding no value or an over-long one.
    ///
    /// # Panics
    ///
    /// Panics when a bound differs from the expected extreme or is known
    /// where it must be unknown.
    #[test]
    fn identity_bounds_skip_nulls_and_refuse_over_long_values() {
        let text = arrow::array::StringArray::from(vec![Some("t2"), None, Some("t1"), Some("t3")]);
        assert_eq!(
            identity_bounds(&text),
            Some((ScalarValue::from("t1"), ScalarValue::from("t3")))
        );
        let view = arrow::array::StringViewArray::from(vec!["b", "a"]);
        assert_eq!(
            identity_bounds(&view),
            Some((
                ScalarValue::Utf8View(Some("a".to_owned())),
                ScalarValue::Utf8View(Some("b".to_owned()))
            ))
        );
        let ids =
            arrow::array::FixedSizeBinaryArray::try_from_iter([[2_u8; 8], [1; 8]].into_iter())
                .expect("ids");
        assert_eq!(
            identity_bounds(&ids),
            Some((
                ScalarValue::FixedSizeBinary(8, Some(vec![1; 8])),
                ScalarValue::FixedSizeBinary(8, Some(vec![2; 8]))
            ))
        );
        let long = "m".repeat(IDENTITY_BOUND_BYTES + 1);
        let body = arrow::array::StringArray::from(vec!["a", long.as_str(), "z"]);
        assert_eq!(
            identity_bounds(&body),
            None,
            "an over-long value leaves the column unknown"
        );
        let empty = arrow::array::StringArray::from(vec![None::<&str>]);
        assert_eq!(
            identity_bounds(&empty),
            None,
            "an all-null column has no extremes"
        );
    }

    /// Catalog identity, time and child-match predicates prune memory
    /// batches by their recorded bounds, and only where the bounds are known
    /// to describe the column read.
    ///
    /// Columns carry field ids, as catalog tables do. An older generation
    /// predates `parent_id`, so its unknown bounds keep it
    /// for a parent lookup. `IS NULL` keeps exactly the batch holding nulls.
    /// Reading `id` cast to `Utf8View` adapts the column, so its bounds are
    /// unknown and nothing is pruned.
    ///
    /// # Panics
    ///
    /// Panics when a batch that can match is pruned, or one that cannot is
    /// kept where its bounds are known.
    #[test]
    fn identity_time_and_child_predicates_prune_only_by_known_bounds() {
        use datafusion::common::ScalarValue;
        use datafusion::logical_expr::Operator;
        use datafusion::physical_expr::PhysicalExpr;
        use datafusion::physical_expr::expressions::{BinaryExpr, IsNullExpr, col, lit};

        let memtable = Memtable::new();
        let key = make_test_seal_key();
        let with_id = |field: Field, id: &str| {
            field.with_metadata([(PARQUET_FIELD_ID.to_owned(), id.to_owned())])
        };
        let id = with_id(Field::new("id", DataType::Utf8, true), "1");
        let time = with_id(Field::new("time", DataType::Int64, false), "2");
        let parent = with_id(
            Field::new("parent_id", DataType::FixedSizeBinary(8), true),
            "3",
        );
        let older = Arc::new(Schema::new(vec![id.clone(), time.clone()]));
        let current = Arc::new(Schema::new(vec![id.clone(), time.clone(), parent.clone()]));
        let row = |lsn: u64, id: Option<&str>, at: i64, parent_id: Option<u8>| {
            let mut columns: Vec<arrow::array::ArrayRef> = vec![
                Arc::new(arrow::array::StringArray::from(vec![id])),
                Arc::new(Int64Array::from(vec![at])),
            ];
            let schema = match parent_id {
                Some(byte) => {
                    columns.push(Arc::new(
                        arrow::array::FixedSizeBinaryArray::try_from_iter(std::iter::once(
                            [byte; 8],
                        ))
                        .expect("parent ids"),
                    ));
                    Arc::clone(&current)
                }
                None => Arc::clone(&older),
            };
            let batch = RecordBatch::try_new(schema, columns).expect("row batch");
            memtable
                .insert(&key, make_test_meta(lsn), batch)
                .expect("insert");
        };
        row(1, Some("m1"), 40, None);
        memtable.freeze(&key).expect("older generation");
        row(2, Some("a1"), 10, Some(1));
        row(3, Some("m1"), 20, Some(2));
        row(4, None, 30, Some(3));

        let partitions = key.partition.time()..=key.partition.time();
        let capture = LiveCapture::take([&memtable], key.tenant, &key.table, None)
            .expect("locks")
            .expect("no registry to wait on");
        let kept = |schema: &SchemaRef, predicate: Arc<dyn PhysicalExpr>| {
            let pruning = crate::scan_sizing::BatchPruning::try_new(schema, predicate)
                .expect("pruning plans");
            let mut lsns = capture
                .read(
                    &partitions,
                    schema.fields(),
                    Some(&pruning),
                    None,
                    &unbounded_pool(),
                )
                .expect("capture read")
                .evaluated()
                .expect("batches evaluate")
                .iter()
                .map(|batch| batch.wal_lsn_max.as_u64())
                .collect::<Vec<_>>();
            lsns.sort_unstable();
            lsns
        };
        let and = |left, right| -> Arc<dyn PhysicalExpr> {
            Arc::new(BinaryExpr::new(left, Operator::And, right))
        };
        let compare = |schema: &SchemaRef, name: &str, operator, value: ScalarValue| {
            Arc::new(BinaryExpr::new(
                col(name, schema).expect("column"),
                operator,
                lit(value),
            )) as Arc<dyn PhysicalExpr>
        };

        assert_eq!(
            kept(
                &current,
                and(
                    compare(&current, "id", Operator::Eq, ScalarValue::from("m1")),
                    compare(
                        &current,
                        "time",
                        Operator::GtEq,
                        ScalarValue::Int64(Some(15))
                    ),
                ),
            ),
            vec![1, 3],
            "an id and time lookup keeps only the batches that can match"
        );
        assert_eq!(
            kept(
                &current,
                compare(
                    &current,
                    "parent_id",
                    Operator::Eq,
                    ScalarValue::FixedSizeBinary(8, Some(vec![1; 8])),
                ),
            ),
            vec![1, 2],
            "a child lookup keeps the match and the batch whose bounds are unknown"
        );
        assert_eq!(
            kept(
                &current,
                Arc::new(IsNullExpr::new(col("id", &current).expect("id column"))),
            ),
            vec![4],
            "IS NULL keeps exactly the batch holding a null id"
        );
        let adapted = Arc::new(Schema::new(vec![with_id(
            Field::new("id", DataType::Utf8View, true),
            "1",
        )]));
        assert_eq!(
            kept(
                &adapted,
                compare(
                    &adapted,
                    "id",
                    Operator::Eq,
                    ScalarValue::Utf8View(Some("m1".to_owned())),
                ),
            ),
            vec![1, 2, 3, 4],
            "a cast column's bounds are unknown, so nothing is pruned"
        );
    }

    /// A live read counts the rows and decoded bytes of exactly the captured
    /// batches it examines: a batch its bounds prune adds nothing, and a kept
    /// batch adds its rows before any row filter and the recorded Arrow bytes
    /// of the columns it reads.
    ///
    /// # Panics
    ///
    /// Panics when the capture cannot be read or the counted rows or bytes
    /// differ from the examined batches'.
    #[test]
    fn capture_read_counts_the_rows_and_bytes_it_examines() {
        let memtable = Memtable::new();
        let key = make_test_seal_key();
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("unread", DataType::Int64, false),
        ]));
        let batch = |ids: Vec<i64>| {
            let unread = Int64Array::from(vec![0_i64; ids.len()]);
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(Int64Array::from(ids)), Arc::new(unread)],
            )
            .expect("fixture batch")
        };
        memtable
            .insert(&key, make_test_meta(1), batch(vec![1, 2]))
            .expect("first insert");
        memtable
            .insert(&key, make_test_meta(2), batch(vec![50]))
            .expect("second insert");
        let required = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let pruning = crate::scan_sizing::BatchPruning::try_new(
            &required,
            Arc::new(datafusion::physical_expr::expressions::BinaryExpr::new(
                datafusion::physical_expr::expressions::col("id", &required).expect("id column"),
                datafusion::logical_expr::Operator::Eq,
                datafusion::physical_expr::expressions::lit(50_i64),
            )),
        )
        .expect("pruning plans");
        let capture = LiveCapture::take([&memtable], key.tenant, &key.table, None)
            .expect("locks")
            .expect("no registry to wait on");
        let partitions = key.partition.time()..=key.partition.time();
        let examined = |pruning| {
            let before = live_scan_for_test();
            capture
                .read(
                    &partitions,
                    required.fields(),
                    pruning,
                    None,
                    &unbounded_pool(),
                )
                .expect("capture read")
                .evaluated()
                .expect("batches evaluate");
            let after = live_scan_for_test();
            (after.0 - before.0, after.1 - before.1)
        };

        assert_eq!(examined(Some(&pruning)), (1, 8), "only the kept batch");
        assert_eq!(examined(None), (3, 24), "every batch, `id` alone");
    }

    /// A capture shares a bucket's sealed runs and a generation's batches by
    /// reference and copies only the bucket's unsealed tail; every read and
    /// freeze keeps each append's rows paired with its WAL position, in order.
    ///
    /// Each append's single `id` row equals its LSN, so a reordered or
    /// misaligned batch is caught. The bucket is captured at exactly one full
    /// run (no tail), then again after more appends span two sealed runs and
    /// a tail; the earlier capture keeps its rows. Pruning keeps exactly the
    /// batches whose bounds match across a run boundary, and freezing shares
    /// one concatenated generation with all its bounds.
    ///
    /// # Panics
    ///
    /// Panics when a capture copies a sealed run or a frozen generation, or a
    /// read, prune, or freeze loses, reorders, or misaligns an append.
    #[test]
    fn captures_share_sealed_runs_and_frozen_generations() {
        use arrow::array::Array as _;

        let memtable = Memtable::new();
        let key = make_test_seal_key();
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let insert = |lsns: std::ops::RangeInclusive<u64>| {
            for lsn in lsns {
                let value = i64::try_from(lsn).expect("lsn value");
                let batch = RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![Arc::new(Int64Array::from(vec![value]))],
                )
                .expect("valued batch");
                memtable
                    .insert(&key, make_test_meta(lsn), batch)
                    .expect("active insert");
            }
        };
        let partitions = key.partition.time()..=key.partition.time();
        let lsns = |capture: &LiveCapture, pruning| -> Vec<u64> {
            capture
                .read(
                    &partitions,
                    schema.fields(),
                    pruning,
                    None,
                    &unbounded_pool(),
                )
                .expect("capture read")
                .evaluated()
                .expect("batches evaluate")
                .iter()
                .map(|readable| {
                    let lsn = readable.wal_lsn_max.as_u64();
                    let ids = readable
                        .batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .expect("id column");
                    assert_eq!(ids.len(), 1);
                    assert_eq!(
                        u64::try_from(ids.value(0)).ok(),
                        Some(lsn),
                        "rows follow their LSN"
                    );
                    lsn
                })
                .collect()
        };
        let take = || {
            LiveCapture::take([&memtable], key.tenant, &key.table, None)
                .expect("locks")
                .expect("no registry to wait on")
        };
        let shares_sealed = |capture: &LiveCapture, sealed: usize| {
            let writable = memtable.writable.read().expect("writable lock");
            let bucket = &writable[&key];
            assert_eq!(bucket.runs.len(), sealed);
            for (captured, owned) in capture.memory[0].runs.iter().zip(&bucket.runs) {
                assert!(Arc::ptr_eq(&captured.batches, &owned.batches));
                assert!(Arc::ptr_eq(&captured.statistics, &owned.statistics));
                assert!(Arc::ptr_eq(&captured.wal_lsns, &owned.wal_lsns));
            }
        };
        let full = u64::try_from(APPEND_RUN_LEN).expect("run length");
        let total = 2 * full + 2;

        insert(1..=full);
        let exact = take();
        assert_eq!(exact.memory[0].runs.len(), 1, "a full run leaves no tail");
        shares_sealed(&exact, 1);
        assert_eq!(lsns(&exact, None), (1..=full).collect::<Vec<_>>());

        insert(full + 1..=total);
        let active = take();
        assert_eq!(
            active.memory[0].runs.len(),
            3,
            "two sealed runs and the tail"
        );
        shares_sealed(&active, 2);
        assert_eq!(active.memory[0].runs[2].batches.len(), 2);
        assert_eq!(lsns(&active, None), (1..=total).collect::<Vec<_>>());
        assert_eq!(
            lsns(&exact, None),
            (1..=full).collect::<Vec<_>>(),
            "an earlier capture keeps its rows"
        );

        let bound = |operator, value: u64| {
            Arc::new(datafusion::physical_expr::expressions::BinaryExpr::new(
                datafusion::physical_expr::expressions::col("id", &schema).expect("id column"),
                operator,
                datafusion::physical_expr::expressions::lit(
                    i64::try_from(value).expect("bound value"),
                ),
            ))
        };
        let pruning = crate::scan_sizing::BatchPruning::try_new(
            &schema,
            Arc::new(datafusion::physical_expr::expressions::BinaryExpr::new(
                bound(datafusion::logical_expr::Operator::GtEq, full - 2),
                datafusion::logical_expr::Operator::And,
                bound(datafusion::logical_expr::Operator::LtEq, full + 3),
            )),
        )
        .expect("pruning plans");
        assert_eq!(
            lsns(&active, Some(&pruning)),
            (full - 2..=full + 3).collect::<Vec<_>>(),
            "pruning keeps exactly the matching batches across the run boundary"
        );

        let frozen = memtable.freeze(&key).expect("freeze");
        let appended = usize::try_from(total).expect("append count");
        assert_eq!(frozen.batches.len(), appended);
        assert_eq!(frozen.statistics.len(), appended);
        let captured = take();
        assert!(Arc::ptr_eq(
            &captured.memory[0].runs[0].batches,
            &frozen.batches
        ));
        assert_eq!(lsns(&captured, None), (1..=total).collect::<Vec<_>>());
        assert_eq!(
            lsns(&captured, Some(&pruning)),
            (full - 2..=full + 3).collect::<Vec<_>>()
        );
        assert_eq!(lsns(&active, None), (1..=total).collect::<Vec<_>>());
        assert_eq!(lsns(&exact, None), (1..=full).collect::<Vec<_>>());
    }

    /// A capture read that projects every written column, in order and
    /// uncast, shares each batch's recorded bounds instead of copying them,
    /// and a narrower projection copies only its columns' bounds. Either read
    /// sizes its batch list exactly to the captured batches.
    ///
    /// # Panics
    ///
    /// Panics when the capture cannot be taken or read, or the whole read
    /// does not share the recorded bounds.
    #[test]
    fn whole_schema_capture_read_shares_recorded_bounds() {
        let memtable = Memtable::new();
        let key = make_test_seal_key();
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("other", DataType::Int64, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1_i64])),
                Arc::new(Int64Array::from(vec![2_i64])),
            ],
        )
        .expect("two-column batch");
        memtable
            .insert(&key, make_test_meta(1), batch)
            .expect("active insert");
        let capture = LiveCapture::take([&memtable], key.tenant, &key.table, None)
            .expect("locks")
            .expect("no registry to wait on");
        let partitions = key.partition.time()..=key.partition.time();
        let recorded = Arc::clone(&capture.memory[0].runs[0].statistics[0]);
        let read = |fields: &[FieldRef]| {
            let mut batches = capture
                .read(&partitions, fields, None, None, &unbounded_pool())
                .expect("capture read")
                .batches;
            assert_eq!(batches.capacity(), 1, "the batch list is sized once");
            batches.remove(0).statistics
        };

        assert!(Arc::ptr_eq(&read(schema.fields()), &recorded));
        let narrow = read(&schema.fields()[..1]);
        assert!(!Arc::ptr_eq(&narrow, &recorded));
        assert_eq!(narrow.column_statistics.len(), 1);
    }

    /// An append batch's bounds are exact for a primitive column and unknown
    /// for any other, so a string predicate never prunes on a guess.
    ///
    /// # Panics
    ///
    /// Panics when a bound or the row count differs from the batch.
    #[test]
    fn batch_statistics_bound_primitive_columns_only() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![7, 3, 9])),
                Arc::new(arrow::array::StringArray::from(vec!["a", "b", "c"])),
            ],
        )
        .expect("bounds fixture batch");

        let statistics = batch_statistics(&batch);

        let id = &statistics.column_statistics[0];
        let payload = &statistics.column_statistics[1];
        assert_eq!(statistics.num_rows, Precision::Exact(3));
        assert_eq!(
            id.min_value,
            Precision::Exact(datafusion::common::ScalarValue::Int64(Some(3)))
        );
        assert_eq!(
            id.max_value,
            Precision::Exact(datafusion::common::ScalarValue::Int64(Some(9)))
        );
        assert_eq!(payload.min_value, Precision::Absent);
        assert_eq!(payload.null_count, Precision::Exact(0));
    }

    /// Buffers a live read computes for its query are reserved from the
    /// querying session's core-backed pool as each batch is produced, and
    /// nowhere else.
    ///
    /// Over a Scribe-and-Oracle root, the Scribe follower's own execution
    /// pool reserves exactly the allocations a computed `value + 1` output
    /// does not share with its captured batches; the root attributes those
    /// bytes to the Oracle holder alone, and the Scribe holder never moves. A
    /// bare `value` output shares the captured buffers, so it reserves less
    /// than one copy of them. Dropping the read returns every byte. Under a
    /// ceiling that admits the first batch's output but not the second's,
    /// opening succeeds, evaluating fails, and neither pool nor root keeps
    /// anything once the read drops.
    ///
    /// A partial `value % 2 = 0` filter copies each batch's survivors into a
    /// workspace the read charges while it holds them: a zero-column count
    /// returns exact row counts, peaks above one copy and keeps nothing; a
    /// bare `value` output keeps the copies, peaks at exactly what it keeps,
    /// so the handoff charges each allocation once; and a ceiling below one
    /// copy refuses the count without residue.
    ///
    /// # Panics
    /// Panics when a fixture cannot be built, or a reservation, peak, the
    /// root's attribution or a refusal differs from the above.
    #[test]
    fn computed_live_outputs_respect_query_memory_budget() {
        use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};

        /// Rows in each captured batch.
        const ROWS: i64 = 1024;
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let key = make_test_seal_key();
        let memtable = Memtable::new();
        for (lsn, start) in [(1, 0), (2, ROWS), (3, 2 * ROWS)] {
            memtable
                .insert(
                    &key,
                    make_test_meta(lsn),
                    RecordBatch::try_new(
                        Arc::clone(&schema),
                        vec![Arc::new(Int64Array::from_iter_values(start..start + ROWS))],
                    )
                    .expect("rows"),
                )
                .expect("insert");
        }
        let capture = LiveCapture::take([&memtable], key.tenant, &key.table, None)
            .expect("locks")
            .expect("no registry to wait on");
        let partitions = key.partition.time()..=key.partition.time();
        let roles = crate::resources::BifrostRuntimeResources::composed_for_test(
            768 * 1024 * 1024,
            512 * 1024 * 1024,
            [
                crate::resources::BifrostRole::Scribe,
                crate::resources::BifrostRole::Oracle,
            ],
        );
        let scribe = roles.scribe().expect("Scribe capability");
        let held = || {
            let snapshot = scribe.memory_snapshot();
            (snapshot.oracle_total_bytes, snapshot.scribe_total_bytes)
        };
        let (_, scribe_before) = held();
        let context = datafusion::prelude::SessionContext::new();
        let df_schema =
            datafusion::common::DFSchema::try_from(Arc::clone(&schema)).expect("schema");
        let plan = |sql: &str| {
            context
                .create_physical_expr(
                    context.parse_sql_expr(sql, &df_schema).expect("parses"),
                    &df_schema,
                )
                .expect("plans")
        };
        let requirements = |sql: &str| ReadRequirements {
            filter: None,
            outputs: ProjectionExprs::new([ProjectionExpr::new(plan(sql), "out")]),
        };
        let column_bytes = 3 * usize::try_from(ROWS).expect("rows fit") * size_of::<i64>();
        let execution = scribe
            .follower_execution(crate::resources::ORACLE_PARTITION_MEMORY_BYTES)
            .expect("follower execution");
        let pool = execution.memory_pool();

        let computed = capture
            .read(
                &partitions,
                schema.fields(),
                None,
                Some(&requirements("value + 1")),
                pool,
            )
            .expect("a fitting computed read");
        let fresh = crate::scribe::memory::unshared_arrow_bytes(
            &computed
                .evaluated()
                .expect("batches evaluate")
                .iter()
                .map(|readable| readable.batch.clone())
                .collect::<Vec<_>>(),
            &[],
        );
        assert!(fresh >= column_bytes, "the computed column is new memory");
        assert_eq!(pool.reserved(), fresh, "exactly the computed allocations");
        assert_eq!(held(), (fresh, scribe_before), "attributed to Oracle only");
        drop(computed);
        assert_eq!(pool.reserved(), 0, "dropping the read releases it");
        assert_eq!(held(), (0, scribe_before));

        let bare = capture
            .read(
                &partitions,
                schema.fields(),
                None,
                Some(&requirements("value")),
                pool,
            )
            .expect("a bare read");
        assert!(
            pool.reserved() < column_bytes,
            "shared captured buffers are not charged again"
        );
        assert_eq!(held(), (pool.reserved(), scribe_before));
        drop(bare);
        assert_eq!(held(), (0, scribe_before));

        let one_batch = fresh / 3;
        let tight = scribe
            .follower_execution(one_batch + one_batch / 2)
            .expect("follower execution");
        assert!(
            capture
                .read(
                    &partitions,
                    schema.fields(),
                    None,
                    Some(&requirements("value + 1")),
                    tight.memory_pool(),
                )
                .expect("opening reserves nothing")
                .evaluated()
                .is_err(),
            "growth beyond the ceiling refuses the evaluation"
        );
        assert_eq!(tight.memory_pool().reserved(), 0, "no residue in the pool");
        assert_eq!(held(), (0, scribe_before), "no residue at the root");

        // An even-value filter keeps half of every batch, so evaluating it
        // copies the survivors into a batch the read holds while it derives
        // the outputs.
        let even = |outputs: &[&str]| ReadRequirements {
            filter: Some(plan("value % 2 = 0")),
            outputs: ProjectionExprs::new(
                outputs
                    .iter()
                    .map(|sql| ProjectionExpr::new(plan(sql), *sql)),
            ),
        };
        let survivors = usize::try_from(ROWS / 2).expect("rows fit") * size_of::<i64>();
        let count = PeakPool::over(pool);
        let counted = capture
            .read(
                &partitions,
                schema.fields(),
                None,
                Some(&even(&[])),
                &count.pool(),
            )
            .expect("a fitting filtered count");
        assert_eq!(
            counted
                .evaluated()
                .expect("batches evaluate")
                .iter()
                .map(|readable| (readable.batch.num_columns(), readable.batch.num_rows()))
                .collect::<Vec<_>>(),
            vec![(0, 512); 3],
            "exact surviving rows with no output columns"
        );
        assert!(
            count.peak() >= survivors,
            "the copied survivors are charged while held"
        );
        assert_eq!(pool.reserved(), 0, "a count retains no output buffers");
        drop(counted);
        assert_eq!(held(), (0, scribe_before));

        let kept = PeakPool::over(pool);
        let survived = capture
            .read(
                &partitions,
                schema.fields(),
                None,
                Some(&even(&["value"])),
                &kept.pool(),
            )
            .expect("a fitting filtered read");
        let retained = crate::scribe::memory::unshared_arrow_bytes(
            &survived
                .evaluated()
                .expect("batches evaluate")
                .iter()
                .map(|readable| readable.batch.clone())
                .collect::<Vec<_>>(),
            &[],
        );
        assert!(retained >= 3 * survivors, "the survivors are copies");
        assert_eq!(pool.reserved(), retained, "each survivor once");
        assert_eq!(
            kept.peak(),
            retained,
            "workspace hands its survivors to the output without a double charge"
        );
        assert_eq!(held(), (retained, scribe_before));
        drop(survived);
        assert_eq!(held(), (0, scribe_before));

        let starved = scribe
            .follower_execution(survivors / 2)
            .expect("follower execution");
        assert!(
            capture
                .read(
                    &partitions,
                    schema.fields(),
                    None,
                    Some(&even(&[])),
                    starved.memory_pool(),
                )
                .expect("opening reserves nothing")
                .evaluated()
                .is_err(),
            "filter workspace beyond the ceiling refuses the count"
        );
        assert_eq!(
            starved.memory_pool().reserved(),
            0,
            "no residue in the pool"
        );
        assert_eq!(held(), (0, scribe_before), "no residue at the root");
    }

    /// A pass-through view of a real pool that records the most it held
    /// after any growth, so a test can see a reservation released before the
    /// read returns.
    #[derive(Debug)]
    struct PeakPool {
        /// The pool every call reaches.
        inner: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
        /// The largest `inner.reserved()` seen after a growth.
        peak: std::sync::atomic::AtomicUsize,
    }

    impl PeakPool {
        /// Wraps `inner`, which keeps owning every byte.
        fn over(inner: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>) -> Arc<Self> {
            Arc::new(Self {
                inner: Arc::clone(inner),
                peak: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        /// This view as the pool a read reserves from.
        fn pool(self: &Arc<Self>) -> Arc<dyn datafusion::execution::memory_pool::MemoryPool> {
            Arc::clone(self) as _
        }

        /// The largest reservation `inner` held after any growth.
        fn peak(&self) -> usize {
            self.peak.load(std::sync::atomic::Ordering::Relaxed)
        }

        /// Records `inner`'s current reservation if it is the largest yet.
        fn record(&self) {
            self.peak
                .fetch_max(self.inner.reserved(), std::sync::atomic::Ordering::Relaxed);
        }
    }

    impl std::fmt::Display for PeakPool {
        /// Names the view after the pool it wraps.
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(formatter, "peak({})", self.inner)
        }
    }

    impl datafusion::execution::memory_pool::MemoryPool for PeakPool {
        /// Names this view.
        fn name(&self) -> &'static str {
            "peak"
        }

        /// Registers `consumer` with the wrapped pool.
        fn register(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
            self.inner.register(consumer);
        }

        /// Unregisters `consumer` from the wrapped pool.
        fn unregister(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
            self.inner.unregister(consumer);
        }

        /// Grows the wrapped pool, then records the peak.
        fn grow(
            &self,
            reservation: &datafusion::execution::memory_pool::MemoryReservation,
            additional: usize,
        ) {
            self.inner.grow(reservation, additional);
            self.record();
        }

        /// Shrinks the wrapped pool.
        fn shrink(
            &self,
            reservation: &datafusion::execution::memory_pool::MemoryReservation,
            shrink: usize,
        ) {
            self.inner.shrink(reservation, shrink);
        }

        /// Tries to grow the wrapped pool, recording the peak on success.
        ///
        /// # Errors
        ///
        /// Returns the wrapped pool's refusal unchanged.
        fn try_grow(
            &self,
            reservation: &datafusion::execution::memory_pool::MemoryReservation,
            additional: usize,
        ) -> datafusion::error::Result<()> {
            self.inner.try_grow(reservation, additional)?;
            self.record();
            Ok(())
        }

        /// The wrapped pool's reservation.
        fn reserved(&self) -> usize {
            self.inner.reserved()
        }

        /// The wrapped pool's limit.
        fn memory_limit(&self) -> datafusion::execution::memory_pool::MemoryLimit {
            self.inner.memory_limit()
        }
    }

    fn make_test_meta(lsn: u64) -> ScribeAppendMeta {
        ScribeAppendMeta {
            batch_id: [0u8; 16],
            schema_fingerprint: [0; 32],
            data_digest: [0; 16],
            data_len: 0,
            payload_digest: [0; 16],
            payload_len: 0,
            slice_index: 0,
            slice_count: 1,
            rows_accepted: 100,
            wal_lsn_min: WalLsn::new(lsn),
            wal_lsn_max: WalLsn::new(lsn),
            seal_key: "test".to_string(),
        }
    }

    fn make_test_seal_key() -> SealKey {
        SealKey::new(
            crate::test_support::tenant(),
            TableRef::new(BifrostNamespace::Bifrost, "events"),
            crate::test_support::day_partition(2026, 7, 14),
        )
    }

    /// Automatic rotation snapshots every non-empty key in stable order and
    /// leaves the active generation empty for the incoming unit.
    #[test]
    fn automatic_rotation_swaps_all_keys_before_incoming_unit() {
        let memtable = Memtable::new();
        let first = make_test_seal_key();
        let second = SealKey::new(
            first.tenant,
            TableRef::new(BifrostNamespace::Bifrost, "spans"),
            first.partition.clone(),
        );
        memtable
            .insert(&first, make_test_meta(1), make_test_batch(1))
            .expect("first active member");
        memtable
            .insert(&second, make_test_meta(2), make_test_batch(1))
            .expect("second active member");

        let frozen = memtable
            .freeze_all_nonempty()
            .expect("atomic all-key freeze");
        assert_eq!(frozen.len(), 2);
        assert!(
            frozen
                .windows(2)
                .all(|pair| pair[0].seal_key.to_string() < pair[1].seal_key.to_string())
        );
        assert_eq!(memtable.stats().expect("cohort stats").writable_buckets, 0);
        assert_eq!(
            memtable
                .stats()
                .expect("cohort stats")
                .immutable_generations,
            2
        );
        memtable
            .insert(&first, make_test_meta(3), make_test_batch(1))
            .expect("incoming unit enters fresh generation");
        assert_eq!(memtable.row_count(&first).expect("fresh active rows"), 1);
        assert_eq!(
            memtable.row_count(&second).expect("old key stays frozen"),
            0
        );
    }

    /// Proves a rotation cohort snapshots every non-empty active key exactly once.
    ///
    /// Empty buckets are excluded, while every populated key is returned in the
    /// stable cohort and removed from the active generation before new ingress.
    #[test]
    fn cohort_snapshot_contains_every_nonempty_seal_key() {
        let memtable = Memtable::new();
        let first = make_test_seal_key();
        let second = SealKey::new(
            first.tenant,
            TableRef::new(BifrostNamespace::Bifrost, "metrics"),
            first.partition.clone(),
        );
        let empty = SealKey::new(
            first.tenant,
            TableRef::new(BifrostNamespace::Bifrost, "empty"),
            first.partition.clone(),
        );
        for (key, lsn) in [(&first, 1), (&second, 2)] {
            memtable
                .insert(key, make_test_meta(lsn), make_test_batch(1))
                .expect("populate cohort member");
        }
        memtable.writable.write().expect("writable lock").insert(
            empty.clone(),
            MemtableBucket::new(empty, make_test_batch(1).schema()),
        );

        let cohort = memtable.freeze_all_nonempty().expect("cohort snapshot");
        let mut actual = cohort
            .iter()
            .map(|member| member.seal_key.to_string())
            .collect::<Vec<_>>();
        actual.sort();
        let mut expected = [first.to_string(), second.to_string()];
        expected.sort();
        assert_eq!(actual, expected);
        assert_eq!(cohort.len(), 2, "each populated key appears once");
        assert_eq!(
            memtable.stats().expect("post-snapshot stats").writable_rows,
            0
        );
    }

    /// A provider cut suppresses exactly the generations a durable member serves.
    ///
    /// Publication is a fact about a generation, not about a WAL interval. WAL
    /// records are numbered from one node-global counter while generations are
    /// sealed per tenant, table, partition, and shard, so a published member's
    /// bounds routinely enclose positions a still-live generation owns. The cut
    /// therefore excludes a generation only once something durable is already
    /// serving its rows, and an enclosed live generation stays readable.
    ///
    /// # Panics
    ///
    /// Panics when a live generation is dropped or a durable one is served
    /// twice.
    #[test]
    fn a_provider_cut_suppresses_only_generations_a_durable_member_serves() {
        let memtable = Memtable::new();
        let key = make_test_seal_key();
        for lsn in [1_u64, 30] {
            memtable
                .insert(&key, make_test_meta(lsn), make_test_batch(1))
                .expect("enclosing generation insert");
        }
        let enclosing = memtable.freeze(&key).expect("enclosing generation");
        for lsn in [12_u64, 20] {
            memtable
                .insert(&key, make_test_meta(lsn), make_test_batch(1))
                .expect("enclosed generation insert");
        }
        memtable.freeze(&key).expect("enclosed generation");
        memtable
            .insert(&key, make_test_meta(31), make_test_batch(1))
            .expect("active insert");
        let cut = |memtable: &Memtable| {
            memtable
                .readable_batches_for_range(
                    key.tenant,
                    &key.table,
                    key.partition.time(),
                    key.partition.time(),
                    &[],
                )
                .expect("provider cut")
                .iter()
                .map(|batch| batch.wal_lsn_max.as_u64())
                .collect::<std::collections::BTreeSet<_>>()
        };

        assert_eq!(
            cut(&memtable),
            [1_u64, 12, 20, 30, 31].into_iter().collect(),
            "nothing durable serves these rows yet, so every one of them is live"
        );

        memtable
            .complete_staged(enclosing.seal_id, staged_member(1))
            .expect("the enclosing generation is staged");

        assert_eq!(
            cut(&memtable),
            [12_u64, 20, 31].into_iter().collect(),
            "the enclosed generation owns its own rows and the enclosing member's \
             bounds are not evidence about them"
        );
    }

    /// Builds one staged-member identity standing for a published shard run.
    fn staged_member(generation: u64) -> crate::scribe::assembly::StagedMemberId {
        crate::scribe::assembly::StagedMemberId::new(0, generation)
    }

    #[test]
    fn test_freeze_promotes_to_immutable_not_drop() {
        let memtable = Memtable::new();
        let seal_key = make_test_seal_key();
        memtable
            .insert(&seal_key, make_test_meta(10), make_test_batch(2))
            .expect("insert");

        let frozen = memtable.freeze(&seal_key).expect("freeze");

        assert_eq!(frozen.row_count(), 2);
        assert_eq!(memtable.row_count(&seal_key).expect("row count"), 0);
        assert_eq!(memtable.immutable_generation_count().expect("immutable"), 1);
        assert_eq!(memtable.pending_generation_count().expect("pending"), 1);
        assert_eq!(
            memtable
                .readable_batches(crate::test_support::tenant(), &seal_key.table)
                .expect("readable")
                .len(),
            1
        );
    }

    #[test]
    fn retained_batch_lookup_covers_active_and_immutable_state() {
        let memtable = Memtable::new();
        let seal_key = make_test_seal_key();
        let batch_id = [7u8; 16];
        let mut meta = make_test_meta(10);
        meta.batch_id = batch_id;
        let identity = crate::scribe::wal::ScribeAppendPayloadIdentity {
            batch_id,
            schema_fingerprint: meta.schema_fingerprint,
            data_digest: meta.data_digest,
            data_len: meta.data_len,
            slice_index: meta.slice_index,
            slice_count: meta.slice_count,
        };
        memtable
            .insert(&seal_key, meta, make_test_batch(2))
            .expect("insert");
        assert_eq!(
            memtable
                .retained_batch_rows(&seal_key, identity,)
                .expect("active lookup"),
            Some(100)
        );
        memtable.freeze(&seal_key).expect("freeze");
        assert_eq!(
            memtable
                .retained_batch_rows(&seal_key, identity,)
                .expect("immutable lookup"),
            Some(100)
        );
        assert_eq!(
            memtable
                .retained_batch_rows(
                    &seal_key,
                    crate::scribe::wal::ScribeAppendPayloadIdentity {
                        batch_id: [8u8; 16],
                        schema_fingerprint: [0; 32],
                        data_digest: [0; 16],
                        data_len: 0,
                        slice_index: 0,
                        slice_count: 1,
                    },
                )
                .expect("missing lookup"),
            None
        );
    }

    /// One seal key retains several frozen generations, and only the ones that
    /// have not yet been staged are served from memory.
    ///
    /// The two clauses belong together: freezing must not collapse generations
    /// into one another, and a generation that reached its staged member must
    /// stop being served here, because from that point the staged source is its
    /// single authority and serving both would double its rows.
    #[test]
    fn test_multiple_frozen_generations_same_seal_key() {
        let memtable = Memtable::new();
        let seal_key = make_test_seal_key();
        memtable
            .insert(&seal_key, make_test_meta(10), make_test_batch(1))
            .expect("first insert");
        let first = memtable.freeze(&seal_key).expect("first freeze");
        memtable
            .complete_staged(first.seal_id, staged_member(10))
            .expect("first complete");

        memtable
            .insert(&seal_key, make_test_meta(20), make_test_batch(1))
            .expect("second insert");
        let second = memtable.freeze(&seal_key).expect("second freeze");

        assert_ne!(first.seal_id, second.seal_id);
        assert_eq!(memtable.immutable_generation_count().expect("immutable"), 2);
        let lsns: Vec<_> = memtable
            .readable_batches(crate::test_support::tenant(), &seal_key.table)
            .expect("readable")
            .into_iter()
            .map(|batch| batch.wal_lsn_max)
            .collect();
        assert_eq!(
            lsns,
            vec![WalLsn::new(20)],
            "a staged generation is served by its staged member, not by the retained Arrow copy"
        );
    }

    /// Verifies that a committed generation retires on the first sweep after commit,
    /// and that its empty bucket is also removed.
    ///
    /// Retirement is immediate: `Committed` implies durably published parquet,
    /// so no grace period is required before the accounting releases.
    #[test]
    fn committed_generation_retires_at_first_sweep() {
        let memtable = Memtable::new();
        let seal_key = make_test_seal_key();
        memtable
            .insert(&seal_key, make_test_meta(10), make_test_batch(1))
            .expect("insert");
        let frozen = memtable.freeze(&seal_key).expect("freeze");
        memtable
            .complete_staged(frozen.seal_id, staged_member(10))
            .expect("complete");

        assert_eq!(
            memtable.sweep_once().expect("first sweep").len(),
            1,
            "committed generation retires at the first sweep"
        );
        assert_eq!(memtable.immutable_generation_count().expect("immutable"), 0);
        assert_eq!(
            memtable.stats().expect("retired stats").immutable_buckets,
            0
        );
    }

    /// Verifies that a frozen generation in `PendingCommit` state never retires,
    /// even when a sweep runs. Retirement is gated on `Committed`, which requires
    /// the SQL transaction to have committed durably.
    #[test]
    fn pending_generations_never_retire() {
        let memtable = Memtable::new();
        let seal_key = make_test_seal_key();
        memtable
            .insert(&seal_key, make_test_meta(10), make_test_batch(1))
            .expect("insert");
        memtable.freeze(&seal_key).expect("freeze");
        assert!(
            memtable.sweep_once().expect("sweep").is_empty(),
            "PendingCommit generation must not retire before SQL commit"
        );
        assert_eq!(memtable.immutable_generation_count().expect("immutable"), 1);
    }

    #[test]
    fn row_count_does_not_trigger_generation_rotation() {
        let memtable = Memtable::new();
        let seal_key = make_test_seal_key();

        // Insert 60k rows in 6 batches of 10k each
        for i in 0..6 {
            let batch = make_test_batch(10_000);
            memtable
                .insert(&seal_key, make_test_meta(i), batch)
                .expect("insert");
        }

        assert!(!memtable.should_seal(&seal_key).expect("should_seal"));
        assert_eq!(memtable.row_count(&seal_key).expect("row_count"), 60_000);
    }

    /// Proves only a non-empty bucket crossing the target requests a pre-insert seal.
    #[test]
    fn would_cross_rotation_bounds_generation() {
        let incoming = make_test_batch(2);
        let incoming_bytes = estimate_batch_bytes(&incoming);
        let memtable = Memtable::new_with_rotation(incoming_bytes + 1);
        let seal_key = make_test_seal_key();

        assert!(
            !memtable
                .would_cross_rotation(&seal_key, &make_test_batch(100))
                .expect("absent bucket")
        );
        memtable
            .insert(&seal_key, make_test_meta(1), make_test_batch(1))
            .expect("seed bucket");
        {
            let mut buckets = memtable.writable.write().expect("writable lock");
            buckets
                .get_mut(&seal_key)
                .expect("seed bucket")
                .bytes_accumulated = memtable.rotation_bytes - 1;
        }
        assert!(
            memtable
                .would_cross_rotation(&seal_key, &incoming)
                .expect("crossing bucket")
        );

        let empty_key = SealKey::new(
            seal_key.tenant,
            seal_key.table.clone(),
            crate::test_support::day_partition(2026, 7, 16),
        );
        memtable.writable.write().expect("writable lock").insert(
            empty_key.clone(),
            MemtableBucket::new(empty_key.clone(), incoming.schema()),
        );
        assert!(
            !memtable
                .would_cross_rotation(&empty_key, &make_test_batch(100))
                .expect("empty oversized bucket")
        );
    }

    /// Expired bucket discovery feeds the complete non-empty memtable freeze primitive.
    ///
    /// # Panics
    ///
    /// Panics if age discovery misses the expired key or the complete freeze
    /// omits a younger peer. Owner WAL and clock behavior is proved in `shards`.
    #[test]
    fn expired_bucket_discovery_feeds_complete_nonempty_freeze() {
        let memtable = Memtable::new();
        let seal_key = make_test_seal_key();

        let batch = make_test_batch(1);
        memtable
            .insert(&seal_key, make_test_meta(0), batch)
            .expect("insert");

        let mut buckets = memtable.writable.write().expect("writable lock");
        buckets.get_mut(&seal_key).expect("bucket").first_insert_at = Instant::now()
            .checked_sub(ACTIVE_GENERATION_MAX_AGE)
            .expect("test clock supports age offset");
        drop(buckets);

        assert!(
            memtable.should_seal(&seal_key).expect("should_seal"),
            "600s active age triggers rotation"
        );
        let second = SealKey::new(
            seal_key.tenant,
            TableRef::new(BifrostNamespace::Bifrost, "age_peer"),
            seal_key.partition,
        );
        memtable
            .insert(&second, make_test_meta(1), make_test_batch(1))
            .expect("younger peer");
        let frozen = memtable
            .freeze_all_nonempty()
            .expect("whole-shard age swap");
        assert_eq!(frozen.len(), 2, "age rotation includes the younger peer");
        assert_eq!(
            memtable.stats().expect("post-age stats").writable_buckets,
            0
        );
    }

    /// Test-only retirement reports only bytes from generations it removed.
    ///
    /// A `PendingCommit` generation is ineligible and is excluded from the sweep.
    /// Only the `Committed` generation's bytes are returned and released.
    #[test]
    fn retirement_bytes_exclude_pending_commit_generations() {
        let memtable = Memtable::new();
        let seal_key = make_test_seal_key();

        // First generation: committed and immediately retirement-eligible.
        memtable
            .insert(&seal_key, make_test_meta(10), make_test_batch(1))
            .expect("first insert");
        let first = memtable.freeze(&seal_key).expect("first freeze");
        memtable
            .complete_staged(first.seal_id, staged_member(10))
            .expect("first complete");
        let first_bytes = memtable.stats().expect("first stats").immutable_bytes;

        // Second generation: still in PendingCommit — must not be retired.
        memtable
            .insert(&seal_key, make_test_meta(20), make_test_batch(1))
            .expect("second insert");
        memtable.freeze(&seal_key).expect("second freeze");
        let total_bytes = memtable.stats().expect("combined stats").immutable_bytes;

        let retired_bytes = memtable.sweep_once_for_test().expect("test retirement");
        assert_eq!(
            retired_bytes, first_bytes,
            "only the committed generation retires"
        );
        assert!(
            retired_bytes < total_bytes,
            "pending generation bytes excluded"
        );
        assert_eq!(
            memtable.stats().expect("remaining stats").immutable_bytes,
            total_bytes.saturating_sub(retired_bytes)
        );
        assert_eq!(
            memtable.immutable_generation_count().expect("remaining"),
            1,
            "pending generation remains"
        );
    }

    #[test]
    fn historical_128_mib_predicate_is_removed() {
        let memtable = Memtable::new();
        let seal_key = make_test_seal_key();

        memtable
            .insert(&seal_key, make_test_meta(0), make_test_batch(1))
            .expect("insert");

        assert!(!memtable.should_seal(&seal_key).expect("should_seal"));
    }

    #[test]
    fn inactivity_does_not_trigger_generation_rotation() {
        let memtable = Memtable::new();
        let seal_key = make_test_seal_key();

        let batch = make_test_batch(1);
        memtable
            .insert(&seal_key, make_test_meta(0), batch)
            .expect("insert");

        assert!(!memtable.should_seal(&seal_key).expect("should_seal"));
    }

    #[test]
    fn pressure_selection_prefers_largest_then_oldest_writable_buckets() {
        let memtable = Memtable::new();
        let first = make_test_seal_key();
        let second = SealKey::new(
            first.tenant,
            first.table.clone(),
            crate::test_support::day_partition(2026, 7, 15),
        );
        memtable
            .insert(&first, make_test_meta(1), make_test_batch(1))
            .expect("first insert");
        memtable
            .insert(&second, make_test_meta(2), make_test_batch(1))
            .expect("second insert");
        {
            let mut buckets = memtable.writable.write().expect("writable lock");
            buckets
                .get_mut(&first)
                .expect("first bucket")
                .bytes_accumulated = 200;
            buckets
                .get_mut(&second)
                .expect("second bucket")
                .bytes_accumulated = 100;
        }
        let selected = Memtable::select_pressure_victims(
            memtable.pressure_candidates().expect("pressure candidates"),
            150,
        );
        assert_eq!(selected, vec![first]);
    }

    /// Victim selection depends only on the aggregated candidate set, never on
    /// how a seal-key's buckets were partitioned across shards.
    ///
    /// This pins the D83 shard-count invariance: T35 batch-spread routing
    /// scatters one seal-key's buckets over 16 shards, and the pressure path
    /// flattens every shard's `pressure_candidates` before selecting. Whether
    /// the same three buckets arrive as one list or split across four shard
    /// sub-lists (one empty), the flattened selection is identical.
    #[test]
    fn pressure_selection_is_shard_count_invariant() {
        let base = make_test_seal_key();
        let candidate = |day: u32, bytes: usize| PressureCandidate {
            seal_key: SealKey::new(
                base.tenant,
                base.table.clone(),
                crate::test_support::day_partition(2026, 7, day),
            ),
            writable_bytes: bytes,
            first_insert_at: Instant::now(),
            oldest_wal_lsn: None,
        };
        let a = candidate(10, 300);
        let b = candidate(11, 200);
        let c = candidate(12, 100);
        let to_release = 450;

        let one_shard = vec![a.clone(), b.clone(), c.clone()];
        let four_shards: Vec<PressureCandidate> = vec![
            vec![a.clone()],
            Vec::new(),
            vec![b.clone(), c.clone()],
            Vec::new(),
        ]
        .into_iter()
        .flatten()
        .collect();

        assert_eq!(
            Memtable::select_pressure_victims(one_shard, to_release),
            Memtable::select_pressure_victims(four_shards, to_release),
        );
    }

    /// The configured `seal_max_age` threads through `should_seal` so the age
    /// trigger fires on the runtime value rather than the 10-minute constant.
    ///
    /// A zero max-age makes the active generation immediately age-expired, so a
    /// freshly inserted (sub-rotation) bucket seals at once — proving the value
    /// passed to [`Memtable::new_with_config`] reaches the age predicate.
    #[test]
    fn configured_seal_max_age_threads_into_age_trigger() {
        let memtable = Memtable::new_with_config(1_000_000, Duration::from_secs(0));
        let key = make_test_seal_key();
        memtable
            .insert(&key, make_test_meta(1), make_test_batch(1))
            .expect("insert");
        assert!(memtable.should_seal(&key).expect("should_seal"));
    }

    /// Every seal cause and whole-generation rotation preserve a nonzero lane.
    ///
    /// # Panics
    ///
    /// Panics when size, age, pressure, or full rotation rewrites the bound
    /// shard identity or registers a different hot-source ordinal.
    #[test]
    fn nonzero_shard_survives_size_age_pressure_and_full_rotation() {
        const SHARD: usize = 7;
        let exercise = |rotation_bytes: usize, max_age: Duration| {
            let registry = Arc::new(crate::scribe::hot_source::ScribeHotSourceRegistry::new());
            let memtable = Memtable::new_with_config(rotation_bytes, max_age)
                .with_hot_sources(SHARD, Arc::clone(&registry));
            (registry, memtable)
        };
        let key = make_test_seal_key();

        let (size_registry, size) = exercise(1, Duration::from_mins(1));
        size.insert(&key, make_test_meta(1), make_test_batch(1))
            .expect("size member inserts");
        assert!(size.should_seal(&key).expect("size predicate"));
        let size_frozen = size.freeze(&key).expect("size member freezes");
        assert_eq!(size_frozen.shard_id, SHARD);
        assert!(
            size_registry
                .authority(
                    &key,
                    crate::scribe::hot_source::GenerationOrdinal::new(
                        u16::try_from(SHARD).expect("fixture shard fits"),
                        size_frozen.seal_id,
                    ),
                )
                .expect("size authority")
                .is_some()
        );

        let (_, age) = exercise(usize::MAX, Duration::ZERO);
        age.insert(&key, make_test_meta(2), make_test_batch(1))
            .expect("age member inserts");
        assert!(age.should_seal(&key).expect("age predicate"));
        assert_eq!(
            age.freeze(&key).expect("age member freezes").shard_id,
            SHARD
        );

        let (_, pressure) = exercise(usize::MAX, Duration::from_mins(1));
        pressure
            .insert(&key, make_test_meta(3), make_test_batch(1))
            .expect("pressure member inserts");
        let victim = Memtable::select_pressure_victims(
            pressure.pressure_candidates().expect("pressure candidates"),
            1,
        )
        .pop()
        .expect("one pressure victim");
        assert_eq!(
            pressure
                .freeze(&victim)
                .expect("pressure member freezes")
                .shard_id,
            SHARD
        );

        let (_, rotation) = exercise(usize::MAX, Duration::from_mins(1));
        let peer = SealKey::new(
            key.tenant,
            TableRef::new(BifrostNamespace::Bifrost, "nonzero-peer"),
            key.partition.clone(),
        );
        for (candidate, lsn) in [(&key, 4), (&peer, 5)] {
            rotation
                .insert(candidate, make_test_meta(lsn), make_test_batch(1))
                .expect("rotation member inserts");
        }
        let cohort = rotation.freeze_all_nonempty().expect("full rotation");
        assert_eq!(cohort.len(), 2);
        assert!(cohort.iter().all(|member| member.shard_id == SHARD));
    }

    /// Two revisions of one partition can hold the same generation ordinal:
    /// recovery restores an old revision's staged member without advancing a
    /// fresh lane's counter, and the new revision's first freeze reuses the
    /// ordinal. Capture keys sources by their complete seal key, so both are
    /// selected once, and publishing one suppresses only its own memory copy.
    ///
    /// # Panics
    ///
    /// Panics when the freeze does not reuse the ordinal, a capture omits or
    /// duplicates either source, or publication suppresses the other key.
    #[test]
    fn revisions_sharing_an_ordinal_are_captured_by_full_key() {
        use crate::scribe::hot_source::{
            GenerationOrdinal, HotAuthority, RunFooters, ScribeHotSourceRegistry,
        };

        let registry = Arc::new(ScribeHotSourceRegistry::new());
        let old = make_test_seal_key();
        let new = old
            .clone()
            .with_table_version(old.table_version.next().expect("a next version"));
        let ordinal = GenerationOrdinal::new(0, 1);
        registry
            .restore_durable(
                &old,
                ordinal,
                HotAuthority::StagedRun {
                    member: crate::scribe::assembly::StagedMemberId::new(0, 1),
                    runs: vec![std::path::PathBuf::from("/stage/old-run.parquet")],
                    bytes: 1_024,
                    footers: RunFooters::default(),
                    wal: (WalLsn::new(1), WalLsn::new(9)),
                },
            )
            .expect("the old revision's staged member restores");
        let memtable = Memtable::new_with_config(usize::MAX, Duration::from_mins(1))
            .with_hot_sources(0, Arc::clone(&registry));
        memtable
            .insert(&new, make_test_meta(10), make_test_batch(3))
            .expect("the new revision inserts");
        let frozen = memtable.freeze(&new).expect("the new revision freezes");
        assert_eq!(
            GenerationOrdinal::new(0, frozen.seal_id),
            ordinal,
            "the fresh lane reuses the restored ordinal"
        );

        let selected = |capture: &LiveCapture| {
            let memory: Vec<_> = capture
                .memory
                .iter()
                .map(|source| (source.seal_key.clone(), source.batch_count()))
                .collect();
            let staged: Vec<_> = capture
                .staged
                .as_ref()
                .expect("a registry capture")
                .sources()
                .iter()
                .map(|source| (source.key.clone(), source.generation))
                .collect();
            (memory, staged)
        };
        let capture = LiveCapture::take([&memtable], new.tenant, &new.table, Some(&registry))
            .expect("locks")
            .expect("no publication is unsettled");
        assert_eq!(
            selected(&capture),
            (vec![(new.clone(), 1)], vec![(old.clone(), ordinal)]),
            "the new memory rows and the old staged run are each selected once"
        );
        drop(capture);

        registry
            .begin_publication(&new, &[ordinal])
            .expect("the new generation's publication is marked");
        registry
            .advance(
                &new,
                ordinal,
                HotAuthority::Published {
                    object_keys: vec!["objects/new.parquet".to_owned()],
                },
            )
            .expect("the new generation publishes");
        let capture = LiveCapture::take([&memtable], new.tenant, &new.table, Some(&registry))
            .expect("locks")
            .expect("the publication settled");
        assert_eq!(
            selected(&capture),
            (Vec::new(), vec![(old, ordinal)]),
            "publication suppresses only its own key's memory copy"
        );
    }

    /// The age trigger fires exactly at `seal_max_age`, and size takes priority.
    ///
    /// Below `rotation_bytes` only the age trigger can fire: at `29s` the bucket
    /// is not yet expired, at the configured `30s` it seals as
    /// [`SealTriggerReason::Age`].
    #[test]
    fn age_trigger_seals_at_configured_thirty_seconds() {
        let seal_max_age = Duration::from_secs(30);
        let memtable = Memtable::new_with_config(1_000_000, seal_max_age);
        let key = make_test_seal_key();
        memtable
            .insert(&key, make_test_meta(1), make_test_batch(1))
            .expect("insert");
        let buckets = memtable.writable.write().expect("writable lock");
        let bucket = buckets.get(&key).expect("bucket");
        let opened = bucket.first_insert_at;
        assert_eq!(
            bucket.should_seal_at(opened + Duration::from_secs(29), 1_000_000, seal_max_age),
            None,
        );
        assert_eq!(
            bucket.should_seal_at(opened + seal_max_age, 1_000_000, seal_max_age),
            Some(SealTriggerReason::Age),
        );
    }

    /// Pressure victim selection accumulates keys until the low-water target is met.
    ///
    /// # Panics
    ///
    /// Panics if deterministic victim ordering cannot select enough writable
    /// bytes. Owner clock and WAL preservation is proved in `shards`.
    #[test]
    fn pressure_victim_selection_reaches_low_water_target() {
        let first = make_test_seal_key();
        let second = SealKey::new(
            first.tenant,
            first.table.clone(),
            crate::test_support::day_partition(2026, 7, 15),
        );
        let now = Instant::now();
        let selected = Memtable::select_pressure_victims(
            vec![
                PressureCandidate {
                    seal_key: first.clone(),
                    writable_bytes: 200,
                    first_insert_at: now,
                    oldest_wal_lsn: Some(crate::scribe::wal::WalLsn::new(10)),
                },
                PressureCandidate {
                    seal_key: second.clone(),
                    writable_bytes: 100,
                    first_insert_at: now,
                    oldest_wal_lsn: Some(crate::scribe::wal::WalLsn::new(11)),
                },
            ],
            250,
        );
        assert_eq!(selected, vec![first, second]);
    }

    #[test]
    fn stale_pressure_key_is_a_noop() {
        assert!(Memtable::select_pressure_victims(Vec::new(), 1).is_empty());
    }

    #[test]
    fn memtable_freeze_produces_immutable_snapshot() {
        let memtable = Memtable::new();
        let seal_key = make_test_seal_key();

        // Insert 3 appends
        for i in 0..3 {
            let batch = make_test_batch(100);
            memtable
                .insert(&seal_key, make_test_meta(i), batch)
                .expect("insert");
        }

        // Freeze
        let frozen = memtable.freeze(&seal_key).expect("freeze");

        assert_eq!(frozen.row_count(), 300, "3 batches × 100 rows retained");
        assert_eq!(frozen.batches.len(), 3);
        assert_eq!(frozen.metas.len(), 3);
        assert_eq!(frozen.seal_key, seal_key);

        // Insert after freeze should go to a new bucket
        let batch = make_test_batch(50);
        memtable
            .insert(&seal_key, make_test_meta(10), batch)
            .expect("insert after freeze");

        assert_eq!(
            memtable.row_count(&seal_key).expect("row_count"),
            50,
            "new bucket has only the post-freeze append"
        );
    }

    #[test]
    fn snapshot_detach_is_safe_during_concurrent_append_and_flush() {
        let memtable = Arc::new(Memtable::new());
        let seal_key = make_test_seal_key();
        memtable
            .insert(&seal_key, make_test_meta(1), make_test_batch(1))
            .expect("initial insert");
        let barrier = Arc::new(Barrier::new(2));
        let freezer_memtable = Arc::clone(&memtable);
        let freezer_key = seal_key.clone();
        let freezer_barrier = Arc::clone(&barrier);
        let freezer = std::thread::spawn(move || {
            freezer_barrier.wait();
            freezer_memtable.freeze(&freezer_key)
        });
        let inserter_memtable = Arc::clone(&memtable);
        let inserter_key = seal_key.clone();
        let inserter_barrier = Arc::clone(&barrier);
        let inserter = std::thread::spawn(move || {
            inserter_barrier.wait();
            inserter_memtable.insert(&inserter_key, make_test_meta(2), make_test_batch(1))
        });

        freezer.join().expect("freeze thread").expect("freeze");
        inserter.join().expect("append thread").expect("append");
        let stats = memtable.stats().expect("stats");
        assert_eq!(stats.writable_rows + stats.immutable_rows, 2);
        assert_eq!(stats.immutable_generations, 1);
    }

    #[test]
    fn memtable_per_seal_key_isolation() {
        let memtable = Memtable::new();
        let tenant = crate::test_support::tenant();
        let table = TableRef::new(BifrostNamespace::Bifrost, "events");

        let key1 = SealKey::new(
            tenant,
            table.clone(),
            crate::test_support::day_partition(2026, 7, 14),
        );
        let key2 = SealKey::new(
            tenant,
            table,
            crate::test_support::day_partition(2026, 7, 15),
        );

        // Insert to key1
        for i in 0..3 {
            memtable
                .insert(&key1, make_test_meta(i), make_test_batch(100))
                .expect("insert key1");
        }

        // Insert to key2
        for i in 0..2 {
            memtable
                .insert(&key2, make_test_meta(i), make_test_batch(50))
                .expect("insert key2");
        }

        assert_eq!(memtable.row_count(&key1).expect("key1 count"), 300);
        assert_eq!(memtable.row_count(&key2).expect("key2 count"), 100);

        // Freeze key1
        let frozen1 = memtable.freeze(&key1).expect("freeze key1");
        assert_eq!(frozen1.row_count(), 300, "3 batches × 100 rows retained");

        // key2 untouched
        assert_eq!(
            memtable.row_count(&key2).expect("key2 count after freeze"),
            100
        );
    }
}
