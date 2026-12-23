//! Query-admitted lookup storage for worker and shared dictionary caches.

use std::any::Any;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use arrow::array::{Array as _, ArrayRef, RecordBatch};
use arrow::datatypes::DataType;
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryReservation;
use datafusion::logical_expr::ColumnarValue;
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::expressions::{Column, Literal};
use vortex::array::ArrayRef as VortexArrayRef;

use super::{CompactedDict, array_nbytes};

/// Bound a SwissTable allocation for a live or requested capacity. The
/// bucket array uses at most 7/8 occupancy and a trailing control group.
/// Small keys need enough buckets to fill the 16-byte control alignment.
pub(crate) fn hash_map_backing_bytes<K, V>(capacity: usize) -> usize {
    if capacity == 0 {
        return 0;
    }
    let minimum = match size_of::<(K, V)>() {
        0..=1 => 16,
        2..=3 => 8,
        _ => 4,
    };
    let buckets = capacity
        .saturating_mul(8)
        .div_ceil(7)
        .max(minimum)
        .checked_next_power_of_two()
        .unwrap_or(usize::MAX);
    let payload = buckets.saturating_mul(size_of::<(K, V)>());
    payload
        .checked_next_multiple_of(16)
        .unwrap_or(usize::MAX)
        .saturating_add(buckets)
        .saturating_add(16)
}

/// Backing storage for [`CacheMap`].
///
/// Keeps zero or one entry inline without allocating a 4-bucket SwissTable,
/// promoting to a query-admitted [`HashMap`] once a second distinct key is
/// admitted.
enum CacheStorage<K, V> {
    /// Zero or one entry stored inline with zero heap allocation.
    Inline(Option<(K, V)>),
    /// Two or more entries stored in a query-admitted [`HashMap`].
    Map(HashMap<K, V>),
}

/// Iterator over resident values in a [`CacheMap`].
#[cfg(test)]
pub(super) enum CacheValues<'a, K, V> {
    /// Zero or one inline entry.
    Inline(Option<&'a V>),
    /// Values from the backing [`HashMap`].
    Map(std::collections::hash_map::Values<'a, K, V>),
}

#[cfg(test)]
impl<'a, K, V> Iterator for CacheValues<'a, K, V> {
    type Item = &'a V;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Inline(slot) => slot.take(),
            Self::Map(iter) => iter.next(),
        }
    }
}

/// Dictionary index whose owner admits the replacement table before rehashing.
/// Each key's array identity stays alive in the value or the shared registry.
pub struct CacheMap<K, V> {
    /// Only populated after the owner has admitted a slot.
    storage: CacheStorage<K, V>,
    /// Bucket and control bytes included in the owner's reservation.
    bytes: usize,
}

impl<K, V> Default for CacheMap<K, V> {
    /// Start without allocating any slots.
    fn default() -> Self {
        Self {
            storage: CacheStorage::Inline(None),
            bytes: 0,
        }
    }
}

impl<K: Eq + Hash, V> CacheMap<K, V> {
    /// Returns the number of resident entries.
    pub fn len(&self) -> usize {
        match &self.storage {
            CacheStorage::Inline(None) => 0,
            CacheStorage::Inline(Some(_)) => 1,
            CacheStorage::Map(entries) => entries.len(),
        }
    }

    /// Returns `true` if no entries are resident.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Look up one dictionary without scanning or reordering its peers.
    pub fn get(&self, key: &K) -> Option<&V> {
        match &self.storage {
            CacheStorage::Inline(Some((k, v))) if k == key => Some(v),
            CacheStorage::Inline(_) => None,
            CacheStorage::Map(entries) => entries.get(key),
        }
    }

