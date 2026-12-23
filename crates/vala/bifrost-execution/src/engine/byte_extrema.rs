//! Governed byte-valued extrema (`MIN`/`MAX` over `Utf8`/`Binary`) for
//! [`super::RecordDesc`], [`super::t1::T1`], [`super::owner::OwnerFold`], and
//! [`super::spill::SealedSpillRun`].
//!
//! A record slot holds [`BYTES_SLOT_WORDS`] words; SQL `NULL` is the record's
//! validity bit, and a zero word knows nothing:
//! - [`REP`]: where the winner's bytes are read. Either a dictionary
//!   representative `(part_id << 32) | code` of a registered [`TextPart`], or
//!   ([`PLAIN_REP_TAG`] set) the handle of a copy held in a pool-governed
//!   [`HeldShard`].
//! - [`ORIGIN`]: the dictionary representative a held winner was copied from.
//! - [`LOSER`]: the last dictionary representative that lost to a winner of
//!   this slot. Winners only improve, so it keeps losing.
//!
//! Codes decide a comparison only between equal representatives or within one
//! dictionary proven byte-ordered when it was registered. This needs only the
//! two slots: no dictionary read, lock, or allocation. Every other comparison
//! is by bytes: it reads the candidate once and holds the winner's bytes, so a
//! winner is read from its dictionary at most once however many candidates it
//! meets. A winner that never met such a candidate stays a dictionary
//! representative until output.
use std::cmp::Ordering;
use std::collections::TryReserveError;
use std::sync::atomic::{self, AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use arrow::array::{
    ArrayRef, BinaryBuilder, BinaryViewBuilder, LargeBinaryBuilder, LargeStringBuilder,
    StringBuilder, StringViewBuilder,
};
use arrow::datatypes::DataType;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
#[cfg(test)]
use datafusion::physical_plan::metrics::Count;
use tokio_util::sync::CancellationToken;
use vortex::array::validity::Validity;

use crate::engine::topk::{CANCEL_POLL_INTERVAL, check_cancel};
use crate::fused::dictionary::countwalk::DictIdentity;
use crate::fused::distinct_exec::plan::TextPart;
use crate::resources::memory::TrackedReservation;
use crate::storage::dictionary::onpair::varbinview_bytes_at;

/// Identity-comparable handle wrapping [`Arc<ByteExtremaRegistry>`] so
/// [`super::RecordDesc`] retains `Clone + Debug + PartialEq + Eq + Hash`.
#[derive(Clone, Debug)]
pub(crate) struct ByteExtremaHandle(pub(crate) Arc<ByteExtremaRegistry>);

impl PartialEq for ByteExtremaHandle {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ByteExtremaHandle {}

impl std::hash::Hash for ByteExtremaHandle {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

impl std::ops::Deref for ByteExtremaHandle {
    type Target = ByteExtremaRegistry;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Tag bit distinguishing the handle of held bytes from a dictionary
/// `(part_id << 32) | code` representative.
pub(crate) const PLAIN_REP_TAG: u64 = 1 << 62;

/// Part-id bit marking a dictionary proven byte-ordered over its entries, so
/// that codes under one such part id compare as their values do.
const ORDERED_PART: u32 = 1 << 29;

/// Position of the shard index in a held handle; the slot index lies below.
const HELD_SHARD_SHIFT: u32 = 40;

/// Number of independently locked shards of held bytes.
const HELD_SHARDS: usize = 64;

/// Words of one byte-extremum record slot: [`REP`], [`ORIGIN`], [`LOSER`].
pub(crate) const BYTES_SLOT_WORDS: usize = 3;

/// Slot word naming the winner's bytes.
const REP: usize = 0;

/// Slot word naming the dictionary entry a held winner was copied from.
const ORIGIN: usize = 1;

/// Slot word naming the last dictionary entry that lost.
const LOSER: usize = 2;

/// Returns whether a candidate ordered `ord` against the winner replaces it.
const fn wins(ord: Ordering, is_min: bool) -> bool {
    if is_min { ord.is_lt() } else { ord.is_gt() }
}

/// Returns whether `rep` is a handle of held bytes.
const fn is_held(rep: u64) -> bool {
    (rep & PLAIN_REP_TAG) != 0
}

/// Returns the dictionary entry `slot`'s winner came from, or `0` when it came
/// from no dictionary.
fn origin(slot: &[u64]) -> u64 {
    if is_held(slot[REP]) {
        slot[ORIGIN]
    } else {
        slot[REP]
    }
}

/// Compares two dictionary representatives by code alone: equal entries, or
/// entries of one part proven byte-ordered. Returns `None` when only their
/// bytes can decide.
fn code_order(a: u64, b: u64) -> Option<Ordering> {
    let ordered = (a >> 32) == (b >> 32) && (a & (u64::from(ORDERED_PART) << 32)) != 0;
    (a != 0 && (a == b || ordered)).then(|| a.cmp(&b))
}

/// Returns whether `part` holds only non-null entries that strictly ascend in
/// byte order, without decoding anything: decoded and front-coded dictionaries
/// carry the proof their decoder made, and entries that are already views are
/// scanned up to the first descent. Every other form declines.
fn is_byte_ordered(part: &TextPart) -> bool {
    match part {
        TextPart::FlatDict(retained) => retained.flat().is_sorted,
        TextPart::FrontCoded(entry) => entry.is_strictly_byte_sorted(),
        TextPart::DirectVarBinView(values) => {
            matches!(
                values.validity(),
                Ok(Validity::NonNullable | Validity::AllValid)
            ) && (1..values.len())
                .all(|i| varbinview_bytes_at(values, i - 1) < varbinview_bytes_at(values, i))
        }
        TextPart::RawBytes { .. } => false,
    }
}

/// Returns the identity of `part`'s pinned backing, or
/// [`DictIdentity::UNBOUND`] for a form without a shared one.
fn part_identity(part: &TextPart) -> DictIdentity {
    match part {
        TextPart::FlatDict(retained) => {
            let flat = retained.flat();
            DictIdentity::backing(0, std::ptr::from_ref(flat) as usize, flat.len())
        }
        TextPart::DirectVarBinView(values) => DictIdentity::of_values(values.as_ref()),
        TextPart::FrontCoded(entry) => {
            DictIdentity::backing(2, Arc::as_ptr(entry) as usize, entry.table.len())
        }
        TextPart::RawBytes { .. } => DictIdentity::UNBOUND,
    }
}

/// One registered dictionary and what registration established about it.
struct RegisteredPart {
    /// Dictionary whose entries representatives name.
    part: TextPart,
    /// Id handed out for the part, [`ORDERED_PART`] included.
    id: u32,
    /// Identity recognising a later registration of the same dictionary.
    identity: DictIdentity,
}

/// Write-once storage of the parts sharing one power-of-two bucket.
type PartBucket = Box<[OnceLock<RegisteredPart>]>;

/// Slots of the first [`PartTable`] bucket; each later bucket doubles.
const FIRST_BUCKET: usize = 8;

/// Buckets that hold every index below [`ORDERED_PART`].
const PART_BUCKETS: usize = 26;

// ponytail: linear look-back over the newest parts; index identities by hash if
// one query ever interleaves more live dictionaries than this.
/// Newest registrations searched for an already registered dictionary.
const IDENTITY_LOOKBACK: usize = 256;

/// Append-only dictionary parts. Registration takes the lock once per span; a
/// registered part never moves, so reading one takes no lock.
struct PartTable {
    /// Doubling buckets, allocated when their first part arrives.
    buckets: [OnceLock<PartBucket>; PART_BUCKETS],
    /// Registered part count and the charge covering allocated buckets.
    admitted: Mutex<(usize, TrackedReservation)>,
}

impl PartTable {
    /// Creates an empty table charged against `pool`.
    fn new(pool: &Arc<dyn MemoryPool>) -> Self {
        let reservation = TrackedReservation::new("bifrost-byte-extrema-parts", pool);
        Self {
            buckets: [const { OnceLock::new() }; PART_BUCKETS],
            admitted: Mutex::new((0, reservation)),
        }
    }

    /// Splits part `index` into its bucket and its offset in that bucket.
    const fn locate(index: usize) -> (usize, usize) {
        let position = index + FIRST_BUCKET;
        let bucket = (position.ilog2() - FIRST_BUCKET.ilog2()) as usize;
        (bucket, position - (FIRST_BUCKET << bucket))
    }

    /// Returns the part at `index`, or `None` when none is registered there.
    fn get(&self, index: usize) -> Option<&RegisteredPart> {
        let (bucket, offset) = Self::locate(index);
        self.buckets.get(bucket)?.get()?.get(offset)?.get()
    }

    /// Locks the part count and the directory charge.
    fn admitted(&self) -> MutexGuard<'_, (usize, TrackedReservation)> {
        self.admitted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Registers `part` and returns its id: its position plus one, with
    /// [`ORDERED_PART`] set when its order is proven. A dictionary registered
    /// recently keeps the id it has, so spans sharing it compare by code; one
    /// that two workers register at once may get two ids, which compare by
    /// bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the pool or the
    /// allocator refuses a bucket, and [`DataFusionError::Execution`] once the
    /// id space is exhausted; no part is added in either case.
    fn register(&self, part: TextPart) -> DataFusionResult<u32> {
        let identity = part_identity(&part);
        if identity != DictIdentity::UNBOUND {
            let len = self.admitted().0;
            let known = (0..len)
                .rev()
                .take(IDENTITY_LOOKBACK)
                .filter_map(|index| self.get(index))
                .find(|known| known.identity == identity);
            if let Some(known) = known {
                return Ok(known.id);
            }
        }
        let order = if is_byte_ordered(&part) {
            ORDERED_PART
        } else {
            0
        };

        let mut admitted = self.admitted();
        let (len, reservation) = &mut *admitted;
        let (bucket, offset) = Self::locate(*len);
        let slots = FIRST_BUCKET << bucket;
        let (Some(bucket), Ok(position)) = (self.buckets.get(bucket), u32::try_from(*len + 1))
        else {
            return Err(DataFusionError::Execution(
                "byte extrema dictionary part count overflow".to_owned(),
            ));
        };
        if bucket.get().is_none() {
            let bytes = slots * size_of::<OnceLock<RegisteredPart>>();
            reservation.try_grow(bytes)?;
            let mut parts = Vec::new();
            if let Err(err) = parts.try_reserve_exact(slots) {
                reservation.shrink_up_to(bytes);
                return Err(refused(&err));
            }
            parts.resize_with(slots, OnceLock::new);
            bucket.get_or_init(|| parts.into_boxed_slice());
        }
        let id = position | order;
        if let Some(slot) = bucket.get().and_then(|parts| parts.get(offset)) {
            slot.get_or_init(|| RegisteredPart { part, id, identity });
            *len += 1;
        }
        Ok(id)
    }
}

/// Reports an allocator refusal as pool exhaustion.
fn refused(err: &TryReserveError) -> DataFusionError {
    DataFusionError::ResourcesExhausted(format!("byte extrema allocation failed: {err}"))
}

/// Bookkeeping bytes charged per held slot: its value header and its possible
/// free-list entry.
const PLAIN_SLOT_BYTES: usize = size_of::<Vec<u8>>() + size_of::<usize>();

/// One lock's worth of held winner bytes: values offered as plain bytes and
/// dictionary winners that were compared by bytes.
///
/// Each slot holds exactly one value. While ingest owns every handle
/// exclusively, a beaten value is overwritten or released, so retained bytes
/// track live winners rather than the history of losing values.
struct HeldShard {
    /// Bytes per slot; released slots are empty.
    values: Vec<Vec<u8>>,
    /// Released slots available for reuse, with capacity for every slot.
    free: Vec<usize>,
    /// Charge covering every value's capacity and both lists.
    reservation: TrackedReservation,
}

impl HeldShard {
    /// Admits `capacity` bytes and returns a buffer of that capacity holding
    /// `bytes`, leaving the shard unchanged on refusal.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the pool or the
    /// allocator refuses the buffer.
    fn admit_copy(&mut self, bytes: &[u8], capacity: usize) -> DataFusionResult<Vec<u8>> {
        self.reservation.try_grow(capacity)?;
        let mut owned = Vec::new();
        if let Err(err) = owned.try_reserve_exact(capacity) {
            self.reservation.shrink_up_to(capacity);
            return Err(refused(&err));
        }
        owned.extend_from_slice(bytes);
        Ok(owned)
    }

    /// Doubles the slot lists transactionally, admitting and allocating both
    /// replacement vectors before replacing `self.values` and `self.free` so a
    /// refused second allocation leaves existing storage and accounting intact.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the pool or the
    /// allocator refuses the growth; every slot and charge stays intact.
    fn grow_slots(&mut self) -> DataFusionResult<()> {
        self.grow_slots_with(Vec::try_reserve_exact, Vec::try_reserve_exact)
    }

    /// Transactionally allocates replacement slot and free-list storage via
    /// `reserve_values` and `reserve_free`, releasing the new charge on any
    /// failure without mutating existing capacity.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on arithmetic overflow,
    /// pool refusal, or allocator refusal.
    fn grow_slots_with<FV, FF>(
        &mut self,
        reserve_values: FV,
        reserve_free: FF,
    ) -> DataFusionResult<()>
    where
        FV: FnOnce(&mut Vec<Vec<u8>>, usize) -> Result<(), TryReserveError>,
        FF: FnOnce(&mut Vec<usize>, usize) -> Result<(), TryReserveError>,
    {
        let old_bytes = self
            .values
            .capacity()
            .saturating_mul(size_of::<Vec<u8>>())
            .saturating_add(self.free.capacity().saturating_mul(size_of::<usize>()));
        let capacity = self.values.len().saturating_mul(2).max(1);
        let new_bytes = capacity.checked_mul(PLAIN_SLOT_BYTES).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("byte extrema slot capacity overflow".to_owned())
        })?;
        self.reservation.try_grow(new_bytes)?;
        let mut new_values = Vec::new();
        let mut new_free = Vec::new();
        if let Err(err) = reserve_values(&mut new_values, capacity)
            .and_then(|()| reserve_free(&mut new_free, capacity))
        {
            drop(new_values);
            drop(new_free);
            self.reservation.shrink_up_to(new_bytes);
            return Err(refused(&err));
        }
        new_values.append(&mut self.values);
        new_free.append(&mut self.free);
        let old_values = std::mem::replace(&mut self.values, new_values);
        let old_free = std::mem::replace(&mut self.free, new_free);
        drop(old_values);
        drop(old_free);
        self.reservation.shrink_up_to(old_bytes);
        Ok(())
    }

    /// Stores a copy of `bytes` in a released or new slot and returns its
    /// index.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on refused admission.
    fn store(&mut self, bytes: &[u8]) -> DataFusionResult<usize> {
        if self.free.is_empty() && self.values.len() == self.values.capacity() {
            self.grow_slots()?;
        }
        let owned = self.admit_copy(bytes, bytes.len())?;
        if let Some(idx) = self.free.pop() {
            self.values[idx] = owned;
            return Ok(idx);
        }
        self.values.push(owned);
        Ok(self.values.len() - 1)
    }

    /// Borrows the value in slot `idx`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `idx` names no slot.
    fn get(&self, idx: usize) -> DataFusionResult<&[u8]> {
        self.values.get(idx).map(Vec::as_slice).ok_or_else(|| {
            DataFusionError::Internal(format!("held byte extrema index {idx} out of bounds"))
        })
    }

    /// Overwrites slot `idx` with `bytes`: in place when they fit, otherwise in
    /// a buffer at least twice as large, admitted before the old one is
    /// released.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on refused growth; the
    /// prior value stays intact.
    fn overwrite(&mut self, idx: usize, bytes: &[u8]) -> DataFusionResult<()> {
        let capacity = self.values[idx].capacity();
        if bytes.len() <= capacity {
            self.values[idx].clear();
            self.values[idx].extend_from_slice(bytes);
            return Ok(());
        }
        self.values[idx] = self.admit_copy(bytes, bytes.len().max(capacity * 2))?;
        self.reservation.shrink_up_to(capacity);
        Ok(())
    }

    /// Releases the value in slot `idx` and frees the slot.
    fn release(&mut self, idx: usize) {
        if let Some(slot) = self.values.get_mut(idx) {
            let old = std::mem::take(slot);
            self.reservation.shrink_up_to(old.capacity());
            self.free.push(idx);
        }
    }
}

/// Splits a held handle into its shard and its slot in that shard.
const fn held_at(rep: u64) -> (usize, usize) {
    let slot = rep & ((1 << HELD_SHARD_SHIFT) - 1);
    (
        (rep >> HELD_SHARD_SHIFT) as usize % HELD_SHARDS,
        slot as usize,
    )
}

/// Returns the shard the current thread stores new values in. Threads take
/// shards in turn, so concurrent workers rarely share a lock.
fn home_shard() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static HOME: usize = NEXT.fetch_add(1, atomic::Ordering::Relaxed) % HELD_SHARDS;
    }
    HOME.with(|home| *home)
}

