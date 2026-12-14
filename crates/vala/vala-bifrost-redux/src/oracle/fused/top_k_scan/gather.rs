/// Test-only counter recording how many Phase-2 file fetches routed through
/// the production [`crate::oracle::vortex_scan::CrossPartPositionalGatherer`]
/// / [`crate::oracle::vortex_scan::PreparedDecodeLane`] path.
#[cfg(test)]
static PHASE2_POSITIONAL_GATHER_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Returns the cumulative number of Phase-2 file fetches routed through the
/// production positional gather path in [`Phase2GatherContext`].
#[cfg(test)]
#[must_use]
pub(crate) fn phase2_positional_gather_calls() -> usize {
    PHASE2_POSITIONAL_GATHER_CALLS.load(AtomicOrdering::Relaxed)
}

/// Cache key scoping a retained [`Phase2CachedDictLane`] to one immutable
/// file, output column ordinal, column name, and exact physical row range.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Phase2LaneKey {
    /// Immutable physical object identity.
    file_id: crate::storage::file_cache::ObjectIdentity,
    /// Output column ordinal inside the gather schema.
    col_idx: usize,
    /// Physical column name guarding against differing projections.
    col_name: String,
    /// Inclusive start row of the cached granule slice.
    range_start: u64,
    /// Exclusive end row of the cached granule slice.
    range_end: u64,
}

/// Cached dictionary column and adaptive [`crate::oracle::vortex_scan::PreparedDecodeLane`]
/// retained across compatible Phase-2 positional requests on the same
/// execution session.
struct Phase2CachedDictLane {
    /// Underlying encoded Vortex column array for this file/column/range.
    raw_col: vortex::array::ArrayRef,
    /// Optional parent struct validity mask aligned with `raw_col`.
    parent_validity: Option<vortex::mask::Mask>,
    /// Persistent adaptive prepared decode lane tracking gather-to-whole crossover.
    lane: crate::oracle::vortex_scan::PreparedDecodeLane,
    /// Retained bytes charged for `raw_col`, `parent_validity`, and owned key
    /// buffer (excluding dynamic `lane.retained_bytes()`).
    base_bytes: usize,
}

/// Computes the static retained byte footprint of one [`Phase2CachedDictLane`]
/// entry (excluding `HashMap` table capacity and dynamic whole-granule buffers).
fn dict_lane_base_bytes(
    key: &Phase2LaneKey,
    raw_col: &vortex::array::ArrayRef,
    parent_validity: Option<&vortex::mask::Mask>,
) -> usize {
    let raw_bytes = usize::try_from(raw_col.nbytes()).unwrap_or(0);
    let validity_bytes = parent_validity.map_or(0, |m| m.len().div_ceil(8));
    key.col_name
        .capacity()
        .saturating_add(raw_bytes)
        .saturating_add(validity_bytes)
}

/// Estimates an upper bound for materializing one cached dictionary column's
/// whole granule so [`Phase2AdaptiveLaneSession`] pre-admits before crossover.
fn estimate_dict_whole_granule_bytes(raw_col: &vortex::array::ArrayRef) -> usize {
    let views_and_validity = raw_col
        .len()
        .saturating_mul(16)
        .saturating_add(raw_col.len().div_ceil(8));
    let encoded = usize::try_from(raw_col.nbytes()).unwrap_or(0);
    views_and_validity.saturating_add(encoded)
}

/// Lock-protected state of [`Phase2AdaptiveLaneSession`] pairing cached lanes
/// with their independent query-pool [`FusedReservation`].
struct Phase2AdaptiveLaneState {
    /// Cached per-range dictionary decode lanes.
    lanes: HashMap<Phase2LaneKey, Phase2CachedDictLane>,
    /// Independent reservation governing every cached lane, retained encoded
    /// column, `HashMap` table capacity, and materialized whole-granule buffer
    /// until [`Phase2AdaptiveLaneSession::clear`] or drop.
    reservation: Option<FusedReservation>,
}

impl Phase2AdaptiveLaneState {
    /// Returns the exact retained bytes across all cached lanes and `HashMap`
    /// table capacity currently held by this session.
    fn total_retained_bytes(&self) -> usize {
        let map_bytes = self
            .lanes
            .capacity()
            .saturating_mul(size_of::<(Phase2LaneKey, Phase2CachedDictLane)>());
        let entries_bytes = self
            .lanes
            .values()
            .map(|entry| entry.base_bytes.saturating_add(entry.lane.retained_bytes()))
            .fold(0_usize, usize::saturating_add);
        map_bytes.saturating_add(entries_bytes)
    }

    /// Computes `(entry_base_bytes, pre_admit_total_bytes)` before inserting or
    /// probing `key` so all lane storage, map growth, and prospective whole
    /// granule decode bytes are admitted before allocating.
    fn pre_admit_target(
        &self,
        key: &Phase2LaneKey,
        raw_part: &RawPositionalPart,
    ) -> (usize, usize) {
        let baseline = self.total_retained_bytes();
        let is_new = !self.lanes.contains_key(key);
        let entry_base = if is_new {
            dict_lane_base_bytes(key, &raw_part.0, raw_part.1.as_ref())
        } else {
            0
        };
        let map_growth = if is_new && self.lanes.len() >= self.lanes.capacity() {
            let cur_cap = self.lanes.capacity();
            let next_cap = cur_cap.saturating_mul(2).max(4);
            next_cap
                .saturating_sub(cur_cap)
                .saturating_mul(size_of::<(Phase2LaneKey, Phase2CachedDictLane)>())
        } else {
            0
        };
        let needs_whole = is_new
            || self
                .lanes
                .get(key)
                .is_some_and(|e| e.lane.retained_bytes() == 0);
        let whole_headroom = if needs_whole {
            estimate_dict_whole_granule_bytes(&raw_part.0)
        } else {
            0
        };
        (
            entry_base,
            baseline
                .saturating_add(entry_base)
                .saturating_add(map_growth)
                .saturating_add(whole_headroom),
        )
    }
}

/// Optional [`vortex::session::SessionVar`] retaining execution-scoped
/// adaptive [`crate::oracle::vortex_scan::PreparedDecodeLane`]s across repeated
/// Phase-2 positional gather requests on the same immutable file.
pub(crate) struct Phase2AdaptiveLaneSession {
    /// Lock-protected per-range dictionary lanes and their independent pool reservation.
    state: Mutex<Phase2AdaptiveLaneState>,
}

