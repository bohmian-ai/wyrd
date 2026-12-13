//! Per-worker decoded string and primitive dictionary caches.

use std::sync::Arc;

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use vortex::array::arrays::PrimitiveArray;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::mask::Mask;

use super::super::dict_eval::CacheMap;
use super::super::german_str::{
    BorrowedDict, GermanStr, SharedBorrowedDictRegistry, hash_opt_bytes,
};
use super::read::{read_prim_f64, read_prim_i64, read_prim_u64};
use crate::storage::file_cache::{RetainedFlatDict, extract_retained_flat_dict_any};

/// Lazily resolved `(GermanStr, hash)` entry for one dictionary value index.
#[derive(Clone, Copy)]
struct ResolvedDictStr {
    gstr: GermanStr,
    hash: u64,
    gstr_resolved: bool,
    hash_resolved: bool,
}

impl Default for ResolvedDictStr {
    fn default() -> Self {
        Self {
            gstr: GermanStr::NULL,
            hash: 0,
            gstr_resolved: false,
            hash_resolved: false,
        }
    }
}

/// Precomputed location of non-null empty string `""` entries in a
/// [`CachedStrDict`], computed once per dictionary on cache miss so hot
/// `FixedPlusStr` loops reduce `is_empty_str_code(code)` to a single register
/// compare (`code == empty_code`).
pub(crate) enum EmptyStrCode {
    /// No entry in this dictionary is `""`.
    None,
    /// Exactly one entry (`code`) is `""` (common case).
    Single(usize),
    /// Multiple entries are `""` (`1` = empty string, `0` = otherwise).
    Multi(Vec<u8>),
}

impl EmptyStrCode {
    /// Scans `0..len` once using `is_empty(idx)` to classify empty-string codes.
    fn scan(len: usize, is_empty: impl Fn(usize) -> bool) -> Self {
        let mut first: Option<usize> = None;
        let mut multi: Option<Vec<u8>> = None;
        for i in 0..len {
            if is_empty(i) {
                if let Some(m) = multi.as_mut() {
                    m[i] = 1;
                } else if let Some(prev) = first {
                    let mut m = vec![0u8; len];
                    m[prev] = 1;
                    m[i] = 1;
                    multi = Some(m);
                } else {
                    first = Some(i);
                }
            }
        }
        if let Some(m) = multi {
            Self::Multi(m)
        } else if let Some(c) = first {
            Self::Single(c)
        } else {
            Self::None
        }
    }

    /// Returns heap bytes owned by this classifier.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Multi(v) => v.capacity(),
            Self::None | Self::Single(_) => 0,
        }
    }

    /// Returns `true` when `idx` is a non-null empty string `""`.
    #[inline]
    fn contains(&self, idx: usize) -> bool {
        match self {
            Self::None => false,
            Self::Single(c) => idx == *c,
            Self::Multi(v) => v[idx] != 0,
        }
    }

    /// Returns `Some(empty_code)` when `is_empty(code)` reduces to a single
    /// register compare `code == empty_code` (`usize::MAX` when no empty entry
    /// exists), or `None` when multiple entries are `""`.
    #[inline]
    pub(crate) const fn fast_single_code(&self) -> Option<usize> {
        match self {
            Self::None => Some(usize::MAX),
            Self::Single(c) => Some(*c),
            Self::Multi(_) => None,
        }
    }
}

/// Cached string dictionary values (either decoded [`VarBinViewArray`] or
/// compressed [`CompressedOnPairDict`]) and lazy per-code [`GermanStr`]
/// metadata for one unwrapped dictionary values array.
pub(crate) struct CachedStrDict {
    /// Pins the source identity used by the index until eviction.
    _source: VortexArrayRef,
    /// Shared borrowed dictionary (decoded `VarBinViewArray` or compressed `OnPair`).
    pub(crate) dict: BorrowedDict,
    /// Validity mask of `dict`.
    pub(crate) validity: Mask,
    /// Slot index inside [`SharedBorrowedDictRegistry`].
    pub(crate) dict_slot: u32,
    /// Precomputed empty-string `""` code classifier.
    empty_str_code: EmptyStrCode,
    /// Lazily populated per-code `(GermanStr, hash)` table.
    lazy: Vec<ResolvedDictStr>,
    /// Released after the worker-owned buffers.
    _charge: MemoryReservation,
}

