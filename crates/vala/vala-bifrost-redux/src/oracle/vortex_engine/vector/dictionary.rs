//! Per-worker decoded string and primitive dictionary caches.

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::arrays::PrimitiveArray;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::mask::Mask;

use super::super::german_str::{
    BorrowedDict, GermanStr, SharedBorrowedDictRegistry, hash_opt_bytes,
};
use super::read::{read_prim_f64, read_prim_i64, read_prim_u64};
use crate::storage::file_cache::{RetainedFlatDict, extract_retained_flat_dict_any};

/// Maximum number of decoded dictionaries retained in a worker's MRU cache.
const DICT_CACHE_CAPACITY: usize = 16;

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
    /// Underlying unwrapped dictionary values array (keyed by `ptr_eq`).
    pub(crate) source_values: VortexArrayRef,
    /// Shared borrowed dictionary (decoded `VarBinViewArray` or compressed `OnPair`).
    pub(crate) dict: BorrowedDict,
    /// Validity mask of `dict`.
    pub(crate) validity: Mask,
    /// Slot index inside [`SharedBorrowedDictRegistry`].
    pub(crate) dict_slot: u32,
    /// Canonical pointer address of the underlying [`crate::storage::file_cache::FlatDict`]
    /// when `dict` is backed by a [`RetainedFlatDict`], enabling cache hits across
    /// distinct outer `VortexArrayRef` wrappers sharing the same flat dictionary.
    flat_dict_ptr: Option<usize>,
    /// Precomputed empty-string `""` code classifier.
    empty_str_code: EmptyStrCode,
    /// Lazily populated per-code `(GermanStr, hash)` table.
    lazy: Vec<ResolvedDictStr>,
}

impl CachedStrDict {
    /// Returns heap bytes owned by this worker's lazy resolution table and
    /// empty-string classifier.
    pub(crate) fn worker_allocated_bytes(&self) -> usize {
        self.lazy
            .capacity()
            .saturating_mul(size_of::<ResolvedDictStr>())
            .saturating_add(self.empty_str_code.allocated_bytes())
    }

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
    /// Underlying unwrapped dictionary values array (keyed by `ptr_eq`).
    pub(crate) source_values: VortexArrayRef,
    /// Decoded primitive values array.
    pub(crate) values: PrimitiveArray,
    /// Validity mask of `values`.
    pub(crate) validity: Mask,
    /// Estimated heap bytes of `values`.
    allocated_bytes: usize,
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

/// Moves entry `pos` to the front of `entries` (MRU policy).
#[inline]
fn mru_touch<T>(entries: &mut Vec<T>, pos: usize) {
    if pos != 0 {
        let entry = entries.remove(pos);
        entries.insert(0, entry);
    }
}

/// Per-worker MRU cache of decoded string and primitive dictionaries keyed by
/// unwrapped [`VortexArrayRef::ptr_eq`].
#[derive(Default)]
pub(crate) struct DictValuesCache {
    /// MRU-ordered cache of decoded string/binary dictionaries.
    str_entries: Vec<CachedStrDict>,
    /// MRU-ordered cache of decoded primitive dictionaries.
    prim_entries: Vec<CachedPrimDict>,
    /// Set to `true` whenever this worker observes at least one
    /// [`BorrowedDict::Compressed`] dictionary during ingest.
    saw_compressed: bool,
    /// Number of dictionary slices decoded/materialized on cache miss by this
    /// worker (local counter flushed once per worker; zero per-row atomics).
    slices_materialized: usize,
}

impl DictValuesCache {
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

    /// Returns `true` if `values_arr` (or its canonical underlying `FlatDict`)
    /// is already cached in this worker's string dictionary MRU cache.
    #[inline]
    pub(crate) fn contains_str(&self, values_arr: &VortexArrayRef) -> bool {
        if self
            .str_entries
            .iter()
            .any(|e| VortexArrayRef::ptr_eq(&e.source_values, values_arr))
        {
            return true;
        }
        if let Some(retained) = extract_retained_flat_dict_any(values_arr) {
            let ptr = std::ptr::from_ref(retained.flat()) as usize;
            return self
                .str_entries
                .iter()
                .any(|e| e.flat_dict_ptr == Some(ptr));
        }
        false
    }