/// Query-scoped registry folding byte extrema record slots
/// (`SlotKind::MinBytes` / `SlotKind::MaxBytes`) across workers, dictionaries,
/// plain values, and disk-spilled runs, and resolving them for output.
///
/// Ingest owns every record exclusively. After [`Self::seal`], partition
/// recovery may read a record again, so nothing a record names is overwritten
/// or released before the registry drops.
pub(crate) struct ByteExtremaRegistry {
    /// Registered dictionaries, named by the upper 32 bits of a representative.
    parts: PartTable,
    /// Held winner bytes, named by tagged handles.
    held: [Mutex<HeldShard>; HELD_SHARDS],
    /// Set once ingest completes and records become shared by owners.
    sealed: AtomicBool,
    /// Dictionary entries read since construction (for tests).
    #[cfg(test)]
    dict_reads: Count,
}

impl std::fmt::Debug for ByteExtremaRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ByteExtremaRegistry")
            .finish_non_exhaustive()
    }
}

impl ByteExtremaRegistry {
    /// Creates an empty [`ByteExtremaRegistry`] governed by `pool`.
    #[must_use]
    pub(crate) fn new(pool: &Arc<dyn MemoryPool>) -> Arc<Self> {
        let reservation = TrackedReservation::new("bifrost-byte-extrema-plain", pool);
        Arc::new(Self {
            parts: PartTable::new(pool),
            held: std::array::from_fn(|_| {
                Mutex::new(HeldShard {
                    values: Vec::new(),
                    free: Vec::new(),
                    reservation: reservation.new_empty(),
                })
            }),
            sealed: AtomicBool::new(false),
            #[cfg(test)]
            dict_reads: Count::new(),
        })
    }