impl CachedStrDict {
    /// Resolves dictionary value `idx` lazily to `(GermanStr, hash)`.
    #[inline]
    pub(crate) fn resolve(&mut self, idx: usize, hasher: &LocalByteHasher) -> (GermanStr, u64) {
        let entry = &mut self.lazy[idx];
        if !entry.hash_resolved {
            if self.validity.value(idx) {
                let idx_u32 = u32::try_from(idx).expect("dictionary index fits in u32");
                match &self.dict {
                    BorrowedDict::Decoded(values) => {
                        let bytes = values.bytes_at(idx);
                        if !entry.gstr_resolved {
                            entry.gstr = GermanStr::from_dict_entry(bytes, self.dict_slot, idx_u32);
                            entry.gstr_resolved = true;
                        }
                        entry.hash = if let Some(hashes) = values
                            .retained_flat_dict()
                            .and_then(RetainedFlatDict::entry_hashes)
                        {
                            hashes[idx]
                        } else {
                            hash_opt_bytes(hasher, Some(bytes))
                        };
                    }
                    BorrowedDict::Compressed(comp) => {
                        let token_bytes = comp.token_bytes_at(idx);
                        if !entry.gstr_resolved {
                            entry.gstr = GermanStr::from_compressed_dict_entry(
                                token_bytes,
                                self.dict_slot,
                                idx_u32,
                            );
                            entry.gstr_resolved = true;
                        }
                        entry.hash = hash_opt_bytes(hasher, Some(token_bytes));
                    }
                    BorrowedDict::FrontCodedFingerprints(fp_entry) => {
                        let [fp_lo, fp_hi] = fp_entry.table.fingerprints[idx];
                        if !entry.gstr_resolved {
                            entry.gstr =
                                GermanStr::from_fp128_dict_entry(self.dict_slot, idx_u32, fp_hi);
                            entry.gstr_resolved = true;
                        }
                        entry.hash = fp_lo;
                    }
                }
            } else {
                entry.gstr = GermanStr::NULL;
                entry.hash = hash_opt_bytes(hasher, None);
                entry.gstr_resolved = true;
            }
            entry.hash_resolved = true;
        }
        (entry.gstr, entry.hash)
    }

    /// Returns whether dictionary entry `idx` is non-null.
    #[inline]
    pub(crate) fn is_valid(&self, idx: usize) -> bool {
        self.validity.value(idx)
    }

    /// Returns `true` when dictionary entry `idx` is a non-null empty string `""`.
    #[inline]
    pub(crate) fn is_empty_str_code(&self, idx: usize) -> bool {
        self.empty_str_code.contains(idx)
    }

    /// Returns `Some(empty_code)` when `is_empty_str_code(code)` reduces to a
    /// single register compare `code == empty_code`, or `None` when multiple
    /// entries in this dictionary are `""`.
    #[inline]
    pub(crate) const fn fast_empty_str_code(&self) -> Option<usize> {
        self.empty_str_code.fast_single_code()
    }
}

/// Cached decoded primitive dictionary values for one unwrapped dictionary array.
pub(crate) struct CachedPrimDict {
    /// Pins the source identity used by the index until eviction.
    _source: VortexArrayRef,
    /// Decoded primitive values array.
    pub(crate) values: PrimitiveArray,
    /// Validity mask of `values`.
    pub(crate) validity: Mask,
    /// Released after the primitive data and its validity.
    _charge: MemoryReservation,
}

impl CachedPrimDict {
    /// Returns whether dictionary entry `idx` is non-null.
    #[inline]
    pub(crate) fn is_valid(&self, idx: usize) -> bool {
        self.validity.value(idx)
    }

    /// Reads dictionary entry `idx` as `Option<i64>`.
    #[inline]
    pub(crate) fn get_i64(&self, idx: usize) -> Option<i64> {
        self.validity
            .value(idx)
            .then(|| read_prim_i64(&self.values, idx))
            .flatten()
    }