impl Phase2AdaptiveLaneSession {
    /// Creates an empty [`Phase2AdaptiveLaneSession`].
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(Phase2AdaptiveLaneState {
                lanes: HashMap::new(),
                reservation: None,
            }),
        }
    }

    /// Returns the total bytes currently retained across all cached lanes,
    /// raw columns, `HashMap` capacity, and whole-granule buffers in this session.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn retained_bytes(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .total_retained_bytes()
    }

    /// Releases every retained lane and whole-granule buffer immediately,
    /// dropping all retained data strictly before releasing its independent
    /// [`FusedReservation`].
    pub(crate) fn clear(&self) {
        let (lanes, reservation) = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for entry in guard.lanes.values_mut() {
                entry.lane.clear();
            }
            let lanes = std::mem::take(&mut guard.lanes);
            let reservation = guard.reservation.take();
            (lanes, reservation)
        };
        drop(lanes);
        drop(reservation);
    }

    /// Pre-admits and probes one single-part dictionary column through its
    /// range-keyed [`PreparedDecodeLane`] under this session's independent
    /// [`FusedReservation`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if memory admission fails or Vortex decoding fails.
    fn probe_or_insert_dict_lane(
        &self,
        key: Phase2LaneKey,
        raw_part: &RawPositionalPart,
        usize_pos: &[usize],
        out_scalars: &mut Vec<vortex::scalar::Scalar>,
        res_template: &FusedReservation,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> DataFusionResult<()> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (entry_base, pre_admit_bytes) = guard.pre_admit_target(&key, raw_part);
        let reservation = guard
            .reservation
            .get_or_insert_with(|| res_template.new_empty());
        reservation.sync_exact(pre_admit_bytes)?;

        let file_id = key.file_id;
        let col_idx = key.col_idx;
        let dict_slice = Some((u32::try_from(col_idx).unwrap_or(u32::MAX), 0_u32));
        let entry = guard
            .lanes
            .entry(key)
            .or_insert_with(|| Phase2CachedDictLane {
                raw_col: raw_part.0.clone(),
                parent_validity: raw_part.1.clone(),
                lane: crate::oracle::vortex_scan::PreparedDecodeLane::new(),
                base_bytes: entry_base,
            });
        let probe_res = entry
            .lane
            .bind(
                &entry.raw_col,
                Some(file_id),
                dict_slice,
                entry.parent_validity.as_ref(),
                exec_ctx,
            )
            .and_then(|_| {
                entry
                    .lane
                    .probe_positions_into(usize_pos, out_scalars, exec_ctx)
            })
            .map_err(|e| DataFusionError::External(Box::new(e)));
        if let Err(err) = probe_res {
            let actual = guard.total_retained_bytes();
            if let Some(res) = guard.reservation.as_mut() {
                let _ = res.sync_exact(actual);
            }
            return Err(err);
        }
        let actual = guard.total_retained_bytes();
        if let Some(res) = guard.reservation.as_mut()
            && let Err(oom) = res.sync_exact(actual)
        {
            for cached in guard.lanes.values_mut() {
                cached.lane.clear();
            }
            let shrunk = guard.total_retained_bytes();
            if let Some(res) = guard.reservation.as_mut() {
                let _ = res.sync_exact(shrunk);
            }
            return Err(oom);
        }
        Ok(())
    }

    /// Returns the independent reservation bytes currently held by this session.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reservation
            .as_ref()
            .map_or(0, FusedReservation::reserved)
    }

    /// Returns the number of distinct range-keyed cached lanes currently held.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn cached_lane_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lanes
            .len()
    }

    /// Returns the adaptive lane report for `(file_id, col_idx)`, when present.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn adaptive_report(
        &self,
        file_id: crate::storage::file_cache::ObjectIdentity,
        col_idx: usize,
    ) -> Option<crate::oracle::vortex_scan::AdaptiveLaneReport> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .lanes
            .iter()
            .filter(|(k, _)| k.file_id == file_id && k.col_idx == col_idx)
            .min_by_key(|(k, _)| k.range_start)
            .map(|(_, entry)| entry.lane.adaptive_report())
    }

    /// Returns the adaptive granule snapshot for `(file_id, col_idx, granule_idx)`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn granule_snapshot(
        &self,
        file_id: crate::storage::file_cache::ObjectIdentity,
        col_idx: usize,
        granule_idx: usize,
    ) -> Option<crate::oracle::vortex_scan::AdaptiveGranuleSnapshot> {
        let granule_u64 = u64::try_from(crate::oracle::vortex_scan::ADAPTIVE_GRANULE_ROWS).ok()?;
        let target_start = u64::try_from(granule_idx).ok()?.checked_mul(granule_u64)?;
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (key, entry) = guard.lanes.iter().find(|(k, _)| {
            k.file_id == file_id
                && k.col_idx == col_idx
                && k.range_start <= target_start
                && target_start < k.range_end
        })?;
        let local_granule =
            usize::try_from(target_start.saturating_sub(key.range_start) / granule_u64).ok()?;
        entry.lane.granule_snapshot(local_granule)
    }
}

impl Drop for Phase2AdaptiveLaneSession {
    fn drop(&mut self) {
        self.clear();
    }
}

impl Debug for Phase2AdaptiveLaneSession {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let count = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lanes
            .len();
        f.debug_struct("Phase2AdaptiveLaneSession")
            .field("cached_lanes", &count)
            .finish()
    }
}