    /// Borrow an existing entry for lazy decoding or cumulative accounting.
    pub(crate) fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        match &mut self.storage {
            CacheStorage::Inline(Some((k, v))) if k == key => Some(v),
            CacheStorage::Inline(_) => None,
            CacheStorage::Map(entries) => entries.get_mut(key),
        }
    }

    /// Admit the entire replacement table alongside the existing table.
    ///
    /// # Errors
    ///
    /// Returns the pool refusal without changing the index or its charge.
    pub fn try_reserve_slot(&mut self, slots: &MemoryReservation) -> DataFusionResult<()> {
        let peak = self.slot_peak();
        if peak != 0 {
            slots.try_grow(peak)?;
            self.reserve_admitted_slot(slots);
        }
        Ok(())
    }

    /// Full replacement bytes required while the old index remains live.
    pub(super) fn slot_peak(&self) -> usize {
        match &self.storage {
            CacheStorage::Inline(None) => 0,
            CacheStorage::Inline(Some(_)) => hash_map_backing_bytes::<K, V>(2),
            CacheStorage::Map(entries) => {
                if entries.len() < entries.capacity() {
                    return 0;
                }
                hash_map_backing_bytes::<K, V>(entries.len().saturating_add(1))
            }
        }
    }

    /// Consume a slot admission combined with another charge under the registry lock.
    pub(super) fn reserve_admitted_slot(&mut self, slots: &MemoryReservation) {
        let next = self.slot_peak();
        if next == 0 {
            return;
        }
        // A removed flight can leave tombstones. Rebuilding with the exact
        // requested count keeps growth independent of the previous bucket count.
        let replacement = match std::mem::replace(&mut self.storage, CacheStorage::Inline(None)) {
            CacheStorage::Inline(Some((k, v))) => {
                let mut map = HashMap::with_capacity(2);
                map.insert(k, v);
                map
            }
            CacheStorage::Inline(None) => HashMap::with_capacity(1),
            CacheStorage::Map(mut entries) => {
                let mut map = HashMap::with_capacity(entries.len() + 1);
                map.extend(entries.drain());
                map
            }
        };
        self.storage = CacheStorage::Map(replacement);
        slots.shrink(self.bytes);
        self.bytes = next;
    }

    /// Publish one previously admitted entry.
    ///
    /// # Panics
    ///
    /// Panics if a second distinct key is inserted without prior slot reservation,
    /// or in debug builds if the backing map has no vacant capacity.
    pub fn insert(&mut self, key: K, value: V) -> &mut V {
        match &mut self.storage {
            CacheStorage::Inline(slot @ None) => {
                *slot = Some((key, value));
                &mut slot.as_mut().expect("inline entry was just populated").1
            }
            CacheStorage::Inline(Some((existing_key, existing_val))) if *existing_key == key => {
                *existing_val = value;
                existing_val
            }
            CacheStorage::Inline(Some(_)) => {
                panic!("CacheMap::insert called without reserving a slot for a second key");
            }
            CacheStorage::Map(entries) => {
                debug_assert!(entries.len() < entries.capacity());
                entries.entry(key).insert_entry(value).into_mut()
            }
        }
    }

    /// Drop payloads and backing storage before returning the slot charge.
    pub fn clear(&mut self, slots: &MemoryReservation) {
        self.storage = CacheStorage::Inline(None);
        slots.shrink(std::mem::take(&mut self.bytes));
    }

    /// Removes one entry and frees the backing table when the map becomes empty.
    pub(crate) fn remove(&mut self, key: &K, slots: &MemoryReservation) -> Option<V> {
        match &mut self.storage {
            CacheStorage::Inline(slot) => {
                if slot.as_ref().is_some_and(|(k, _)| k == key) {
                    slot.take().map(|(_, v)| v)
                } else {
                    None
                }
            }
            CacheStorage::Map(entries) => {
                let removed = entries.remove(key);
                if entries.is_empty() {
                    self.clear(slots);
                }
                removed
            }
        }
    }

    /// Returns `true` if any resident key satisfies `pred`.
    pub(crate) fn any_key(&self, mut pred: impl FnMut(&K) -> bool) -> bool {
        match &self.storage {
            CacheStorage::Inline(Some((k, _))) => pred(k),
            CacheStorage::Inline(None) => false,
            CacheStorage::Map(entries) => entries.keys().any(pred),
        }
    }

    /// Release the last flight's backing table even after cancellation or error.
    pub(crate) fn finish_flight(&mut self, key: &K, slots: &MemoryReservation) {
        match &mut self.storage {
            CacheStorage::Inline(Some((existing_key, _))) if existing_key == key => {
                self.storage = CacheStorage::Inline(None);
            }
            CacheStorage::Inline(_) => {}
            CacheStorage::Map(entries) => {
                entries.remove(key);
                if entries.is_empty() {
                    self.clear(slots);
                }
            }
        }
    }

    /// Inspect the retained charges and native view counts in tests.
    #[cfg(test)]
    pub(super) fn values(&self) -> CacheValues<'_, K, V> {
        match &self.storage {
            CacheStorage::Inline(slot) => CacheValues::Inline(slot.as_ref().map(|(_, v)| v)),
            CacheStorage::Map(entries) => CacheValues::Map(entries.values()),
        }
    }

    /// Return the retained metadata charge for independent payload checks.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }
}