    /// Reads dictionary entry `idx` as `Option<u64>`.
    #[inline]
    pub(crate) fn get_u64(&self, idx: usize) -> Option<u64> {
        self.validity
            .value(idx)
            .then(|| read_prim_u64(&self.values, idx))
            .flatten()
    }

    /// Reads dictionary entry `idx` as `Option<f64>`.
    #[inline]
    pub(crate) fn get_f64(&self, idx: usize) -> Option<f64> {
        self.validity
            .value(idx)
            .then(|| read_prim_f64(&self.values, idx))
            .flatten()
    }
}

/// Worker-local dictionary index. A refused index allocation leaves the
/// admitted decode available inline until the worker changes dictionaries.
pub(crate) struct DecodedEntries<T> {
    /// Entries keyed by the address of the pinned source or canonical flat owner.
    index: CacheMap<usize, T>,
    /// Current decoded value when the optional index cannot grow.
    current: Option<(usize, T)>,
}

impl<T> Default for DecodedEntries<T> {
    /// Start without allocating any dictionary storage.
    fn default() -> Self {
        Self {
            index: CacheMap::default(),
            current: None,
        }
    }
}

impl<T> DecodedEntries<T> {
    /// Check identity without walking or reordering cold dictionaries.
    pub(crate) fn contains(&self, key: usize) -> bool {
        self.current.as_ref().is_some_and(|(k, _)| *k == key) || self.index.get(&key).is_some()
    }

    /// Borrow an existing decode, preserving its charge for the entire read.
    ///
    /// # Panics
    ///
    /// The caller must have checked membership without an intervening eviction.
    pub(crate) fn hit(&mut self, key: usize) -> &mut T {
        if let Some((k, value)) = &mut self.current
            && *k == key
        {
            return value;
        }
        self.index
            .get_mut(&key)
            .expect("worker checked dictionary membership")
    }

    /// Release the previous temporary decode before admitting another.
    pub(crate) fn forget_current(&mut self) {
        self.current = None;
    }

    /// Report the backing charge independently of the decoded payload.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.index.bytes()
    }

    /// Retain a decoded value only after admitting its index slot. The entry
    /// must pin the identity behind `key` for the lifetime of the decode.
    pub(crate) fn publish(&mut self, key: usize, entry: T, slots: &MemoryReservation) -> &mut T {
        if self.index.try_reserve_slot(slots).is_ok() {
            self.index.insert(key, entry)
        } else {
            &mut self.current.insert((key, entry)).1
        }
    }

    /// Drop both indexed and temporary data before releasing the slot charge.
    pub(crate) fn clear(&mut self, slots: &MemoryReservation) {
        self.current = None;
        self.index.clear(slots);
    }
}

/// Worker-local string and primitive caches sharing the query memory grant.
pub(crate) struct DictValuesCache {
    /// String dictionaries with lazily resolved keys.
    str_entries: DecodedEntries<CachedStrDict>,
    /// Typed primitive dictionaries.
    prim_entries: DecodedEntries<CachedPrimDict>,
    /// Charge for the backing indexes, dropped after both indexes.
    slots: MemoryReservation,
    /// Whether a compressed dictionary was observed during this worker's lifetime.
    saw_compressed: bool,
    /// Number of decodes across cache clears and evictions.
    slices_materialized: usize,
}

#[cfg(test)]
impl Default for DictValuesCache {
    /// Standalone vector tests still exercise the same admission path.
    fn default() -> Self {
        let pool: Arc<dyn MemoryPool> =
            Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
        Self::new(&pool)
    }
}