    /// Registers one dictionary [`TextPart`] and returns its part id, proving
    /// once whether its codes order as its bytes do.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the pool refuses the
    /// part directory's growth and [`DataFusionError::Execution`] if the part
    /// id space is exhausted.
    pub(crate) fn register_part(&self, part: TextPart) -> DataFusionResult<u32> {
        self.parts.register(part)
    }

    /// Encodes a dictionary `(part_id, code)` into a `u64` representative word.
    #[inline]
    #[must_use]
    pub(crate) const fn pack_dict_rep(part_id: u32, code: u32) -> u64 {
        ((part_id as u64) << 32) | (code as u64)
    }

    /// Locks held shard `shard`.
    fn shard(&self, shard: usize) -> MutexGuard<'_, HeldShard> {
        self.held[shard]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Holds a copy of `bytes` and returns its handle.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on refused admission.
    fn hold(&self, bytes: &[u8]) -> DataFusionResult<u64> {
        let shard = home_shard();
        let slot = self.shard(shard).store(bytes)?;
        Ok(PLAIN_REP_TAG | ((shard as u64) << HELD_SHARD_SHIFT) | slot as u64)
    }

    /// Releases the bytes `rep` holds; a dictionary representative owns none.
    /// The caller must own `rep` exclusively.
    fn release(&self, rep: u64) {
        if is_held(rep) {
            let (shard, slot) = held_at(rep);
            self.shard(shard).release(slot);
        }
    }