/// Cached evaluated dictionary values for one `(source_values_ptr, expr_idx)` pair.
pub enum CachedEvalResult {
    /// Evaluated dictionary values for GROUP BY keys and aggregate inputs.
    /// When compacted, `values` aliases the unique values and every raw
    /// code must pass through the remap, including its NULL sentinel.
    Values {
        /// Raw values or the unique dictionary after compaction.
        values: VortexArrayRef,
        /// Optional compacted remap + unique values.
        compacted: Option<CompactedDict>,
    },
    /// Constant scalar returned by `expr` across the entire dictionary.
    Constant(ScalarValue),
}

impl CachedEvalResult {
    /// Counts each retained dictionary backing allocation once.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::Values {
                values,
                compacted: Some(dict),
            } => {
                debug_assert!(VortexArrayRef::ptr_eq(values, &dict.unique_values));
                dict.allocated_bytes()
            }
            Self::Values {
                values,
                compacted: None,
            } => array_nbytes(values),
            Self::Constant(scalar) => scalar.size(),
        }
    }
}

/// Shared cached evaluation result bound to its live [`MemoryReservation`]
/// so cloned [`Arc`] handles keep memory charged until the last consumer
/// drops it, even if [`super::SharedDictEvalRegistry`] is cleared or dropped first.
pub struct ChargedDictResult {
    /// Evaluated dictionary values or constant scalar.
    result: CachedEvalResult,
    /// Retained memory reservation covering `result` and this `Arc` handle.
    reservation: MemoryReservation,
}

impl ChargedDictResult {
    /// Shared allocation containing the result, reservation, and Arc counts.
    pub(super) const HANDLE_BYTES: usize = size_of::<Self>() + 2 * size_of::<usize>();

    /// Binds `result` and `reservation` inside one shared `Arc`, resizing the
    /// reservation to the retained payload plus handle footprint before sharing.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// admitting the retained result and handle exceeds the pool limit.
    pub(super) fn try_into_shared(
        result: CachedEvalResult,
        reservation: MemoryReservation,
    ) -> DataFusionResult<Arc<Self>> {
        let retained_bytes = result.allocated_bytes().saturating_add(Self::HANDLE_BYTES);
        let this = Self {
            result,
            reservation,
        };
        this.reservation.try_resize(retained_bytes)?;
        Ok(Arc::new(this))
    }

    /// Returns the currently reserved bytes owned by this shared handle.
    #[cfg(test)]
    #[must_use]
    pub(super) fn reserved_bytes(&self) -> usize {
        self.reservation.size()
    }
}

impl std::ops::Deref for ChargedDictResult {
    type Target = CachedEvalResult;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.result
    }
}

impl AsRef<CachedEvalResult> for ChargedDictResult {
    #[inline]
    fn as_ref(&self) -> &CachedEvalResult {
        &self.result
    }
}

/// Estimates Arrow output array heap bytes for `len` rows of `dt` before
/// calling generic DataFusion expression evaluation or Arrow casting.
#[inline]
pub(super) fn estimate_arrow_output_bytes(len: usize, dt: &DataType, input_bytes: usize) -> usize {
    let validity = len.div_ceil(8);
    if let Some(width) = dt.primitive_width() {
        return len.saturating_mul(width).saturating_add(validity);
    }
    match dt {
        DataType::Boolean => validity.saturating_mul(2),
        DataType::Utf8 | DataType::Binary => input_bytes
            .max(len.saturating_mul(4).saturating_add(4))
            .saturating_add(validity),
        DataType::LargeUtf8 | DataType::LargeBinary => input_bytes
            .max(len.saturating_mul(8).saturating_add(8))
            .saturating_add(validity),
        DataType::Utf8View | DataType::BinaryView => len
            .saturating_mul(16)
            .saturating_add(input_bytes)
            .saturating_add(validity),
        _ => input_bytes
            .max(len.saturating_mul(8))
            .saturating_add(validity),
    }
}

