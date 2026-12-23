//! Per-worker decoded dictionary caches.

use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use vortex::array::arrays::PrimitiveArray;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::mask::Mask;

use super::super::dict_eval::CacheMap;
use super::read::{read_prim_f64, read_prim_i64, read_prim_u64};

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

/// Worker-local primitive dictionary cache sharing the query memory grant.
pub(crate) struct DictValuesCache {
    /// Typed primitive dictionaries.
    prim_entries: DecodedEntries<CachedPrimDict>,
    /// Charge for the backing indexes, dropped after the index.
    slots: MemoryReservation,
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
            prim_entries: DecodedEntries::default(),
            slices_materialized: 0,
        }
    }

    /// Admit a new decode before materialization, retiring optional cached
    /// values before refusing a required decode.
    ///
    /// # Errors
    ///
    /// Returns the pool refusal when the decode cannot fit even after retirement.
    fn admit(&mut self, bytes: usize) -> DataFusionResult<MemoryReservation> {
        self.prim_entries.forget_current();
        let charge = self.slots.new_empty();
        if charge.try_grow(bytes).is_err() {
            self.clear();
            charge.try_grow(bytes)?;
        }
        Ok(charge)
    }

    /// Release all payloads and index capacity while preserving worker counters.
    pub(crate) fn clear(&mut self) {
        self.prim_entries.clear(&self.slots);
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
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    use vortex::session::VortexSession;

    /// Retiring a worker releases its index immediately. Required decodes
    /// remain available when the optional index does not fit.
    ///
    /// # Panics
    ///
    /// Panics on lost cache hits, leaked slots, or refusal of a feasible decode.
    #[test]
    fn byte_governed_morsel_limit_and_dict_eval_contract() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 << 20));
        let mut cache = DictValuesCache::new(&pool);
        let session = VortexSession::default();
        let mut ctx = session.create_execution_ctx();
        let arrays: Vec<_> = (0..512_i32)
            .map(|n| PrimitiveArray::from_iter([n]).into_array())
            .collect();
        for _ in 0..2 {
            for (n, values) in arrays.iter().enumerate() {
                let entry = cache
                    .get_or_decode_prim(values, &mut ctx)
                    .expect("primitive");
                assert_eq!(entry.get_i64(0), i64::try_from(n).ok());
            }
            assert_eq!(cache.slices_materialized, arrays.len());
        }
        assert!(pool.reserved() > arrays.len() * size_of::<CachedPrimDict>());
        cache.clear();
        assert_eq!(pool.reserved(), 0);
        assert_eq!(cache.prim_entries.bytes(), 0);

        // The primitive and validity fit, but an optional index does not.
        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(5));
        let mut uncached = DictValuesCache::new(&tight);
        for values in &arrays {
            let entry = uncached
                .get_or_decode_prim(values, &mut ctx)
                .expect("uncached");
            assert!(entry.validity.value(0));
            assert_eq!(tight.reserved(), 5);
        }
        uncached.clear();
        assert_eq!(tight.reserved(), 0);
    }
}