    /// Compares `candidate` with the held winner `current` and returns the
    /// handle of the candidate's copy if it wins: `current` itself, overwritten,
    /// when the caller owns it exclusively, else a new one.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`], only for a candidate
    /// that wins, if its bytes cannot be held; the prior winner stays intact.
    fn offer_held(
        &self,
        current: u64,
        candidate: &[u8],
        is_min: bool,
        owned: bool,
    ) -> DataFusionResult<Option<u64>> {
        let (shard, slot) = held_at(current);
        let mut held = self.shard(shard);
        if !wins(candidate.cmp(held.get(slot)?), is_min) {
            return Ok(None);
        }
        if owned {
            held.overwrite(slot, candidate)?;
            return Ok(Some(current));
        }
        drop(held);
        self.hold(candidate).map(Some)
    }

    /// Offers non-dictionary `candidate` bytes to the extremum an open carry
    /// record holds in `current` (`None` for SQL `NULL`), and returns the
    /// representative to store when it changes.
    ///
    /// The carry must own `current` exclusively and ingest must not be sealed: a
    /// beaten winner is overwritten in place, and losing candidates are never
    /// copied.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the pool refuses the
    /// replacement, leaving the prior winner intact, and propagates
    /// representative resolution failures.
    pub(crate) fn offer_plain(
        &self,
        current: Option<u64>,
        candidate: &[u8],
        is_min: bool,
    ) -> DataFusionResult<Option<u64>> {
        let Some(current) = current else {
            return self.hold(candidate).map(Some);
        };
        let held = if is_held(current) {
            current
        } else {
            self.with_resolved_bytes(current, |bytes| self.hold(bytes))??
        };
        let winner = self.offer_held(held, candidate, is_min, true)?;
        Ok(winner.or((held != current).then_some(held)))
    }