/// Estimates Arrow heap bytes required to materialize `scalar` into an array of
/// `len` rows via `ScalarValue::to_array_of_size(len)` BEFORE allocating.
#[inline]
pub(super) fn estimate_scalar_array_bytes(scalar: &ScalarValue, len: usize) -> usize {
    let dt = scalar.data_type();
    let validity = if scalar.is_null() { len.div_ceil(8) } else { 0 };
    if let Some(width) = dt.primitive_width() {
        return len.saturating_mul(width).saturating_add(validity);
    }
    match scalar {
        ScalarValue::Boolean(_) => len.div_ceil(8).saturating_add(validity),
        ScalarValue::Utf8(opt) => {
            let payload = opt.as_ref().map_or(0, String::len);
            len.saturating_mul(payload.saturating_add(4))
                .saturating_add(4)
                .saturating_add(validity)
        }
        ScalarValue::LargeUtf8(opt) => {
            let payload = opt.as_ref().map_or(0, String::len);
            len.saturating_mul(payload.saturating_add(8))
                .saturating_add(8)
                .saturating_add(validity)
        }
        ScalarValue::Utf8View(opt) => {
            let payload = opt.as_ref().map_or(0, String::len);
            let ool = if payload > 12 { payload } else { 0 };
            len.saturating_mul(16)
                .saturating_add(ool)
                .saturating_add(validity)
        }
        ScalarValue::Binary(opt) => {
            let payload = opt.as_ref().map_or(0, Vec::len);
            len.saturating_mul(payload.saturating_add(4))
                .saturating_add(4)
                .saturating_add(validity)
        }
        ScalarValue::LargeBinary(opt) => {
            let payload = opt.as_ref().map_or(0, Vec::len);
            len.saturating_mul(payload.saturating_add(8))
                .saturating_add(8)
                .saturating_add(validity)
        }
        ScalarValue::BinaryView(opt) => {
            let payload = opt.as_ref().map_or(0, Vec::len);
            let ool = if payload > 12 { payload } else { 0 };
            len.saturating_mul(16)
                .saturating_add(ool)
                .saturating_add(validity)
        }
        _ => scalar
            .size()
            .saturating_mul(len.max(1))
            .saturating_add(validity),
    }
}

/// Maximum dictionary entries evaluated per chunk for generic variable-width
/// expressions so expanding conditional expressions cannot materialize the full
/// dictionary output before memory-pool admission refuses them.
const VAR_WIDTH_EVAL_CHUNK_ROWS: usize = 16;

/// Counts [`Column`] leaf references and sums variable-width [`Literal`]
/// payload byte lengths reachable from `expr` so chunked evaluation pre-admits
/// repeated-column and literal concatenation expansion before invoking
/// `expr.evaluate`.
fn expr_var_width_expansion(expr: &dyn PhysicalExpr) -> (usize, usize) {
    let any = expr as &dyn Any;
    let mut col_refs = usize::from(any.downcast_ref::<Column>().is_some());
    let mut literal_bytes = if let Some(lit) = any.downcast_ref::<Literal>() {
        match lit.value() {
            ScalarValue::Utf8(Some(s))
            | ScalarValue::LargeUtf8(Some(s))
            | ScalarValue::Utf8View(Some(s)) => s.len(),
            ScalarValue::Binary(Some(b))
            | ScalarValue::LargeBinary(Some(b))
            | ScalarValue::BinaryView(Some(b)) => b.len(),
            _ => 0,
        }
    } else {
        0
    };
    for child in expr.children() {
        let (child_cols, child_lits) = expr_var_width_expansion(child.as_ref());
        col_refs = col_refs.saturating_add(child_cols);
        literal_bytes = literal_bytes.saturating_add(child_lits);
    }
    (col_refs, literal_bytes)
}