impl DictValuesCache {
    /// Charge all worker index and decoded payload allocations to the query.
    pub(crate) fn new(pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            slots: MemoryConsumer::new("VortexAggregateExec::dictionary").register(pool),
            str_entries: DecodedEntries::default(),
            prim_entries: DecodedEntries::default(),
            saw_compressed: false,
            slices_materialized: 0,
        }
    }

    /// Admit a new decode before materialization, retiring optional cached
    /// values of either type before refusing a required decode.
    ///
    /// # Errors
    ///
    /// Returns the pool refusal when the decode cannot fit even after retirement.
    fn admit(&mut self, bytes: usize) -> DataFusionResult<MemoryReservation> {
        self.str_entries.forget_current();
        self.prim_entries.forget_current();
        let charge = self.slots.new_empty();
        if charge.try_grow(bytes).is_err() {
            self.clear();
            charge.try_grow(bytes)?;
        }
        Ok(charge)
    }

    /// Returns the total number of dictionary slices decoded/materialized on
    /// cache miss by this worker.
    #[inline]
    #[must_use]
    pub(crate) const fn slices_materialized(&self) -> usize {
        self.slices_materialized
    }

    /// Records that this worker observed at least one compressed `OnPair` dictionary.
    #[inline]
    pub(crate) fn mark_saw_compressed(&mut self) {
        self.saw_compressed = true;
    }

    /// Returns `true` if this worker ever observed a compressed `OnPair`
    /// dictionary during Phase 1.
    #[inline]
    pub(crate) fn saw_compressed(&self) -> bool {
        self.saw_compressed
    }

    /// Canonical flat owners span multiple array wrappers. The cached source
    /// keeps either identity live so its address cannot be reused.
    fn str_key(values: &VortexArrayRef) -> usize {
        extract_retained_flat_dict_any(values).map_or_else(
            || values.addr(),
            |retained| std::ptr::from_ref(retained.flat()).addr(),
        )
    }

    /// Check for a decoded source before selecting sparse decoding.
    #[inline]
    pub(crate) fn contains_str(&self, values_arr: &VortexArrayRef) -> bool {
        self.str_entries.contains(Self::str_key(values_arr))
    }

    /// Release all payloads and index capacity while preserving worker counters.
    pub(crate) fn clear(&mut self) {
        self.str_entries.clear(&self.slots);
        self.prim_entries.clear(&self.slots);
    }

    /// Looks up or decodes a string dictionary (`VarBinViewArray`), registering
    /// it once in `shared_dicts` for zero-copy [`GermanStr`] references.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex decoding or memory reservation fails.
    pub(crate) fn get_or_decode_str(
        &mut self,
        values_arr: &VortexArrayRef,
        shared_dicts: &SharedBorrowedDictRegistry,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<(&mut CachedStrDict, bool)> {
        let key = Self::str_key(values_arr);
        if self.str_entries.contains(key) {
            let entry = self.str_entries.hit(key);
            self.saw_compressed |= matches!(entry.dict, BorrowedDict::Compressed(_));
            return Ok((entry, true));
        }

        let len = values_arr.len();
        let charge = self.admit(len.saturating_mul(size_of::<ResolvedDictStr>() + 1))?;
        if shared_dicts.allow_compressed()
            && let Some((dict_slot, comp)) =
                shared_dicts.get_or_try_build_compressed(values_arr, ctx)?
        {
            self.saw_compressed = true;
            let validity = comp.validity().clone();
            let len = comp.len();
            let empty_str_code = EmptyStrCode::scan(len, |i| comp.is_empty_str(i));
            charge.try_resize(
                len.saturating_mul(size_of::<ResolvedDictStr>())
                    .saturating_add(empty_str_code.allocated_bytes()),
            )?;
            let entry = CachedStrDict {
                _charge: charge,
                _source: values_arr.clone(),
                lazy: vec![ResolvedDictStr::default(); len],
                dict: BorrowedDict::Compressed(comp),
                validity,
                dict_slot,
                empty_str_code,
            };
            self.slices_materialized = self.slices_materialized.saturating_add(1);
            return Ok((self.str_entries.publish(key, entry, &self.slots), false));
        }

        let (dict_slot, values) = shared_dicts.get_or_decode_varbinview(values_arr, ctx)?;
        let validity = values.validity_mask(ctx)?;
        let empty_str_code = if let Some(retained) = values.retained_flat_dict() {
            match retained.flat().empty_code {
                None => EmptyStrCode::None,
                Some(_) => EmptyStrCode::scan(values.len(), |i| {
                    validity.value(i) && values.bytes_at(i).is_empty()
                }),
            }
        } else {
            EmptyStrCode::scan(values.len(), |i| {
                validity.value(i) && values.bytes_at(i).is_empty()
            })
        };
        charge.try_resize(
            len.saturating_mul(size_of::<ResolvedDictStr>())
                .saturating_add(empty_str_code.allocated_bytes()),
        )?;
        let entry = CachedStrDict {
            _charge: charge,
            _source: values_arr.clone(),
            lazy: vec![ResolvedDictStr::default(); values.len()],
            dict: BorrowedDict::Decoded(values),
            validity,
            dict_slot,
            empty_str_code,
        };
        self.slices_materialized = self.slices_materialized.saturating_add(1);
        Ok((self.str_entries.publish(key, entry, &self.slots), false))
    }

    /// Looks up or decodes a primitive dictionary (`PrimitiveArray`).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if admission or Vortex primitive decoding fails.
    pub(crate) fn get_or_decode_prim(
        &mut self,
        values_arr: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<&CachedPrimDict> {
        let key = values_arr.addr();
        if self.prim_entries.contains(key) {
            return Ok(self.prim_entries.hit(key));
        }

        let width = match values_arr.dtype() {
            vortex::dtype::DType::Primitive(ptype, _) => ptype.byte_width(),
            _ => size_of::<u128>(),
        };
        let charge = self.admit(
            values_arr
                .len()
                .saturating_mul(width)
                .saturating_add(values_arr.len().div_ceil(8)),
        )?;
        let values = values_arr
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let validity = values
            .as_ref()
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?
            .execute_mask(values.len(), ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let entry = CachedPrimDict {
            _charge: charge,
            _source: values_arr.clone(),
            values,
            validity,
        };
        self.slices_materialized = self.slices_materialized.saturating_add(1);
        Ok(self.prim_entries.publish(key, entry, &self.slots))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::VortexSessionDefault as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    use vortex::session::VortexSession;

    /// Retiring a worker releases both indexes immediately. Required decodes
    /// remain available when the optional index does not fit.
    ///
    /// # Panics
    ///
    /// Panics on lost cache hits, leaked slots, or refusal of a feasible decode.
    #[test]
    fn byte_governed_morsel_limit_and_dict_eval_contract() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 << 20));
        let mut cache = DictValuesCache::new(&pool);
        let registry = SharedBorrowedDictRegistry::new(&pool, false);
        let session = VortexSession::default();
        let mut ctx = session.create_execution_ctx();
        let words = VarBinViewArray::from_iter_str(["alpha", "beta"]).into_array();
        let arrays: Vec<_> = (0..512_i32)
            .map(|n| PrimitiveArray::from_iter([n]).into_array())
            .collect();
        for pass in 0..2 {
            let (_, hit) = cache
                .get_or_decode_str(&words, &registry, &mut ctx)
                .expect("strings");
            assert_eq!(hit, pass != 0);
            for (n, values) in arrays.iter().enumerate() {
                let entry = cache
                    .get_or_decode_prim(values, &mut ctx)
                    .expect("primitive");
                assert_eq!(entry.get_i64(0), i64::try_from(n).ok());
            }
            assert_eq!(cache.slices_materialized(), arrays.len() + 1);
        }
        drop(registry);
        assert!(pool.reserved() > arrays.len() * size_of::<CachedPrimDict>());
        cache.clear();
        assert_eq!(pool.reserved(), 0);
        assert!(!cache.contains_str(&words));
        assert_eq!(cache.str_entries.bytes(), 0);
        assert_eq!(cache.prim_entries.bytes(), 0);

        // The primitive and validity fit, but an optional index does not.
        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(5));
        let mut uncached = DictValuesCache::new(&tight);
        for values in &arrays {
            let entry = uncached
                .get_or_decode_prim(values, &mut ctx)
                .expect("uncached");
            assert!(entry.is_valid(0));
            assert_eq!(tight.reserved(), 5);
        }
        uncached.clear();
        assert_eq!(tight.reserved(), 0);
    }
}