    /// Folds the non-null extremum `src` into the non-null extremum `dst`, both
    /// slots of [`BYTES_SLOT_WORDS`] words. Ties keep `dst`.
    ///
    /// Codes decide where they can, against the winner or the remembered loser.
    /// Otherwise the bytes decide: `dst` starts holding its winner's bytes, the
    /// candidate is read once, and the beaten entry is remembered. Before
    /// [`Self::seal`] the caller must own both slots exclusively and drop `src`
    /// afterwards, since beaten bytes are overwritten or released.
    ///
    /// # Errors
    ///
    /// Propagates dictionary read failures. Before sealing, returns
    /// [`DataFusionError::ResourcesExhausted`] if the winner's bytes cannot be
    /// held, with the prior winner intact. After sealing, a refusal keeps
    /// dictionary representatives instead, so recovery needs no memory here.
    pub(crate) fn fold(&self, dst: &mut [u64], src: &[u64], is_min: bool) -> DataFusionResult<()> {
        let (cand, cand_origin) = (src[REP], origin(src));
        if cand == dst[REP] {
            return Ok(());
        }
        let sealed = self.sealed.load(atomic::Ordering::Acquire);
        let beaten = |rep| {
            if !sealed {
                self.release(rep);
            }
        };
        if let Some(ord) = code_order(cand_origin, origin(dst)) {
            if wins(ord, is_min) {
                beaten(dst[REP]);
                (dst[REP], dst[ORIGIN]) = (cand, cand_origin);
            } else {
                beaten(cand);
            }
            return Ok(());
        }
        if code_order(cand_origin, dst[LOSER]).is_some_and(|ord| !wins(ord, is_min)) {
            beaten(cand);
            return Ok(());
        }

        let mut owned = !sealed;
        if !is_held(dst[REP]) {
            match self.with_resolved_bytes(dst[REP], |bytes| self.hold(bytes))? {
                Ok(held) => {
                    (dst[REP], dst[ORIGIN]) = (held, dst[REP]);
                    owned = true;
                }
                Err(DataFusionError::ResourcesExhausted(_)) if sealed => {}
                Err(err) => return Err(err),
            }
        }
        let winner = if is_held(dst[REP]) && !is_held(cand) {
            let offer = |bytes: &[u8]| self.offer_held(dst[REP], bytes, is_min, owned);
            match self.with_resolved_bytes(cand, offer)? {
                Err(DataFusionError::ResourcesExhausted(_)) if sealed => Some(cand),
                offered => offered?,
            }
        } else {
            wins(self.compare_reps(cand, dst[REP])?, is_min).then_some(cand)
        };
        let lost = if let Some(winner) = winner {
            let lost = origin(dst);
            if winner != dst[REP] && owned {
                self.release(dst[REP]);
            }
            (dst[REP], dst[ORIGIN]) = (winner, cand_origin);
            lost
        } else {
            beaten(cand);
            cand_origin
        };
        if lost != 0 {
            dst[LOSER] = lost;
        }
        Ok(())
    }