/// Evaluates a generic variable-width [`PhysicalExpr`] over `dict_batch` in
/// bounded chunks, admitting each chunk's real output bytes against
/// `eval_reservation` before evaluating the next chunk.
///
/// Returns `Ok(None)` if expression evaluation fails on any entry (signaling
/// fallback to segment row-wise evaluation), `Ok(Some(ColumnarValue::Scalar(_)))`
/// for a constant scalar on a single-chunk batch, or
/// `Ok(Some(ColumnarValue::Array(_)))` already cast to `target_dt` with
/// `eval_reservation` sized to the returned array.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if admitting any chunk,
/// cast, or concatenation exceeds the memory pool, or a [`DataFusionError`]
/// if casting or concatenating chunks fails.
pub(super) fn eval_var_width_expr_chunked(
    expr: &dyn PhysicalExpr,
    dict_batch: &RecordBatch,
    target_dt: &DataType,
    eval_reservation: &mut MemoryReservation,
) -> DataFusionResult<Option<ColumnarValue>> {
    let res = (|| -> DataFusionResult<Option<ColumnarValue>> {
        let total_rows = dict_batch.num_rows();
        let (col_ref_count, literal_var_bytes) = expr_var_width_expansion(expr);
        let col_ref_factor = col_ref_count.max(1);
        let mut chunks: Vec<ArrayRef> = Vec::new();
        let mut accumulated_bytes = 0usize;
        let mut offset = 0usize;

        while offset < total_rows {
            let chunk_len = (total_rows - offset).min(VAR_WIDTH_EVAL_CHUNK_ROWS);
            let chunk_batch = if offset == 0 && chunk_len == total_rows {
                dict_batch.clone()
            } else {
                dict_batch.slice(offset, chunk_len)
            };
            let chunk_est = estimate_arrow_output_bytes(
                chunk_len,
                target_dt,
                chunk_batch
                    .get_array_memory_size()
                    .saturating_mul(col_ref_factor),
            )
            .saturating_add(chunk_len.saturating_mul(literal_var_bytes));
            eval_reservation.try_grow(chunk_est)?;

            let Ok(col_val) = expr.evaluate(&chunk_batch) else {
                return Ok(None);
            };
            let chunk_arr = match col_val {
                ColumnarValue::Scalar(s) if offset == 0 && chunk_len == total_rows => {
                    eval_reservation.shrink(eval_reservation.size());
                    return Ok(Some(ColumnarValue::Scalar(s)));
                }
                ColumnarValue::Scalar(s) => {
                    let s_est = estimate_scalar_array_bytes(&s, chunk_len);
                    eval_reservation.try_grow(s_est)?;
                    s.to_array_of_size(chunk_len)?
                }
                ColumnarValue::Array(arr) => arr,
            };
            let raw_bytes = chunk_arr.get_array_memory_size();
            eval_reservation.try_resize(accumulated_bytes.saturating_add(raw_bytes))?;
            let chunk_arr = if chunk_arr.data_type() == target_dt {
                chunk_arr
            } else {
                let est_cast = estimate_arrow_output_bytes(chunk_arr.len(), target_dt, raw_bytes);
                eval_reservation.try_grow(est_cast)?;
                let cast_arr = arrow::compute::cast(&chunk_arr, target_dt)
                    .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
                drop(chunk_arr);
                eval_reservation.try_resize(
                    accumulated_bytes.saturating_add(cast_arr.get_array_memory_size()),
                )?;
                cast_arr
            };
            accumulated_bytes = accumulated_bytes.saturating_add(chunk_arr.get_array_memory_size());
            eval_reservation.try_resize(accumulated_bytes)?;
            chunks.push(chunk_arr);
            offset += chunk_len;
        }

        let arr = if chunks.len() == 1 {
            chunks.pop().expect("single chunk present")
        } else if chunks.is_empty() {
            arrow::array::new_empty_array(target_dt)
        } else {
            eval_reservation.try_grow(accumulated_bytes)?;
            let refs: Vec<&dyn arrow::array::Array> = chunks.iter().map(AsRef::as_ref).collect();
            let combined = arrow::compute::concat(&refs)
                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
            drop(chunks);
            eval_reservation.try_resize(combined.get_array_memory_size())?;
            combined
        };
        Ok(Some(ColumnarValue::Array(arr)))
    })();
    if !matches!(res, Ok(Some(ColumnarValue::Array(_)))) {
        eval_reservation.shrink(eval_reservation.size());
    }
    res
}