    /// Returns total worker-local heap bytes retained by this cache.
    pub(crate) fn allocated_bytes(&self) -> usize {
        let str_bytes: usize = self
            .str_entries
            .iter()
            .map(CachedStrDict::worker_allocated_bytes)
            .sum();
        let prim_bytes: usize = self.prim_entries.iter().map(|e| e.allocated_bytes).sum();
        str_bytes.saturating_add(prim_bytes)
    }

    /// Drops all cached dictionary entries.
    pub(crate) fn clear(&mut self) {
        self.str_entries.clear();
        self.prim_entries.clear();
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
        if let Some(pos) = self
            .str_entries
            .iter()
            .position(|e| VortexArrayRef::ptr_eq(&e.source_values, values_arr))
            .or_else(|| {
                let retained = extract_retained_flat_dict_any(values_arr)?;
                let ptr = std::ptr::from_ref(retained.flat()) as usize;
                self.str_entries
                    .iter()
                    .position(|e| e.flat_dict_ptr == Some(ptr))
            })
        {
            mru_touch(&mut self.str_entries, pos);
            if matches!(self.str_entries[0].dict, BorrowedDict::Compressed(_)) {
                self.saw_compressed = true;
            }
            return Ok((&mut self.str_entries[0], true));
        }

        if shared_dicts.allow_compressed()
            && let Some((dict_slot, comp)) =
                shared_dicts.get_or_try_build_compressed(values_arr, ctx)?
        {
            self.saw_compressed = true;
            let validity = comp.validity().clone();
            let len = comp.len();
            let empty_str_code = EmptyStrCode::scan(len, |i| comp.is_empty_str(i));
            let entry = CachedStrDict {
                source_values: values_arr.clone(),
                lazy: vec![ResolvedDictStr::default(); len],
                dict: BorrowedDict::Compressed(comp),
                validity,
                dict_slot,
                flat_dict_ptr: None,
                empty_str_code,
            };
            if self.str_entries.len() >= DICT_CACHE_CAPACITY {
                self.str_entries.pop();
            }
            self.slices_materialized = self.slices_materialized.saturating_add(1);
            self.str_entries.insert(0, entry);
            return Ok((&mut self.str_entries[0], false));
        }

        let (dict_slot, values) = shared_dicts.get_or_decode_varbinview(values_arr, ctx)?;
        let validity = values.validity_mask(ctx)?;
        let flat_dict_ptr = values
            .retained_flat_dict()
            .map(|r| std::ptr::from_ref(r.flat()) as usize);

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
        let entry = CachedStrDict {
            source_values: values_arr.clone(),
            lazy: vec![ResolvedDictStr::default(); values.len()],
            dict: BorrowedDict::Decoded(values),
            validity,
            dict_slot,
            flat_dict_ptr,
            empty_str_code,
        };
        if self.str_entries.len() >= DICT_CACHE_CAPACITY {
            self.str_entries.pop();
        }
        self.slices_materialized = self.slices_materialized.saturating_add(1);
        self.str_entries.insert(0, entry);
        Ok((&mut self.str_entries[0], false))
    }

    /// Looks up or decodes a primitive dictionary (`PrimitiveArray`).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex primitive decoding fails.
    pub(crate) fn get_or_decode_prim(
        &mut self,
        values_arr: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<&CachedPrimDict> {
        if let Some(pos) = self
            .prim_entries
            .iter()
            .position(|e| VortexArrayRef::ptr_eq(&e.source_values, values_arr))
        {
            mru_touch(&mut self.prim_entries, pos);
            return Ok(&self.prim_entries[0]);
        }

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
        let allocated_bytes = values.len().saturating_mul(values.ptype().byte_width());
        let entry = CachedPrimDict {
            source_values: values_arr.clone(),
            values,
            validity,
            allocated_bytes,
        };
        if self.prim_entries.len() >= DICT_CACHE_CAPACITY {
            self.prim_entries.pop();
        }
        self.slices_materialized = self.slices_materialized.saturating_add(1);
        self.prim_entries.insert(0, entry);
        Ok(&self.prim_entries[0])
    }
}