    /// Ends the exclusive ingest phase: owners may now read a record more than
    /// once, so no value is overwritten or released until the registry drops.
    pub(crate) fn seal(&self) {
        self.sealed.store(true, atomic::Ordering::Release);
    }

    /// Returns the bytes charged for held winners (for tests).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn plain_reserved_bytes(&self) -> usize {
        (0..HELD_SHARDS)
            .map(|shard| self.shard(shard).reservation.reserved())
            .sum()
    }

    /// Returns the live counter of dictionary entries read (for tests).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn dict_reads(&self) -> &Count {
        &self.dict_reads
    }

    /// Returns the registered dictionary part `rep` names.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if no such part is registered.
    fn dict_part(&self, rep: u64) -> DataFusionResult<&TextPart> {
        let part_id = (rep >> 32) as u32 & !ORDERED_PART;
        (part_id as usize)
            .checked_sub(1)
            .and_then(|index| self.parts.get(index))
            .map(|registered| &registered.part)
            .ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "dictionary byte extrema part {part_id} out of bounds"
                ))
            })
    }

    /// Resolves `rep` into its exact byte slice and invokes `f`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `rep` is out of bounds or dictionary
    /// decoding fails.
    pub(crate) fn with_resolved_bytes<R>(
        &self,
        rep: u64,
        f: impl FnOnce(&[u8]) -> R,
    ) -> DataFusionResult<R> {
        if is_held(rep) {
            let (shard, slot) = held_at(rep);
            return Ok(f(self.shard(shard).get(slot)?));
        }
        #[cfg(test)]
        self.dict_reads.add(1);
        self.dict_part(rep)?
            .with_resolved_bytes((rep & 0xffff_ffff) as u32, |bytes| Ok(f(bytes)))
    }

    /// Returns the byte length of `rep` without decoding it.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `rep` is out of bounds.
    pub(crate) fn byte_len(&self, rep: u64) -> DataFusionResult<usize> {
        if is_held(rep) {
            let (shard, slot) = held_at(rep);
            return Ok(self.shard(shard).get(slot)?.len());
        }
        self.dict_part(rep)?.byte_len((rep & 0xffff_ffff) as u32)
    }

    /// Compares two non-null byte extrema representatives in exact SQL lexical
    /// byte order.
    ///
    /// Equal representatives and codes of one proven byte-ordered dictionary
    /// decide without a read; order is never inferred from hashes,
    /// fingerprints, or codes of different or unproven dictionaries. Two held
    /// values compare in place.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if resolving either representative fails.
    pub(crate) fn compare_reps(&self, a: u64, b: u64) -> DataFusionResult<Ordering> {
        if let Some(ord) = code_order(a, b) {
            return Ok(ord);
        }
        if is_held(a) && is_held(b) {
            let ((a_shard, a_slot), (b_shard, b_slot)) = (held_at(a), held_at(b));
            // Lock in index order so two folds cannot wait on each other.
            let low = self.shard(a_shard.min(b_shard));
            let high = (a_shard != b_shard).then(|| self.shard(a_shard.max(b_shard)));
            let high = high.as_ref().unwrap_or(&low);
            let (a_held, b_held) = if a_shard <= b_shard {
                (&low, high)
            } else {
                (high, &low)
            };
            return Ok(a_held.get(a_slot)?.cmp(b_held.get(b_slot)?));
        }
        if is_held(a) {
            let (shard, slot) = held_at(a);
            return self
                .with_resolved_bytes(b, |b_bs| Ok(self.shard(shard).get(slot)?.cmp(b_bs)))?;
        }
        if is_held(b) {
            let (shard, slot) = held_at(b);
            return self
                .with_resolved_bytes(a, |a_bs| Ok(a_bs.cmp(self.shard(shard).get(slot)?)))?;
        }
        self.with_resolved_bytes(a, |a_bs| self.with_resolved_bytes(b, |b_bs| a_bs.cmp(b_bs)))?
    }

    /// Emits a typed Arrow string or binary array (`Utf8`, `LargeUtf8`,
    /// `Utf8View`, `Binary`, `LargeBinary`, `BinaryView`) of `rows` values,
    /// reading row `i` from `rep_at(i)` (`None` for `NULL`). `payload_bytes`
    /// is the summed [`Self::byte_len`] of those values, which the caller has
    /// charged.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, invalid UTF-8 for string
    /// types, unsupported output type, or representative resolution failure.
    pub(crate) fn emit_arrow_array(
        &self,
        data_type: &DataType,
        (rows, payload_bytes): (usize, usize),
        rep_at: impl Fn(usize) -> Option<u64>,
        cancel: &CancellationToken,
    ) -> DataFusionResult<ArrayRef> {
        /// Validates `bytes` as UTF-8.
        ///
        /// # Errors
        ///
        /// Returns [`DataFusionError::Execution`] if `bytes` is not UTF-8.
        fn utf8(bytes: &[u8]) -> DataFusionResult<&str> {
            std::str::from_utf8(bytes)
                .map_err(|e| DataFusionError::Execution(format!("invalid UTF-8: {e}")))
        }
        macro_rules! emit {
            ($builder:expr, $value:expr) => {{
                let mut b = $builder;
                for row in 0..rows {
                    if row.is_multiple_of(CANCEL_POLL_INTERVAL) {
                        check_cancel(cancel)?;
                    }
                    match rep_at(row) {
                        None => b.append_null(),
                        Some(rep) => self.with_resolved_bytes(rep, |bytes| {
                            b.append_value($value(bytes)?);
                            Ok::<(), DataFusionError>(())
                        })??,
                    }
                }
                Ok(Arc::new(b.finish()))
            }};
        }
        match data_type {
            DataType::Utf8 => emit!(StringBuilder::with_capacity(rows, payload_bytes), utf8),
            DataType::LargeUtf8 => {
                emit!(LargeStringBuilder::with_capacity(rows, payload_bytes), utf8)
            }
            DataType::Utf8View => emit!(StringViewBuilder::with_capacity(rows), utf8),
            DataType::Binary => emit!(
                BinaryBuilder::with_capacity(rows, payload_bytes),
                Ok::<&[u8], DataFusionError>
            ),
            DataType::LargeBinary => {
                emit!(
                    LargeBinaryBuilder::with_capacity(rows, payload_bytes),
                    Ok::<&[u8], DataFusionError>
                )
            }
            DataType::BinaryView => emit!(
                BinaryViewBuilder::with_capacity(rows),
                Ok::<&[u8], DataFusionError>
            ),
            other => Err(DataFusionError::Plan(format!(
                "unsupported byte extrema output type: {other:?}"
            ))),
        }
    }
}

#[cfg(test)]
#[path = "byte_extrema_tests.rs"]
mod tests;