impl vortex::session::SessionVar for Phase2AdaptiveLaneSession {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Returns `true` when Arrow `arrow_dt` matches Vortex `vortex_dt` for
/// lossless Phase-2 positional scalar gathering.
fn arrow_matches_vortex_gather_dtype(
    arrow_dt: &DataType,
    vortex_dt: &vortex::dtype::DType,
) -> bool {
    use vortex::dtype::{DType as Vdt, PType};

    matches!(
        (arrow_dt, vortex_dt),
        (DataType::Int8, Vdt::Primitive(PType::I8, _))
            | (DataType::Int16, Vdt::Primitive(PType::I16, _))
            | (DataType::Int32, Vdt::Primitive(PType::I32, _))
            | (DataType::Int64, Vdt::Primitive(PType::I64, _))
            | (DataType::UInt8, Vdt::Primitive(PType::U8, _))
            | (DataType::UInt16, Vdt::Primitive(PType::U16, _))
            | (DataType::UInt32, Vdt::Primitive(PType::U32, _))
            | (DataType::UInt64, Vdt::Primitive(PType::U64, _))
            | (DataType::Float32, Vdt::Primitive(PType::F32, _))
            | (DataType::Float64, Vdt::Primitive(PType::F64, _))
            | (DataType::Boolean, Vdt::Bool(_))
            | (
                DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View,
                Vdt::Utf8(_),
            )
            | (
                DataType::Binary | DataType::LargeBinary | DataType::BinaryView,
                Vdt::Binary(_),
            )
    )
}

/// Derives the deduplicated Phase-2 gather schema matching `self.opener`'s
/// output columns when `phase2_col_remap` folds duplicate or reordered
/// projections, or returns `output_schema` unchanged when `None`.
fn phase2_gather_schema(
    output_schema: &SchemaRef,
    phase2_col_remap: Option<&[usize]>,
) -> Option<SchemaRef> {
    let Some(remap) = phase2_col_remap else {
        return Some(Arc::clone(output_schema));
    };
    if remap.len() != output_schema.fields().len() || remap.is_empty() {
        return None;
    }
    let num_p2_cols = remap.iter().copied().max()?.checked_add(1)?;
    let mut fields: Vec<Option<Arc<arrow::datatypes::Field>>> = vec![None; num_p2_cols];
    for (out_idx, &p2_idx) in remap.iter().enumerate() {
        let slot = fields.get_mut(p2_idx)?;
        if slot.is_none() {
            *slot = Some(Arc::clone(&output_schema.fields()[out_idx]));
        }
    }
    let resolved: Vec<Arc<arrow::datatypes::Field>> = fields.into_iter().collect::<Option<_>>()?;
    Some(Arc::new(arrow::datatypes::Schema::new(resolved)))
}

/// Returns the Phase-2 gather [`SchemaRef`] when `opened_file` and
/// `output_schema` support direct Phase-2 positional gathering through
/// [`crate::oracle::vortex_scan::CrossPartPositionalGatherer`] /
/// [`crate::oracle::vortex_scan::PreparedDecodeLane`].
fn resolve_phase2_positional_gather_schema(
    vxf: &vortex::file::VortexFile,
    output_schema: &SchemaRef,
    phase2_col_remap: Option<&[usize]>,
    row_ranks: &[(u64, usize)],
) -> Option<SchemaRef> {
    if row_ranks.is_empty() {
        return None;
    }
    let gather_schema = phase2_gather_schema(output_schema, phase2_col_remap)?;
    let row_count = vxf.row_count();
    if row_count == 0 || row_ranks.iter().any(|&(r, _)| r >= row_count) {
        return None;
    }
    let struct_fields = vxf.footer().dtype().as_struct_fields_opt()?;
    let eligible = gather_schema.fields().iter().all(|field| {
        struct_fields
            .field(field.name())
            .is_some_and(|vdt| arrow_matches_vortex_gather_dtype(field.data_type(), &vdt))
    });
    eligible.then_some(gather_schema)
}

/// Counts distinct touched granule ranges (`ADAPTIVE_GRANULE_ROWS`) and the
/// maximum granule row length in a zero-allocation pass over strictly ascending
/// `row_ranks` so callers can pre-admit scratch buffers before allocating.
fn count_touched_granule_ranges(row_ranks: &[(u64, usize)], file_row_count: u64) -> (usize, usize) {
    let granule_u64 = u64::try_from(crate::oracle::vortex_scan::ADAPTIVE_GRANULE_ROWS)
        .expect("ADAPTIVE_GRANULE_ROWS fits u64");
    let mut range_count = 0_usize;
    let mut max_granule_rows = 0_usize;
    let mut prev_start: Option<u64> = None;
    for &(row_idx, _) in row_ranks {
        let g_start = (row_idx / granule_u64).saturating_mul(granule_u64);
        if prev_start != Some(g_start) {
            prev_start = Some(g_start);
            range_count = range_count.saturating_add(1);
            let g_end = g_start.saturating_add(granule_u64).min(file_row_count);
            let len = usize::try_from(g_end.saturating_sub(g_start)).unwrap_or(0);
            max_granule_rows = max_granule_rows.max(len);
        }
    }
    (range_count, max_granule_rows)
}

/// Computes distinct touched granule row ranges (`ADAPTIVE_GRANULE_ROWS`) and
/// remapped local global positions for strictly ascending `row_ranks` after
/// `range_count` has been pre-admitted.
fn build_touched_granule_ranges(
    row_ranks: &[(u64, usize)],
    file_row_count: u64,
    range_count: usize,
) -> (Vec<std::ops::Range<u64>>, Vec<u64>) {
    let granule_u64 = u64::try_from(crate::oracle::vortex_scan::ADAPTIVE_GRANULE_ROWS)
        .expect("ADAPTIVE_GRANULE_ROWS fits u64");
    let mut ranges: Vec<std::ops::Range<u64>> = Vec::with_capacity(range_count);
    let mut positions = Vec::with_capacity(row_ranks.len());
    let mut cumulative_rows = 0_u64;
    let mut current_start = 0_u64;
    for &(row_idx, _) in row_ranks {
        let g_start = (row_idx / granule_u64).saturating_mul(granule_u64);
        let g_end = g_start.saturating_add(granule_u64).min(file_row_count);
        let need_push = ranges.last().is_none_or(|prev| prev.start != g_start);
        if need_push {
            if let Some(prev) = ranges.last() {
                cumulative_rows =
                    cumulative_rows.saturating_add(prev.end.saturating_sub(prev.start));
            }
            current_start = g_start;
            ranges.push(g_start..g_end);
        }
        positions.push(cumulative_rows.saturating_add(row_idx.saturating_sub(current_start)));
    }
    (ranges, positions)
}

/// Converts gathered primitive `i64` values and validity flags into an Arrow
/// `Int64Array` preserving exact nullability.
fn i64_values_to_arrow_array(
    field: &arrow::datatypes::Field,
    vals: &[i64],
    valid: &[bool],
) -> ArrayRef {
    let mut builder = Int64Builder::with_capacity(vals.len());
    if !field.is_nullable() && valid.iter().all(|&v| v) {
        builder.append_slice(vals);
    } else {
        for (&val, &is_valid) in vals.iter().zip(valid.iter()) {
            if is_valid {
                builder.append_value(val);
            } else {
                builder.append_null();
            }
        }
    }
    Arc::new(builder.finish())
}

/// Converts gathered numeric/boolean [`vortex::scalar::Scalar`]s into an Arrow
/// array matching `dt`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `dt` is unsupported.
fn primitive_scalars_to_arrow(
    dt: &DataType,
    scalars: &[vortex::scalar::Scalar],
) -> DataFusionResult<ArrayRef> {
    let n = scalars.len();
    match dt {
        DataType::Int8 => {
            let mut b = Int8Builder::with_capacity(n);
            for s in scalars {
                b.append_option(s.as_primitive_opt().and_then(|p| p.typed_value::<i8>()));
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Int16 => {
            let mut b = Int16Builder::with_capacity(n);
            for s in scalars {
                b.append_option(s.as_primitive_opt().and_then(|p| p.typed_value::<i16>()));
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Int32 => {
            let mut b = Int32Builder::with_capacity(n);
            for s in scalars {
                b.append_option(s.as_primitive_opt().and_then(|p| p.typed_value::<i32>()));
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Int64 => {
            let mut b = Int64Builder::with_capacity(n);
            for s in scalars {
                b.append_option(s.as_primitive_opt().and_then(|p| p.typed_value::<i64>()));
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::UInt8 => {
            let mut b = UInt8Builder::with_capacity(n);
            for s in scalars {
                b.append_option(s.as_primitive_opt().and_then(|p| p.typed_value::<u8>()));
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::UInt16 => {
            let mut b = UInt16Builder::with_capacity(n);
            for s in scalars {
                b.append_option(s.as_primitive_opt().and_then(|p| p.typed_value::<u16>()));
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::UInt32 => {
            let mut b = UInt32Builder::with_capacity(n);
            for s in scalars {
                b.append_option(s.as_primitive_opt().and_then(|p| p.typed_value::<u32>()));
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::UInt64 => {
            let mut b = UInt64Builder::with_capacity(n);
            for s in scalars {
                b.append_option(s.as_primitive_opt().and_then(|p| p.typed_value::<u64>()));
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Float32 => {
            let mut b = Float32Builder::with_capacity(n);
            for s in scalars {
                b.append_option(s.as_primitive_opt().and_then(|p| p.typed_value::<f32>()));
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Float64 => {
            let mut b = Float64Builder::with_capacity(n);
            for s in scalars {
                b.append_option(s.as_primitive_opt().and_then(|p| p.typed_value::<f64>()));
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Boolean => {
            let mut b = BooleanBuilder::with_capacity(n);
            for s in scalars {
                b.append_option(s.as_bool_opt().and_then(|v| v.value()));
            }
            Ok(Arc::new(b.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported primitive gather type {other:?}"
        ))),
    }
}

/// Converts gathered [`vortex::scalar::Scalar`]s into an Arrow array matching
/// `dt` (primitive, boolean, UTF-8, or binary).
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `dt` is unsupported.
fn scalars_to_arrow_array(
    dt: &DataType,
    scalars: &[vortex::scalar::Scalar],
) -> DataFusionResult<ArrayRef> {
    let n = scalars.len();
    match dt {
        DataType::Utf8 => {
            let mut b = StringBuilder::with_capacity(n, n.saturating_mul(16));
            for s in scalars {
                match s.as_utf8_opt().and_then(|u| u.value()) {
                    Some(v) => b.append_value(v.as_str()),
                    None => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeUtf8 => {
            let mut b = LargeStringBuilder::with_capacity(n, n.saturating_mul(16));
            for s in scalars {
                match s.as_utf8_opt().and_then(|u| u.value()) {
                    Some(v) => b.append_value(v.as_str()),
                    None => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Utf8View => {
            let mut b = StringViewBuilder::with_capacity(n);
            for s in scalars {
                match s.as_utf8_opt().and_then(|u| u.value()) {
                    Some(v) => b.append_value(v.as_str()),
                    None => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Binary => {
            let mut b = BinaryBuilder::with_capacity(n, n.saturating_mul(16));
            for s in scalars {
                match s.as_binary_opt().and_then(|u| u.value()) {
                    Some(v) => b.append_value(v.as_slice()),
                    None => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeBinary => {
            let mut b = LargeBinaryBuilder::with_capacity(n, n.saturating_mul(16));
            for s in scalars {
                match s.as_binary_opt().and_then(|u| u.value()) {
                    Some(v) => b.append_value(v.as_slice()),
                    None => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::BinaryView => {
            let mut b = BinaryViewBuilder::with_capacity(n);
            for s in scalars {
                match s.as_binary_opt().and_then(|u| u.value()) {
                    Some(v) => b.append_value(v.as_slice()),
                    None => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        other => primitive_scalars_to_arrow(other, scalars),
    }
}

/// Multiplies `a` by `b`, failing closed with [`DataFusionError::ResourcesExhausted`]
/// on integer overflow during Phase-2 positional scratch accounting.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `a * b` overflows `usize`.
fn checked_scratch_mul(a: usize, b: usize) -> DataFusionResult<usize> {
    a.checked_mul(b).ok_or_else(|| {
        DataFusionError::ResourcesExhausted(
            "VortexTopKScanExec Phase 2 positional scratch size overflow".to_owned(),
        )
    })
}

/// Adds `a` and `b`, failing closed with [`DataFusionError::ResourcesExhausted`]
/// on integer overflow during Phase-2 positional scratch accounting.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `a + b` overflows `usize`.
fn checked_scratch_add(a: usize, b: usize) -> DataFusionResult<usize> {
    a.checked_add(b).ok_or_else(|| {
        DataFusionError::ResourcesExhausted(
            "VortexTopKScanExec Phase 2 positional scratch size overflow".to_owned(),
        )
    })
}

/// Projects the post-push capacity of a `Vec` with `len` items and capacity
/// `cap`, failing closed on overflow.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if doubling `cap` overflows `usize`.
fn projected_vec_capacity(len: usize, cap: usize) -> DataFusionResult<usize> {
    if len < cap {
        return Ok(cap);
    }
    if cap == 0 {
        Ok(4)
    } else {
        checked_scratch_mul(cap, 2)
    }
}

/// Computes total backing bytes of the inner `Vec<RawPositionalPart>` vectors
/// in `per_col`, either projected across one additional push per column
/// (`project_push == true`) or using exact current capacities (`false`).
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on integer overflow.
fn column_parts_vec_bytes(
    per_col: &ColumnPositionalParts,
    project_push: bool,
) -> DataFusionResult<usize> {
    let elem_bytes = size_of::<RawPositionalPart>();
    let mut total = 0_usize;
    for col_vec in per_col {
        let cap = if project_push {
            projected_vec_capacity(col_vec.len(), col_vec.capacity())?
        } else {
            col_vec.capacity()
        };
        let bytes = checked_scratch_mul(cap, elem_bytes)?;
        total = checked_scratch_add(total, bytes)?;
    }
    Ok(total)
}

/// Computes exact checked scratch bytes for Phase-2 positional gathering given
/// `range_count`, actual/projected `part_count` (which may exceed `range_count`
/// when ranges yield multiple Vortex chunks), `max_granule_rows`, and
/// `row_count`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if any byte calculation
/// overflows `usize`.
fn compute_positional_scratch_bytes(
    gather_schema: &SchemaRef,
    range_count: usize,
    part_count: usize,
    max_granule_rows: usize,
    row_count: usize,
) -> DataFusionResult<usize> {
    let num_cols = gather_schema.fields().len();
    let range_bytes = checked_scratch_mul(range_count, size_of::<std::ops::Range<u64>>())?;
    let pos_u64_bytes = checked_scratch_mul(row_count, size_of::<u64>())?;
    let pos_usize_bytes = checked_scratch_mul(row_count, size_of::<usize>())?;
    let range_and_pos = checked_scratch_add(
        checked_scratch_add(range_bytes, pos_u64_bytes)?,
        pos_usize_bytes,
    )?;

    let per_col_fixed = checked_scratch_add(
        checked_scratch_add(size_of::<&str>(), size_of::<ArrayRef>())?,
        size_of::<Vec<RawPositionalPart>>(),
    )?;
    let col_spine = checked_scratch_mul(num_cols, per_col_fixed)?;
    let gather_parts = checked_scratch_mul(
        part_count,
        size_of::<crate::oracle::vortex_scan::GatherPartColumn>(),
    )?;

    let gatherer_scratch =
        crate::oracle::vortex_scan::CrossPartPositionalGatherer::checked_estimate_scratch_bytes(
            part_count, row_count,
        )
        .ok_or_else(|| {
            DataFusionError::ResourcesExhausted(
                "VortexTopKScanExec Phase 2 gatherer scratch size overflow".to_owned(),
            )
        })?;
    let row_scratch_unit = checked_scratch_add(
        size_of::<vortex::scalar::Scalar>(),
        checked_scratch_add(size_of::<i64>(), size_of::<bool>())?,
    )?;
    let row_scratch = checked_scratch_mul(row_count, row_scratch_unit)?;

    let mut width_sum = 0_usize;
    for field in gather_schema.fields() {
        width_sum =
            checked_scratch_add(width_sum, field.data_type().primitive_width().unwrap_or(0))?;
    }
    let fixed_granule = checked_scratch_mul(width_sum, max_granule_rows)?;

    let s1 = checked_scratch_add(range_and_pos, col_spine)?;
    let s2 = checked_scratch_add(s1, gather_parts)?;
    let s3 = checked_scratch_add(s2, gatherer_scratch)?;
    let s4 = checked_scratch_add(s3, row_scratch)?;
    checked_scratch_add(s4, fixed_granule)
}

/// One raw scanned Vortex column chunk paired with its optional parent struct
/// validity mask.
type RawPositionalPart = (vortex::array::ArrayRef, Option<vortex::mask::Mask>);

/// Per-output-column list of scanned [`RawPositionalPart`] chunks.
type ColumnPositionalParts = Vec<Vec<RawPositionalPart>>;

/// Footer-derived uncompressed-size state for Phase 2 payload pre-admission.
enum Phase2FooterBound {
    /// Pre-open stage before touching object storage (uses physical file size
    /// floored by `64 B/value`).
    PreOpen,
    /// Proven exact uncompressed byte total for all projected variable-length
    /// and nested columns from the Vortex footer's `UncompressedSizeInBytes`
    /// metadata.
    UncompressedBytes(usize),
}

/// Estimates a decoded byte upper bound for one Phase 2 file gather over
/// `row_count` selected rows BEFORE materializing the batch.
///
/// Fixed-width columns are bounded by their exact per-row Arrow buffer widths
/// plus null validity bitmaps. Variable-length and nested columns reserve their
/// exact per-row structural buffers (offsets, views, validity) plus a payload
/// bound governed by `footer_bound`.
fn estimate_phase2_payload_bytes(
    output_schema: &SchemaRef,
    phase2_col_remap: Option<&[usize]>,
    row_count: usize,
    file_size_bytes: usize,
    footer_bound: Phase2FooterBound,
) -> usize {
    if row_count == 0 {
        return 0;
    }
    let validity_bytes = row_count.div_ceil(8);
    let mut seen_p2_cols: Vec<usize> = Vec::new();
    let mut fixed_and_overhead_bytes = 0usize;
    let mut varlen_or_nested_cols = 0usize;
    for (out_idx, field) in output_schema.fields().iter().enumerate() {
        if let Some(remap) = phase2_col_remap {
            let p2_idx = remap[out_idx];
            if seen_p2_cols.contains(&p2_idx) {
                continue;
            }
            seen_p2_cols.push(p2_idx);
        }
        let field_validity = if field.is_nullable() {
            validity_bytes
        } else {
            0
        };
        let col_overhead = match field.data_type() {
            DataType::Utf8 | DataType::Binary => {
                varlen_or_nested_cols = varlen_or_nested_cols.saturating_add(1);
                row_count
                    .saturating_add(1)
                    .saturating_mul(size_of::<i32>())
                    .saturating_add(field_validity)
            }
            DataType::LargeUtf8 | DataType::LargeBinary => {
                varlen_or_nested_cols = varlen_or_nested_cols.saturating_add(1);
                row_count
                    .saturating_add(1)
                    .saturating_mul(size_of::<i64>())
                    .saturating_add(field_validity)
            }
            DataType::Utf8View | DataType::BinaryView => {
                varlen_or_nested_cols = varlen_or_nested_cols.saturating_add(1);
                row_count.saturating_mul(16).saturating_add(field_validity)
            }
            DataType::Boolean => row_count.div_ceil(8).saturating_add(field_validity),
            DataType::FixedSizeBinary(w) => row_count
                .saturating_mul(usize::try_from(*w).unwrap_or(0))
                .saturating_add(field_validity),
            other => {
                if let Some(width) = other.primitive_width() {
                    row_count
                        .saturating_mul(width)
                        .saturating_add(field_validity)
                } else {
                    varlen_or_nested_cols = varlen_or_nested_cols.saturating_add(1);
                    row_count
                        .saturating_mul(size_of::<i64>())
                        .saturating_add(field_validity)
                }
            }
        };
        fixed_and_overhead_bytes = fixed_and_overhead_bytes.saturating_add(col_overhead);
    }
    let varlen_payload_bound = if varlen_or_nested_cols > 0 {
        let compressed_floor = varlen_or_nested_cols
            .saturating_mul(row_count)
            .saturating_mul(64);
        match footer_bound {
            Phase2FooterBound::UncompressedBytes(uncompressed_bytes) => {
                uncompressed_bytes.max(file_size_bytes)
            }
            Phase2FooterBound::PreOpen => file_size_bytes.max(compressed_floor),
        }
    } else {
        0
    };
    fixed_and_overhead_bytes.saturating_add(varlen_payload_bound)
}

/// Shared query-scoped Phase 2 gather owner binding the file opener, store,
/// Vortex session, compacted winning file handles, output projection, metrics,
/// and cancellation token.
struct Phase2GatherContext {
    /// Phase 2 Vortex file opener projected to output columns.
    opener: Arc<dyn FileOpener>,
    /// Object store backing the winning physical files.
    object_store: Arc<dyn datafusion::object_store::ObjectStore>,
    /// Vortex session used for fallback footer reads.
    vortex_session: VortexSession,
    /// Compacted winning file handles and retained Phase 1 footers.
    handles: Arc<Phase2FileHandles>,
    /// Final projected output schema.
    output_schema: SchemaRef,
    /// Optional column remap for folded projections.
    phase2_col_remap: Option<Vec<usize>>,
    /// Projected variable-length/nested column names requiring footer pre-admission.
    phase2_varlen_col_names: Arc<[String]>,
    /// Optional diagnostic counter for `Selection::IncludeByIndex` selected rows.
    phase2_selected_rows_metric: Option<Count>,
    /// Substrate counters updated across Phase 2 file opens and scans.
    substrate: TopKSubstrateMetrics,
    /// Cancellation token polled around async IO boundaries.
    cancel: CancellationToken,
}

impl Phase2GatherContext {
    /// Performs Stage 2 footer-based pre-admission for variable-length and
    /// nested columns BEFORE opening the Phase 2 payload stream.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, footer open failure,
    /// missing `UncompressedSizeInBytes` metadata, or pool exhaustion.
    async fn pre_admit_footer_bound(
        &self,
        base_file: &PartitionedFile,
        opened_file: Option<&Arc<vortex::file::VortexFile>>,
        row_count: usize,
        pre_open_est: usize,
        with_sel_base: usize,
        res: &mut FusedReservation,
    ) -> DataFusionResult<usize> {
        if self.phase2_varlen_col_names.is_empty() || row_count == 0 {
            return Ok(pre_open_est);
        }
        let uncompressed_opt = if let Some(vxf) = opened_file {
            footer_varlen_uncompressed_bytes(vxf.footer(), &self.phase2_varlen_col_names)
        } else {
            let open_footer_fut = crate::oracle::vortex_scan::open_session_footer(
                &self.vortex_session,
                &self.object_store,
                base_file,
            );
            let footer = tokio::select! {
                biased;
                () = self.cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                opened = open_footer_fut => opened?,
            };
            self.substrate.files_opened.add(1);
            let uncompressed =
                footer_varlen_uncompressed_bytes(&footer, &self.phase2_varlen_col_names);
            drop(footer);
            uncompressed
        };
        let Some(uncompressed_bytes) = uncompressed_opt else {
            return Err(DataFusionError::ResourcesExhausted(format!(
                "VortexTopKScanExec[phase2_fetch]: refusing Phase-2 payload materialization for {} because footer lacks exact UncompressedSizeInBytes statistics for all projected variable-length/nested columns ({:?})",
                base_file.object_meta.location, self.phase2_varlen_col_names
            )));
        };
        let file_size_bytes = usize::try_from(base_file.object_meta.size).unwrap_or(usize::MAX);
        let decoded_est = estimate_phase2_payload_bytes(
            &self.output_schema,
            self.phase2_col_remap.as_deref(),
            row_count,
            file_size_bytes,
            Phase2FooterBound::UncompressedBytes(uncompressed_bytes),
        )
        .max(pre_open_est);
        res.sync_exact(with_sel_base.saturating_add(decoded_est))?;
        Ok(decoded_est)
    }

    /// Fetches the strictly ascending `row_ranks` rows from winning file
    /// `win_idx` via one coalesced `Selection::IncludeByIndex` scan, reusing
    /// any Phase-1 retained [`vortex::file::VortexFile`] handle without
    /// intermediate batch concatenation.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if the file cannot be opened/read, if
    /// `self.cancel` triggers, if memory reservation exceeds the pool limit, or
    /// if the returned row count does not match `row_ranks.len()`.
    async fn fetch_file(
        &self,
        win_idx: usize,
        row_ranks: Vec<(u64, usize)>,
        res: &mut FusedReservation,
        base_retained_bytes: usize,
    ) -> DataFusionResult<Phase2FetchedFile> {
        check_cancelled(Some(&self.cancel))?;
        let base_file = &self.handles.winning_files[win_idx];
        let opened_file = self.handles.opened_files[win_idx].as_ref();
        let sel_bytes = row_ranks.len().saturating_mul(size_of::<u64>());
        let file_size_bytes = usize::try_from(base_file.object_meta.size).unwrap_or(usize::MAX);
        let pre_open_est = estimate_phase2_payload_bytes(
            &self.output_schema,
            self.phase2_col_remap.as_deref(),
            row_ranks.len(),
            file_size_bytes,
            Phase2FooterBound::PreOpen,
        );
        let with_sel_base = base_retained_bytes.saturating_add(sel_bytes);
        res.sync_exact(with_sel_base.saturating_add(pre_open_est))?;

        let est_payload_bytes = self
            .pre_admit_footer_bound(
                base_file,
                opened_file,
                row_ranks.len(),
                pre_open_est,
                with_sel_base,
                res,
            )
            .await?;

        if let Some(vxf) = opened_file
            && let Some(gather_schema) = resolve_phase2_positional_gather_schema(
                vxf,
                &self.output_schema,
                self.phase2_col_remap.as_deref(),
                &row_ranks,
            )
        {
            return self
                .fetch_file_positional(
                    base_file,
                    vxf,
                    gather_schema,
                    row_ranks,
                    res,
                    Phase2PositionalBudget {
                        base_retained_bytes,
                        with_sel_base,
                        est_payload_bytes,
                    },
                )
                .await;
        }

        let sorted_indices: Vec<u64> = row_ranks.iter().map(|&(r, _)| r).collect();
        let strict = StrictSortedBuffer::try_new(Buffer::from(sorted_indices))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let selection = Selection::IncludeByIndex(strict);
        let mut file = base_file.clone();
        file.range = None;
        let _ = std::mem::take(&mut file.extensions);
        let file = file.with_extension(VortexAccessPlan::default().with_selection(selection));

        if let Some(counter) = &self.phase2_selected_rows_metric
            && let Some(selected_rows) =
                file.extensions
                    .get::<VortexAccessPlan>()
                    .and_then(|plan| match plan.selection() {
                        Some(Selection::IncludeByIndex(indices)) => Some(indices.len()),
                        _ => None,
                    })
        {
            counter.add(selected_rows);
        }

        let open_fut = self.opener.open(file)?;
        let mut stream = tokio::select! {
            biased;
            () = self.cancel.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            opened = open_fut => opened?,
        };
        let (file_batches, file_batches_bytes, total_rows) = self
            .drain_file_stream(&mut stream, with_sel_base, est_payload_bytes, res)
            .await?;
        drop(stream);
        if total_rows != row_ranks.len() {
            return Err(DataFusionError::Execution(format!(
                "VortexTopKScanExec Phase 2 row count mismatch: expected {}, got {total_rows}",
                row_ranks.len()
            )));
        }
        let file_batches_vec_bytes = file_batches
            .capacity()
            .saturating_mul(size_of::<RecordBatch>());
        res.sync_exact(
            base_retained_bytes
                .saturating_add(file_batches_bytes)
                .saturating_add(file_batches_vec_bytes),
        )?;
        Ok(Phase2FetchedFile {
            batches: file_batches,
            row_ranks,
            batch_bytes: file_batches_bytes,
            batches_vec_bytes: file_batches_vec_bytes,
        })
    }

    /// Scans only the touched granule row ranges `ranges` from the already-opened
    /// `vxf` handle projected to `gather_schema`, polling `self.cancel` around
    /// every stream item and charging retained encoded chunk bytes into
    /// independent `parts_res` before retaining.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, Vortex scan failure, or
    /// pool exhaustion.
    async fn scan_touched_granule_parts(
        &self,
        vxf: &vortex::file::VortexFile,
        gather_schema: &SchemaRef,
        ranges: &[std::ops::Range<u64>],
        parts_res: &mut FusedReservation,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> DataFusionResult<ColumnPositionalParts> {
        use vortex::array::arrays::StructArray;
        use vortex::array::arrays::struct_::StructArrayExt as _;

        let names: Vec<&str> = gather_schema
            .fields()
            .iter()
            .map(|f| f.name().as_str())
            .collect();
        let projection = vortex::expr::select(names, vortex::expr::root())
            .bind(vxf.dtype())
            .and_then(|e| e.optimize_recursive())
            .map_err(|e| DataFusionError::External(Box::new(e)))?;

        let num_cols = gather_schema.fields().len();
        let mut per_col: ColumnPositionalParts = (0..num_cols).map(|_| Vec::new()).collect();
        let mut chunks_bytes = 0_usize;

        for range in ranges {
            check_cancelled(Some(&self.cancel))?;
            let mut stream = vxf
                .scan()
                .map_err(|e| DataFusionError::External(Box::new(e)))?
                .with_projection(projection.clone())
                .with_row_range(range.clone())
                .with_ordered(true)
                .into_array_stream()
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            loop {
                let next_item = tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    item = stream.next() => item,
                };
                let Some(item) = next_item else {
                    break;
                };
                let chunk = item.map_err(|e| DataFusionError::External(Box::new(e)))?;
                if chunk.is_empty() {
                    continue;
                }
                let chunk_bytes = usize::try_from(chunk.nbytes()).map_err(|_| {
                    DataFusionError::ResourcesExhausted(
                        "VortexTopKScanExec Phase 2 chunk byte size overflow".to_owned(),
                    )
                })?;
                let mut next_chunks_bytes = checked_scratch_add(chunks_bytes, chunk_bytes)?;
                let projected_vec_bytes = column_parts_vec_bytes(&per_col, true)?;
                parts_res
                    .sync_exact(checked_scratch_add(next_chunks_bytes, projected_vec_bytes)?)?;
                let struct_arr = chunk
                    .execute::<StructArray>(exec_ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let smask = struct_arr
                    .as_ref()
                    .validity()
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                    .execute_mask(struct_arr.len(), exec_ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let parent_opt = (!smask.all_true()).then_some(smask);
                if parent_opt.is_some() {
                    let mask_bytes = struct_arr.len().div_ceil(8);
                    next_chunks_bytes = checked_scratch_add(next_chunks_bytes, mask_bytes)?;
                    parts_res
                        .sync_exact(checked_scratch_add(next_chunks_bytes, projected_vec_bytes)?)?;
                }
                for (ci, col_vec) in per_col.iter_mut().enumerate() {
                    col_vec.push((struct_arr.unmasked_field(ci).clone(), parent_opt.clone()));
                }
                chunks_bytes = next_chunks_bytes;
                let actual_vec_bytes = column_parts_vec_bytes(&per_col, false)?;
                parts_res.sync_exact(checked_scratch_add(chunks_bytes, actual_vec_bytes)?)?;
            }
        }
        Ok(per_col)
    }

    /// Gathers one eligible output column via either a range-keyed
    /// execution-scoped adaptive [`crate::oracle::vortex_scan::PreparedDecodeLane`]
    /// (for single-range dictionary columns) or
    /// [`crate::oracle::vortex_scan::CrossPartPositionalGatherer`] (decoding
    /// each touched granule strictly once).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on pool exhaustion, decode failure, bounds
    /// error, or Arrow conversion error.
    fn gather_one_positional_column(
        &self,
        col_target: (
            &arrow::datatypes::Field,
            usize,
            crate::storage::file_cache::ObjectIdentity,
        ),
        col_inputs: (&[RawPositionalPart], &[std::ops::Range<u64>], &[u64]),
        scratch: &mut Phase2PositionalScratch,
        res_template: &FusedReservation,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> DataFusionResult<ArrayRef> {
        use vortex::array::arrays::Dict;
        use vortex::session::SessionExt as _;

        let (field, col_idx, file_id) = col_target;
        let (raw_parts, touched_ranges, gather_positions) = col_inputs;
        let single_range = (touched_ranges.len() == 1).then(|| &touched_ranges[0]);
        let is_single_range_dict = single_range.is_some_and(|r| {
            raw_parts.len() == 1
                && raw_parts[0].0.as_opt::<Dict>().is_some()
                && usize::try_from(r.end.saturating_sub(r.start))
                    .is_ok_and(|expected_len| raw_parts[0].0.len() == expected_len)
        });
        if is_single_range_dict
            && let Some(range) = single_range
            && let Some(lane_session) = self.vortex_session.get_opt::<Phase2AdaptiveLaneSession>()
        {
            scratch.usize_pos.clear();
            scratch.usize_pos.extend(
                gather_positions
                    .iter()
                    .map(|&p| usize::try_from(p).expect("validated position fits usize")),
            );
            let key = Phase2LaneKey {
                file_id,
                col_idx,
                col_name: field.name().clone(),
                range_start: range.start,
                range_end: range.end,
            };
            lane_session.probe_or_insert_dict_lane(
                key,
                &raw_parts[0],
                &scratch.usize_pos,
                &mut scratch.scalars,
                res_template,
                exec_ctx,
            )?;
            return scalars_to_arrow_array(field.data_type(), &scratch.scalars);
        }

        scratch.parts.clear();
        scratch.parts.reserve_exact(raw_parts.len());
        scratch.parts.extend(raw_parts.iter().map(|(arr, parent)| {
            crate::oracle::vortex_scan::GatherPartColumn::new(arr.clone(), parent.clone())
        }));
        if field.data_type() == &DataType::Int64 {
            scratch
                .gatherer
                .gather_i64_positions_into(
                    &scratch.parts,
                    gather_positions,
                    &mut scratch.i64_vals,
                    &mut scratch.i64_valid,
                    exec_ctx,
                )
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            return Ok(i64_values_to_arrow_array(
                field,
                &scratch.i64_vals,
                &scratch.i64_valid,
            ));
        }
        scratch
            .gatherer
            .gather_positions_into(
                &scratch.parts,
                gather_positions,
                &mut scratch.scalars,
                exec_ctx,
            )
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        scalars_to_arrow_array(field.data_type(), &scratch.scalars)
    }

    /// Syncs `scratch_res` to cover range buffers, per-column spines,
    /// `GatherPartColumn` storage, `CrossPartPositionalGatherer` resolution
    /// scratch for `part_count` actual/projected chunks, and decoded granule
    /// upper bounds BEFORE allocating or growing scratch buffers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on arithmetic overflow
    /// or if reserving exceeds the query memory pool.
    fn sync_positional_scratch(
        gather_schema: &SchemaRef,
        range_count: usize,
        part_count: usize,
        max_granule_rows: usize,
        row_count: usize,
        scratch_res: &mut FusedReservation,
    ) -> DataFusionResult<()> {
        let total_scratch_bytes = compute_positional_scratch_bytes(
            gather_schema,
            range_count,
            part_count,
            max_granule_rows,
            row_count,
        )?;
        scratch_res.sync_exact(total_scratch_bytes)
    }

    /// Gathers every column in `gather_schema` from `per_col_parts` using
    /// shared scratch buffers, dynamically syncing `scratch_res` before any
    /// per-part vector or resolution-scratch growth and syncing `res` before
    /// retaining each output column.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, pool exhaustion, or decode
    /// failure.
    fn gather_positional_columns(
        &self,
        gather_schema: &SchemaRef,
        file_id: crate::storage::file_cache::ObjectIdentity,
        inputs: (&ColumnPositionalParts, &[std::ops::Range<u64>], &[u64]),
        limits: (usize, Phase2PositionalBudget),
        reservations: (&mut FusedReservation, &mut FusedReservation),
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> DataFusionResult<Vec<ArrayRef>> {
        let (per_col_parts, touched_ranges, gather_positions) = inputs;
        let (max_granule_rows, budget) = limits;
        let (res, scratch_res) = reservations;
        let row_count = gather_positions.len();
        let mut scratch = Phase2PositionalScratch::default();
        let mut admitted_part_cap = 0_usize;
        let mut arrow_cols = Vec::with_capacity(gather_schema.fields().len());
        let mut retained_arrow_bytes = 0_usize;
        for (col_idx, raw_parts) in per_col_parts.iter().enumerate() {
            check_cancelled(Some(&self.cancel))?;
            let needed_parts = raw_parts.len().max(scratch.parts.capacity());
            if needed_parts > admitted_part_cap {
                Self::sync_positional_scratch(
                    gather_schema,
                    touched_ranges.len(),
                    needed_parts,
                    max_granule_rows,
                    row_count,
                    scratch_res,
                )?;
                admitted_part_cap = needed_parts;
            }
            let col_arr = self.gather_one_positional_column(
                (gather_schema.field(col_idx), col_idx, file_id),
                (raw_parts, touched_ranges, gather_positions),
                &mut scratch,
                res,
                exec_ctx,
            )?;
            if scratch.parts.capacity() > admitted_part_cap {
                admitted_part_cap = scratch.parts.capacity();
                Self::sync_positional_scratch(
                    gather_schema,
                    touched_ranges.len(),
                    admitted_part_cap,
                    max_granule_rows,
                    row_count,
                    scratch_res,
                )?;
            }
            retained_arrow_bytes =
                retained_arrow_bytes.saturating_add(col_arr.get_array_memory_size());
            res.sync_exact(
                budget
                    .with_sel_base
                    .saturating_add(budget.est_payload_bytes.max(retained_arrow_bytes)),
            )?;
            arrow_cols.push(col_arr);
        }
        drop(scratch);
        Ok(arrow_cols)
    }

    /// Executes eligible Phase-2 positional gathering through
    /// [`crate::oracle::vortex_scan::CrossPartPositionalGatherer`] and
    /// [`crate::oracle::vortex_scan::PreparedDecodeLane`], pre-admitting
    /// scratch, scanned chunks, adaptive lanes, and output batches under
    /// independent reservations held strictly through final consumption while
    /// reusing the already-opened `vxf` handle and honoring `self.cancel`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, pool exhaustion, scan or
    /// decode failure, or output row-count mismatch.
    async fn fetch_file_positional(
        &self,
        base_file: &PartitionedFile,
        vxf: &vortex::file::VortexFile,
        gather_schema: SchemaRef,
        row_ranks: Vec<(u64, usize)>,
        res: &mut FusedReservation,
        budget: Phase2PositionalBudget,
    ) -> DataFusionResult<Phase2FetchedFile> {
        check_cancelled(Some(&self.cancel))?;
        let file_id = crate::storage::file_cache::ObjectIdentity::from_path(
            base_file.object_meta.location.as_ref(),
            base_file.object_meta.e_tag.as_deref(),
        );
        let (range_count, max_granule_rows) =
            count_touched_granule_ranges(&row_ranks, vxf.row_count());
        let mut scratch_res = res.new_empty();
        Self::sync_positional_scratch(
            &gather_schema,
            range_count,
            0,
            max_granule_rows,
            row_ranks.len(),
            &mut scratch_res,
        )?;
        let (touched_ranges, gather_positions) =
            build_touched_granule_ranges(&row_ranks, vxf.row_count(), range_count);

        if let Some(counter) = &self.phase2_selected_rows_metric {
            counter.add(row_ranks.len());
        }

        let mut exec_ctx = self.vortex_session.create_execution_ctx();
        let mut parts_res = res.new_empty();
        let per_col_parts = self
            .load_or_scan_positional_parts(
                vxf,
                file_id,
                &gather_schema,
                &touched_ranges,
                &mut parts_res,
                &mut exec_ctx,
            )
            .await?;

        let arrow_cols = self.gather_positional_columns(
            &gather_schema,
            file_id,
            (&per_col_parts, &touched_ranges, &gather_positions),
            (max_granule_rows, budget),
            (res, &mut scratch_res),
            &mut exec_ctx,
        )?;
        drop(gather_positions);
        drop(touched_ranges);
        drop(per_col_parts);
        drop(exec_ctx);
        drop(parts_res);
        drop(scratch_res);

        let batch = RecordBatch::try_new(gather_schema, arrow_cols)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        if batch.num_rows() != row_ranks.len() {
            return Err(DataFusionError::Execution(format!(
                "VortexTopKScanExec Phase 2 positional gather row count mismatch: expected {}, got {}",
                row_ranks.len(),
                batch.num_rows()
            )));
        }
        let batch_bytes = batch.get_array_memory_size();
        let batches = vec![batch];
        let batches_vec_bytes = batches.capacity().saturating_mul(size_of::<RecordBatch>());
        res.sync_exact(
            budget
                .base_retained_bytes
                .saturating_add(batch_bytes)
                .saturating_add(batches_vec_bytes),
        )?;
        #[cfg(test)]
        PHASE2_POSITIONAL_GATHER_CALLS.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(Phase2FetchedFile {
            batches,
            row_ranks,
            batch_bytes,
            batches_vec_bytes,
        })
    }

    /// Loads cached adaptive dictionary parts for `file_id` matching the exact
    /// touched range, or scans the touched granule ranges directly from the
    /// already-supplied `vxf` handle without reopening object storage.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, pool exhaustion, or Vortex
    /// scan error.
    async fn load_or_scan_positional_parts(
        &self,
        vxf: &vortex::file::VortexFile,
        file_id: crate::storage::file_cache::ObjectIdentity,
        gather_schema: &SchemaRef,
        touched_ranges: &[std::ops::Range<u64>],
        parts_res: &mut FusedReservation,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> DataFusionResult<ColumnPositionalParts> {
        if let Some(parts) =
            self.try_load_cached_adaptive_parts(file_id, gather_schema, touched_ranges, parts_res)?
        {
            return Ok(parts);
        }
        self.scan_touched_granule_parts(vxf, gather_schema, touched_ranges, parts_res, exec_ctx)
            .await
    }

    /// Reuses already-cached single-range adaptive dictionary columns from
    /// [`Phase2AdaptiveLaneSession`] when every projected column is cached for
    /// the exact `(file_id, col_idx, col_name, range)` key, pre-admitting the
    /// per-column part vectors into `parts_res` before allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admitting the
    /// per-column part vectors overflows or exceeds the query memory pool.
    fn try_load_cached_adaptive_parts(
        &self,
        file_id: crate::storage::file_cache::ObjectIdentity,
        gather_schema: &SchemaRef,
        touched_ranges: &[std::ops::Range<u64>],
        parts_res: &mut FusedReservation,
    ) -> DataFusionResult<Option<ColumnPositionalParts>> {
        use vortex::session::SessionExt as _;

        if touched_ranges.len() != 1 {
            return Ok(None);
        }
        let range = &touched_ranges[0];
        let Some(lane_session) = self.vortex_session.get_opt::<Phase2AdaptiveLaneSession>() else {
            return Ok(None);
        };
        let guard = lane_session
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let num_cols = gather_schema.fields().len();
        for col_idx in 0..num_cols {
            let key = Phase2LaneKey {
                file_id,
                col_idx,
                col_name: gather_schema.field(col_idx).name().clone(),
                range_start: range.start,
                range_end: range.end,
            };
            if !guard.lanes.contains_key(&key) {
                return Ok(None);
            }
        }
        let vec_bytes = checked_scratch_mul(num_cols, size_of::<RawPositionalPart>())?;
        parts_res.sync_exact(vec_bytes)?;
        let mut out = Vec::with_capacity(num_cols);
        for col_idx in 0..num_cols {
            let key = Phase2LaneKey {
                file_id,
                col_idx,
                col_name: gather_schema.field(col_idx).name().clone(),
                range_start: range.start,
                range_end: range.end,
            };
            let Some(entry) = guard.lanes.get(&key) else {
                return Ok(None);
            };
            out.push(vec![(entry.raw_col.clone(), entry.parent_validity.clone())]);
        }
        parts_res.sync_exact(column_parts_vec_bytes(&out, false)?)?;
        Ok(Some(out))
    }

    /// Drains non-empty [`RecordBatch`]es from an opened Phase 2 file stream
    /// while updating `res` prior to growing `file_batches`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on stream error, cancellation, or pool exhaustion.
    async fn drain_file_stream<S>(
        &self,
        stream: &mut S,
        with_sel_base: usize,
        est_payload_bytes: usize,
        res: &mut FusedReservation,
    ) -> DataFusionResult<(Vec<RecordBatch>, usize, usize)>
    where
        S: futures_util::Stream<Item = DataFusionResult<RecordBatch>> + Unpin,
    {
        let mut file_batches: Vec<RecordBatch> = Vec::new();
        let mut file_batches_bytes = 0usize;
        let mut total_rows = 0usize;
        loop {
            let next_batch = tokio::select! {
                biased;
                () = self.cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                item = stream.next() => item,
            };
            let Some(batch) = next_batch else {
                break;
            };
            let b = batch?;
            let n = b.num_rows();
            if n > 0 {
                total_rows = total_rows.saturating_add(n);
                file_batches_bytes = file_batches_bytes.saturating_add(b.get_array_memory_size());
                let projected_cap = if file_batches.len() == file_batches.capacity() {
                    file_batches.capacity().saturating_mul(2).max(4)
                } else {
                    file_batches.capacity()
                };
                let projected_vec_bytes = projected_cap.saturating_mul(size_of::<RecordBatch>());
                res.sync_exact(
                    with_sel_base
                        .saturating_add(file_batches_bytes.max(est_payload_bytes))
                        .saturating_add(projected_vec_bytes),
                )?;
                file_batches.push(b);
            }
        }
        Ok((file_batches, file_batches_bytes, total_rows))
    }

    /// Executes one bounded Phase 2 concurrent winner-gather worker claiming
    /// RowId-sorted per-file requests from `tasks` until exhausted.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if any claimed file gather fails, if
    /// `self.cancel` triggers, or if reserving fetched payload bytes exceeds
    /// `pool`.
    async fn run_worker(
        self: Arc<Self>,
        tasks: Arc<Vec<std::sync::Mutex<Option<Phase2FileTask>>>>,
        cursor: Arc<AtomicUsize>,
        pool: Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Phase2WorkerOutput> {
        let mut worker_res = FusedReservation::new("VortexTopKScanExec[phase2_fetch]", &pool);
        let mut worker_batches: Vec<Phase2GatheredFile> = Vec::new();
        let mut worker_retained_bytes = 0usize;
        let mut w_files_opened = 0usize;
        let mut w_scans_built = 0usize;
        let mut w_bytes_read = 0usize;

        loop {
            check_cancelled(Some(&self.cancel))?;
            let idx = cursor.fetch_add(1, AtomicOrdering::Relaxed);
            let Some(slot) = tasks.get(idx) else {
                break;
            };
            let Some(task) = slot
                .lock()
                .map_err(|_| {
                    DataFusionError::Execution("phase2 gather slot lock poisoned".to_owned())
                })?
                .take()
            else {
                continue;
            };
            let rank_bytes = task
                .row_ranks
                .capacity()
                .saturating_mul(size_of::<(u64, usize)>());
            let worker_vec_bytes = worker_batches
                .capacity()
                .saturating_mul(size_of::<Phase2GatheredFile>());
            let in_flight_base = worker_vec_bytes
                .saturating_add(worker_retained_bytes)
                .saturating_add(rank_bytes);
            worker_res.sync_exact(in_flight_base)?;

            let win_idx = task.win_idx;
            let p2_file = &self.handles.winning_files[win_idx];
            if !self.handles.opened_file_flags[win_idx].swap(true, AtomicOrdering::AcqRel) {
                w_files_opened = w_files_opened.saturating_add(1);
            }
            w_scans_built = w_scans_built.saturating_add(1);
            w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(p2_file));
            let Phase2FetchedFile {
                batches: file_batches,
                row_ranks,
                batch_bytes,
                batches_vec_bytes: file_batches_vec_bytes,
            } = self
                .fetch_file(win_idx, task.row_ranks, &mut worker_res, in_flight_base)
                .await?;
            let next_retained = worker_retained_bytes
                .saturating_add(rank_bytes)
                .saturating_add(batch_bytes)
                .saturating_add(file_batches_vec_bytes);
            let projected_cap = if worker_batches.len() == worker_batches.capacity() {
                worker_batches.capacity().saturating_mul(2).max(4)
            } else {
                worker_batches.capacity()
            };
            let projected_vec_bytes = projected_cap.saturating_mul(size_of::<Phase2GatheredFile>());
            worker_res.sync_exact(next_retained.saturating_add(projected_vec_bytes))?;
            worker_retained_bytes = next_retained;
            worker_batches.push((file_batches, row_ranks));
            let actual_vec_bytes = worker_batches
                .capacity()
                .saturating_mul(size_of::<Phase2GatheredFile>());
            worker_res.sync_exact(worker_retained_bytes.saturating_add(actual_vec_bytes))?;
        }

        self.substrate.files_opened.add(w_files_opened);
        self.substrate.scans_built.add(w_scans_built);
        self.substrate.bytes_read.add(w_bytes_read);

        Ok((worker_batches, worker_retained_bytes, worker_res))
    }
}

/// Pre-admitted byte baselines passed into
/// [`Phase2GatherContext::fetch_file_positional`].
#[derive(Clone, Copy)]
struct Phase2PositionalBudget {
    /// Caller's retained byte baseline prior to this file fetch.
    base_retained_bytes: usize,
    /// Baseline including selection index buffer bytes.
    with_sel_base: usize,
    /// Footer-bound estimated payload bytes already pre-admitted.
    est_payload_bytes: usize,
}

/// Reusable scratch buffers shared across output columns during one
/// [`Phase2GatherContext::fetch_file_positional`] call.
#[derive(Default)]
struct Phase2PositionalScratch {
    /// Cross-part positional gatherer for non-dictionary and multi-part columns.
    gatherer: crate::oracle::vortex_scan::CrossPartPositionalGatherer,
    /// Reusable `usize` position buffer for adaptive [`PreparedDecodeLane`] probes.
    usize_pos: Vec<usize>,
    /// Reusable part column descriptors for [`CrossPartPositionalGatherer`].
    parts: Vec<crate::oracle::vortex_scan::GatherPartColumn>,
    /// Reusable scalar output scratch.
    scalars: Vec<vortex::scalar::Scalar>,
    /// Reusable primitive `i64` output scratch.
    i64_vals: Vec<i64>,
    /// Reusable validity output scratch for `i64` gathers.
    i64_valid: Vec<bool>,
}

/// Test-only helper exposing production [`Phase2GatherContext::fetch_file`]
/// against a real persisted [`vortex::file::VortexFile`] backed by an owning
/// [`MemoryPool`] and [`Phase2AdaptiveLaneSession`] so acceptance tests can
/// exercise automatic sparse-to-dense crossover and held-output settlement
/// through the production Phase-2 owner.
#[cfg(test)]
pub(crate) struct Phase2PositionalGatherHarness {
    /// Production Phase-2 gather context.
    ctx: Phase2GatherContext,
    /// Owning reservation against the caller's `MemoryPool`.
    res: FusedReservation,
}

#[cfg(test)]
impl Phase2PositionalGatherHarness {
    /// Creates a production [`Phase2GatherContext`] bound to `opened_file` and
    /// `pool` with an attached [`Phase2AdaptiveLaneSession`].
    ///
    /// # Panics
    ///
    /// Panics if constructing the dummy opener fails.
    pub(crate) fn new(
        store: Arc<dyn datafusion::object_store::ObjectStore>,
        vortex_session: VortexSession,
        file: PartitionedFile,
        opened_file: Arc<vortex::file::VortexFile>,
        output_schema: SchemaRef,
        pool: &Arc<dyn MemoryPool>,
    ) -> Self {
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use datafusion::execution::object_store::ObjectStoreUrl;

        let source = Arc::new(vortex_datafusion::VortexSource::new(
            datafusion_datasource::TableSchema::from(Arc::clone(&output_schema)),
            vortex_session.clone(),
        ));
        let fsc = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source.clone())
            .with_file_group(FileGroup::new(vec![file.clone()]))
            .build();
        let opener = source
            .create_file_opener(Arc::clone(&store), &fsc, 0)
            .expect("phase2 opener");
        let varlen_cols: Vec<String> = output_schema
            .fields()
            .iter()
            .filter(|f| {
                matches!(
                    f.data_type(),
                    DataType::Utf8
                        | DataType::LargeUtf8
                        | DataType::Utf8View
                        | DataType::Binary
                        | DataType::LargeBinary
                        | DataType::BinaryView
                )
            })
            .map(|f| f.name().clone())
            .collect();
        let metrics = ExecutionPlanMetricsSet::new();
        let substrate = TopKSubstrateMetrics {
            files_opened: MetricBuilder::new(&metrics).counter(FILES_OPENED_METRIC, 0),
            scans_built: MetricBuilder::new(&metrics).counter(SCANS_BUILT_METRIC, 0),
            segments_scanned: MetricBuilder::new(&metrics).counter(SEGMENTS_SCANNED_METRIC, 0),
            bytes_read: MetricBuilder::new(&metrics).counter(BYTES_READ_METRIC, 0),
            scan_schedule_ns: None,
            decode_ns: None,
        };
        let handles = Arc::new(Phase2FileHandles {
            winning_files: vec![file],
            opened_files: vec![Some(opened_file)],
            opened_file_flags: vec![AtomicBool::new(true)],
            _reservation: Arc::new(FusedReservation::new(
                "VortexTopKScanExec[phase2_handles]",
                pool,
            )),
        });
        let ctx = Phase2GatherContext {
            opener,
            object_store: store,
            vortex_session,
            handles,
            output_schema,
            phase2_col_remap: None,
            phase2_varlen_col_names: Arc::from(varlen_cols),
            phase2_selected_rows_metric: None,
            substrate,
            cancel: CancellationToken::new(),
        };
        Self {
            ctx,
            res: FusedReservation::new("VortexTopKScanExec[phase2_fetch]", pool),
        }
    }

    /// Executes one production [`Phase2GatherContext::fetch_file`] request over
    /// strictly ascending `positions`, returning the gathered [`RecordBatch`]
    /// and its retained byte charge on the owning [`MemoryPool`].
    ///
    /// # Errors
    ///
    /// Propagates any error returned by [`Phase2GatherContext::fetch_file`].
    pub(crate) async fn fetch_positions(
        &mut self,
        positions: &[u64],
        base_retained_bytes: usize,
    ) -> DataFusionResult<(RecordBatch, usize)> {
        let row_ranks: Vec<(u64, usize)> = positions
            .iter()
            .enumerate()
            .map(|(rank, &pos)| (pos, rank))
            .collect();
        let mut fetched = self
            .ctx
            .fetch_file(0, row_ranks, &mut self.res, base_retained_bytes)
            .await?;
        let batch = fetched
            .batches
            .pop()
            .ok_or_else(|| DataFusionError::Execution("empty phase2 fetch".to_owned()))?;
        Ok((batch, fetched.batch_bytes))
    }

    /// Syncs the harness reservation to `bytes` (e.g. after releasing held batches).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing exceeds pool.
    pub(crate) fn sync_reserved(&mut self, bytes: usize) -> DataFusionResult<()> {
        self.res.sync_exact(bytes)
    }
}
