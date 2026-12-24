//! Q23 late-materialization Phase-1 dictionary URL predicate + native order
//! lane scanning with bounded, pre-admitted, cancellable [`RowLocator`]
//! batches and Phase-2 winner-only payload gathering.

use std::ops::Deref;
use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::StructArray;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::dtype::DType;
use vortex::array::{ExecutionCtx, MaskFuture};
use vortex::buffer::{BufferString, ByteBuffer};
use vortex::expr::{root, select};
use vortex::file::VortexFile;
use vortex::mask::Mask;
use vortex::scalar::Scalar;

use super::dict::poll_cancel;
use super::{GRANULE_ROWS, df_vortex_err};
use crate::fused::memory::FusedReservation;

/// Poll cancellation every `CANCEL_POLL_STRIDE` dictionary entries.
const CANCEL_POLL_STRIDE: usize = 1_024;

/// Stable physical row locator emitted by Phase-1 filter/order scans for
/// deferred Phase-2 winner payload gathering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct RowLocator {
    /// Zero-based part/file index within the bound scan.
    pub(crate) part_id: u32,
    /// Zero-based physical row index within `part_id`.
    pub(crate) row_idx: u64,
}

/// Query-pool-governed winner payload scalars retaining their live
/// [`FusedReservation`] until dropped (field order guarantees `scalars` drops
/// before `reservation`).
pub(crate) struct AdmittedPayload {
    scalars: Vec<Scalar>,
    reservation: Option<FusedReservation>,
}

impl AdmittedPayload {
    /// Creates an empty [`AdmittedPayload`] with zero reserved bytes.
    #[inline]
    #[must_use]
    const fn empty() -> Self {
        Self {
            scalars: Vec::new(),
            reservation: None,
        }
    }

    /// Borrows the gathered payload scalars in exact caller winner order.
    #[inline]
    #[must_use]
    pub(crate) fn as_slice(&self) -> &[Scalar] {
        &self.scalars
    }

    /// Returns the number of gathered payload scalars.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.scalars.len()
    }

    /// Iterates over the gathered payload scalars in caller winner order.
    #[cfg(test)]
    #[inline]
    pub(crate) fn iter(&self) -> std::slice::Iter<'_, Scalar> {
        self.scalars.iter()
    }

    /// Returns live pool bytes currently reserved by this payload.
    #[inline]
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.reservation
            .as_ref()
            .map_or(0, FusedReservation::reserved)
    }
}

impl Deref for AdmittedPayload {
    type Target = [Scalar];

    /// Dereferences to the underlying gathered payload slice.
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.scalars
    }
}

/// Persistent bounded-interval cancellation stepper polling `cancel` at least
/// once every [`CANCEL_POLL_STRIDE`] steps across validation, sorting, run
/// discovery, and scalar extraction.
struct GatherCancelStepper<'a> {
    cancel: &'a CancellationToken,
    ops: usize,
    #[cfg(test)]
    trip_after_polls: Option<usize>,
    #[cfg(test)]
    polls: usize,
}

impl<'a> GatherCancelStepper<'a> {
    /// Creates a new stepper backed by `cancel` and optional deterministic test
    /// trip threshold `trip_after_polls` (`1`-based).
    #[inline]
    const fn new(cancel: &'a CancellationToken, trip_after_polls: Option<usize>) -> Self {
        let _ = trip_after_polls;
        Self {
            cancel,
            ops: 0,
            #[cfg(test)]
            trip_after_polls,
            #[cfg(test)]
            polls: 0,
        }
    }

    /// Records one operation and polls cancellation at every
    /// [`CANCEL_POLL_STRIDE`] boundary.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    #[inline]
    fn step(&mut self, context: &str) -> DataFusionResult<()> {
        if self.ops.is_multiple_of(CANCEL_POLL_STRIDE) {
            #[cfg(test)]
            {
                self.polls += 1;
                if let Some(target) = self.trip_after_polls
                    && self.polls >= target
                {
                    self.cancel.cancel();
                }
            }
            poll_cancel(Some(self.cancel), context)?;
        }
        self.ops += 1;
        Ok(())
    }

    /// Returns total operations advanced before completion or cancellation.
    #[inline]
    const fn ops(&self) -> usize {
        self.ops
    }
}

/// Allocates an exact-capacity `Vec<T>` after admitting `elem_count * size_of::<T>()`
/// bytes against `pool`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if byte calculation
/// overflows, `pool` denies admission, or `try_reserve_exact` fails.
fn admit_owned_vec<T>(
    elem_count: usize,
    consumer_name: &'static str,
    pool: Option<&Arc<dyn MemoryPool>>,
) -> DataFusionResult<(Vec<T>, Option<FusedReservation>)> {
    let bytes = elem_count.checked_mul(size_of::<T>()).ok_or_else(|| {
        DataFusionError::ResourcesExhausted(format!("{consumer_name} byte size overflow"))
    })?;
    let res = if let Some(p) = pool {
        let mut r = FusedReservation::new(consumer_name, p);
        r.sync_exact(bytes)?;
        Some(r)
    } else {
        None
    };
    let mut buf = Vec::new();
    buf.try_reserve_exact(elem_count).map_err(|_| {
        DataFusionError::ResourcesExhausted(format!(
            "{consumer_name} failed to allocate {bytes} bytes"
        ))
    })?;
    Ok((buf, res))
}

/// Returns the sort key `(part_id, granule_idx, row_idx)` for a winner entry.
#[inline]
const fn winner_sort_key(entry: (u32, u64, usize), granule_u64: u64) -> (u32, u64, u64) {
    (entry.0, entry.1 / granule_u64, entry.1)
}

/// Restores the max-heap invariant on `keys[start..end]` while polling
/// `stepper` on every comparison.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `stepper` triggers cancellation.
fn sift_down_winner_keys(
    keys: &mut [(u32, u64, usize)],
    start: usize,
    end: usize,
    granule_u64: u64,
    stepper: &mut GatherCancelStepper<'_>,
) -> DataFusionResult<()> {
    let mut root = start;
    loop {
        let left = 2 * root + 1;
        if left >= end {
            return Ok(());
        }
        let mut largest = root;
        stepper.step("Q23 Phase-2 winner sort")?;
        if winner_sort_key(keys[left], granule_u64) > winner_sort_key(keys[largest], granule_u64) {
            largest = left;
        }
        let right = left + 1;
        if right < end {
            stepper.step("Q23 Phase-2 winner sort")?;
            if winner_sort_key(keys[right], granule_u64)
                > winner_sort_key(keys[largest], granule_u64)
            {
                largest = right;
            }
        }
        if largest == root {
            return Ok(());
        }
        keys.swap(root, largest);
        root = largest;
    }
}

/// Sorts winner `(part_id, row_idx, out_idx)` locators in place by
/// `(part_id, granule_idx, row_idx)` with zero heap allocations and bounded
/// cancellation polling.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `stepper` triggers cancellation.
fn fallible_heapsort_winner_keys(
    keys: &mut [(u32, u64, usize)],
    granule_u64: u64,
    stepper: &mut GatherCancelStepper<'_>,
) -> DataFusionResult<()> {
    let len = keys.len();
    if len <= 1 {
        return Ok(());
    }
    for i in (0..len / 2).rev() {
        sift_down_winner_keys(keys, i, len, granule_u64, stepper)?;
    }
    for end in (1..len).rev() {
        keys.swap(0, end);
        sift_down_winner_keys(keys, 0, end, granule_u64, stepper)?;
    }
    Ok(())
}

/// Copies `bytes` into an exact-capacity owned [`ByteBuffer`] detached from
/// any larger backing owner.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving `bytes.len()`
/// fails.
fn copy_exact_bytes(bytes: &[u8], kind: &str) -> DataFusionResult<ByteBuffer> {
    if bytes.is_empty() {
        return Ok(ByteBuffer::empty());
    }
    let mut buf = Vec::new();
    buf.try_reserve_exact(bytes.len()).map_err(|_| {
        DataFusionError::ResourcesExhausted(format!(
            "Q23 winner {kind} scalar failed to allocate {} bytes",
            bytes.len()
        ))
    })?;
    buf.extend_from_slice(bytes);
    Ok(ByteBuffer::from(buf))
}

/// Copies variable-length `Utf8` or `Binary` scalar bytes into a fresh
/// tightly-sized owned buffer detached from any source granule backing
/// allocation.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving the tightly
/// sized byte vector fails, or [`DataFusionError::External`] if UTF-8
/// buffer construction fails.
fn detach_scalar_storage(scalar: Scalar) -> DataFusionResult<Scalar> {
    let nullability = scalar.dtype().nullability();
    if let Some(u) = scalar.as_utf8_opt() {
        let Some(value) = u.value() else {
            return Ok(scalar);
        };
        let owned = BufferString::try_from(copy_exact_bytes(value.as_bytes(), "utf8")?)
            .map_err(df_vortex_err)?;
        return match Scalar::try_utf8(owned, nullability) {
            Ok(detached) => Ok(detached),
            Err(never) => match never {},
        };
    }
    if let Some(b) = scalar.as_binary_opt() {
        let Some(value) = b.value() else {
            return Ok(scalar);
        };
        let owned = copy_exact_bytes(value.as_slice(), "binary")?;
        return Ok(Scalar::binary(owned, nullability));
    }
    Ok(scalar)
}

/// Returns owned variable-length string or binary payload bytes carried by `s`.
#[inline]
fn scalar_heap_bytes(s: &Scalar) -> usize {
    if let Some(u) = s.as_utf8_opt() {
        return u.value().map_or(0, |v| v.len());
    }
    if let Some(b) = s.as_binary_opt() {
        return b.value().map_or(0, vortex::buffer::Buffer::len);
    }
    0
}

/// Phase-2 winner payload gather: admits winner sort scratch and retained
/// payload storage against `pool`, reads ONLY `payload_col` segments for the
/// distinct `(part_id, granule)` pairs touched by `winners`, polls cancellation
/// within every `1,024` steps across validation, sorting, run discovery, and
/// extraction, and returns [`AdmittedPayload`] preserving exact winner order,
/// duplicates, and validity.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `pool` or the allocator
/// refuses winner scratch or output admission, or [`DataFusionError::Execution`] /
/// [`DataFusionError::External`] if cancelled, any locator is out of bounds,
/// reading a touched granule fails, or scalar extraction fails.
pub(crate) async fn gather_q23_winner_payload(
    files: &[VortexFile],
    payload_col: &str,
    winners: &[RowLocator],
    pool: Option<&Arc<dyn MemoryPool>>,
    cancel: &CancellationToken,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<AdmittedPayload> {
    let (payload, _) =
        gather_q23_winner_payload_inner(files, payload_col, winners, pool, cancel, ctx, None)
            .await
            .map_err(|(e, _)| e)?;
    Ok(payload)
}

/// Test-instrumented Phase-2 winner payload gather triggering deterministic
/// cancellation on the `trip_after_polls`-th bounded cancellation poll and
/// returning the number of stepper operations executed before exit.
///
/// # Errors
///
/// Same error conditions as [`gather_q23_winner_payload`].
#[cfg(test)]
pub(crate) async fn gather_q23_winner_payload_with_trip(
    files: &[VortexFile],
    payload_col: &str,
    winners: &[RowLocator],
    pool: Option<&Arc<dyn MemoryPool>>,
    cancel: &CancellationToken,
    ctx: &mut ExecutionCtx,
    trip_after_polls: Option<usize>,
) -> (DataFusionResult<AdmittedPayload>, usize) {
    match gather_q23_winner_payload_inner(
        files,
        payload_col,
        winners,
        pool,
        cancel,
        ctx,
        trip_after_polls,
    )
    .await
    {
        Ok((payload, ops)) => (Ok(payload), ops),
        Err((err, ops)) => (Err(err), ops),
    }
}

/// Internal implementation of [`gather_q23_winner_payload`] returning executed
/// operation counts for cancellation instrumentation.
///
/// # Errors
///
/// Returns `(DataFusionError, ops)` on admission failure, cancellation, bounds
/// error, or decode error.
async fn gather_q23_winner_payload_inner(
    files: &[VortexFile],
    payload_col: &str,
    winners: &[RowLocator],
    pool: Option<&Arc<dyn MemoryPool>>,
    cancel: &CancellationToken,
    ctx: &mut ExecutionCtx,
    trip_after_polls: Option<usize>,
) -> Result<(AdmittedPayload, usize), (DataFusionError, usize)> {
    let mut stepper = GatherCancelStepper::new(cancel, trip_after_polls);
    if let Err(e) = stepper.step("Q23 Phase-2 winner gather") {
        return Err((e, stepper.ops()));
    }
    if winners.is_empty() {
        return Ok((AdmittedPayload::empty(), stepper.ops()));
    }
    let granule_u64 = u64::try_from(GRANULE_ROWS).unwrap_or(u64::MAX);
    let (mut keys, keys_res) = match admit_owned_vec::<(u32, u64, usize)>(
        winners.len(),
        "bifrost-vortex-q23-winner-keys",
        pool,
    ) {
        Ok(v) => v,
        Err(e) => return Err((e, stepper.ops())),
    };
    let (mut scalars, mut out_res) =
        match admit_owned_vec::<Scalar>(winners.len(), "bifrost-vortex-q23-winner-payload", pool) {
            Ok(v) => v,
            Err(e) => return Err((e, stepper.ops())),
        };

    if let Err(e) = validate_winner_locators(files, winners, &mut keys, &mut scalars, &mut stepper)
        .and_then(|()| fallible_heapsort_winner_keys(&mut keys, granule_u64, &mut stepper))
    {
        return Err((e, stepper.ops()));
    }

    let mut cached_reader: Option<(
        u32,
        vortex::layout::LayoutReaderRef,
        vortex::expr::BoundExpression,
    )> = None;
    let mut cursor = 0_usize;
    while cursor < keys.len() {
        let (part_id, first_row, _) = keys[cursor];
        let g_idx = first_row / granule_u64;
        let mut run_end = cursor + 1;
        while run_end < keys.len()
            && keys[run_end].0 == part_id
            && keys[run_end].1 / granule_u64 == g_idx
        {
            if let Err(e) = stepper.step("Q23 Phase-2 run discovery") {
                return Err((e, stepper.ops()));
            }
            run_end += 1;
        }
        if cached_reader
            .as_ref()
            .is_none_or(|(cached_part, _, _)| *cached_part != part_id)
        {
            let reader = match files[part_id as usize]
                .layout_reader()
                .map_err(df_vortex_err)
            {
                Ok(r) => r,
                Err(e) => return Err((e, stepper.ops())),
            };
            let proj_expr = match select([payload_col], root())
                .bind(reader.dtype())
                .map_err(df_vortex_err)
            {
                Ok(expr) => expr,
                Err(e) => return Err((e, stepper.ops())),
            };
            cached_reader = Some((part_id, reader, proj_expr));
        }
        let (_, reader, proj_expr) = cached_reader.as_ref().expect("reader initialized above");
        let mut target = GatherRunTarget {
            scalars: &mut scalars,
            out_res: out_res.as_mut(),
            stepper: &mut stepper,
        };
        if let Err(e) =
            gather_granule_run(reader, proj_expr, &keys[cursor..run_end], &mut target, ctx).await
        {
            return Err((e, stepper.ops()));
        }
        cursor = run_end;
    }

    drop(keys);
    drop(keys_res);
    Ok((
        AdmittedPayload {
            scalars,
            reservation: out_res,
        },
        stepper.ops(),
    ))
}

/// Mutable output target, reservation handle, and cancellation stepper passed
/// into [`gather_granule_run`].
struct GatherRunTarget<'a, 'b> {
    scalars: &'a mut [Scalar],
    out_res: Option<&'a mut FusedReservation>,
    stepper: &'a mut GatherCancelStepper<'b>,
}

/// Validates every winner locator in `winners` against `files` and pushes one
/// `Scalar::null(DType::Null)` placeholder into `scalars` per validated
/// entry while polling `stepper` at least every [`CANCEL_POLL_STRIDE`] entries.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or out-of-bounds
/// `part_id` / `row_idx`.
fn validate_winner_locators(
    files: &[VortexFile],
    winners: &[RowLocator],
    keys: &mut Vec<(u32, u64, usize)>,
    scalars: &mut Vec<Scalar>,
    stepper: &mut GatherCancelStepper<'_>,
) -> DataFusionResult<()> {
    for (out_idx, &loc) in winners.iter().enumerate() {
        stepper.step("Q23 Phase-2 locator validation")?;
        let part_idx = loc.part_id as usize;
        let file = files.get(part_idx).ok_or_else(|| {
            DataFusionError::Execution(format!("Q23 winner part_id {part_idx} out of bounds"))
        })?;
        if loc.row_idx >= file.row_count() {
            return Err(DataFusionError::Execution(format!(
                "Q23 winner row_idx {} out of bounds for len {}",
                loc.row_idx,
                file.row_count()
            )));
        }
        keys.push((loc.part_id, loc.row_idx, out_idx));
        scalars.push(Scalar::null(DType::Null));
    }
    Ok(())
}

/// Gathers `payload_col` scalars for one contiguous `(part_id, granule)` run,
/// polling `target.stepper` on every winner extraction (including duplicate
/// locators) and admitting variable-length scalar payload bytes into
/// `target.out_res`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `target.out_res` refuses
/// scalar payload growth, [`DataFusionError::Execution`] if cancelled, or
/// [`DataFusionError::External`] if layout reading, projection evaluation, or
/// scalar extraction fails.
async fn gather_granule_run(
    reader: &vortex::layout::LayoutReaderRef,
    proj_expr: &vortex::expr::BoundExpression,
    run_keys: &[(u32, u64, usize)],
    target: &mut GatherRunTarget<'_, '_>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<()> {
    target.stepper.step("Q23 Phase-2 granule decode")?;
    let span_start = run_keys[0].1;
    let span_end = run_keys[run_keys.len() - 1].1.saturating_add(1);
    let span_len = usize::try_from(span_end - span_start).unwrap_or(usize::MAX);
    let arr = reader
        .projection_evaluation(
            &(span_start..span_end),
            proj_expr,
            MaskFuture::ready(Mask::new_true(span_len)),
        )
        .map_err(df_vortex_err)?
        .await
        .map_err(df_vortex_err)?;
    let struct_arr = arr
        .execute::<StructArray>(&mut *ctx)
        .map_err(df_vortex_err)?;
    let parent_val = struct_arr.as_ref().validity().map_err(df_vortex_err)?;
    let parent_mask = parent_val
        .execute_mask(struct_arr.len(), ctx)
        .map_err(df_vortex_err)?;
    let col_arr = struct_arr.unmasked_field(0);
    let nullable_dt = col_arr.dtype().as_nullable();
    let has_parent_nulls = !parent_mask.all_true();
    let mut last_row: Option<(u64, Scalar)> = None;
    for &(_, row_idx, out_idx) in run_keys {
        target.stepper.step("Q23 Phase-2 scalar extraction")?;
        if let Some((prev_row, prev_scalar)) = &last_row
            && *prev_row == row_idx
        {
            target.scalars[out_idx] = prev_scalar.clone();
            continue;
        }
        let local = usize::try_from(row_idx - span_start).unwrap_or(0);
        let scalar = if has_parent_nulls && !parent_mask.value(local) {
            Scalar::null(nullable_dt.clone())
        } else {
            let s = col_arr.execute_scalar(local, ctx).map_err(df_vortex_err)?;
            if has_parent_nulls && !s.dtype().is_nullable() {
                s.into_nullable()
            } else {
                s
            }
        };
        let extra = scalar_heap_bytes(&scalar);
        if extra > 0
            && let Some(res) = target.out_res.as_mut()
        {
            res.try_grow(extra)?;
        }
        let scalar = detach_scalar_storage(scalar)?;
        last_row = Some((row_idx, scalar.clone()));
        target.scalars[out_idx] = scalar;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) use phase1_impl::*;

#[cfg(test)]
mod phase1_impl {
    use std::ops::Range;

    use vortex::array::arrays::dict::DictArraySlotsExt as _;
    use vortex::array::arrays::extension::ExtensionArrayExt as _;
    use vortex::array::arrays::slice::SliceArraySlotsExt as _;
    use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
    use vortex::array::arrays::{
        Constant, ConstantArray, Dict, Extension, PrimitiveArray, Slice, StructArray, VarBin,
        VarBinArray, VarBinView, VarBinViewArray,
    };
    use vortex::array::validity::Validity;
    use vortex::array::{
        ArrayRef, Canonical, ExecutionCtx, IntoArray as _, VortexSessionExecute as _,
    };
    use vortex::error::vortex_err;
    use vortex_onpair::OnPair;

    use super::super::dict::{
        PreparedDictCodes, alloc_admitted_vec, open_front_coded_source, poll_cancel,
        step_front_coded_entry, varbin_offset_pair, with_constant_scalar_bytes,
    };
    use super::super::{
        PreparedLaneStorage, PreparedPrimitiveAny, PreparedPrimitiveTile, TILE_ROWS,
        lazy_code_buffers, tile_row_valid,
    };
    use super::*;

    /// Surviving `(order_key, RowLocator)` entry emitted by Phase-1 Q23 scanning.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct Phase1OrderEntry {
        /// Native integer or temporal (`EventTime`) order key normalized to `i128`.
        pub(crate) order_key: i128,
        /// Stable physical row locator for Phase-2 payload gather.
        pub(crate) locator: RowLocator,
    }

    /// Bounded, pool-admitted Phase-1 batch buffer for surviving
    /// `(order_key, RowLocator)` entries, reused across tiles and granules without
    /// unbounded growth.
    pub(crate) struct Phase1LocatorBatch {
        entries: Vec<Phase1OrderEntry>,
        max_entries: usize,
        reservation: Option<FusedReservation>,
    }

    impl Phase1LocatorBatch {
        /// Pre-admits `max_entries * size_of::<Phase1OrderEntry>()` against
        /// `reservation` (when provided) and allocates the exact bounded batch
        /// buffer once before Phase-1 tile loops.
        ///
        /// # Errors
        ///
        /// Returns [`DataFusionError::Execution`] if `max_entries == 0`, or
        /// [`DataFusionError::ResourcesExhausted`] if `reservation` or the system
        /// allocator refuses the bounded buffer.
        pub(crate) fn try_new(
            max_entries: usize,
            mut reservation: Option<FusedReservation>,
        ) -> DataFusionResult<Self> {
            if max_entries == 0 {
                return Err(DataFusionError::Execution(
                    "Phase1LocatorBatch max_entries must be nonzero".to_owned(),
                ));
            }
            let needed = max_entries.saturating_mul(size_of::<Phase1OrderEntry>());
            if let Some(res) = reservation.as_mut() {
                let target = res.reserved().saturating_add(needed);
                res.sync_exact(target)?;
            }
            let mut entries = Vec::new();
            entries.try_reserve_exact(max_entries).map_err(|_| {
                DataFusionError::ResourcesExhausted(format!(
                    "Phase1LocatorBatch failed to allocate {needed} bytes"
                ))
            })?;
            Ok(Self {
                entries,
                max_entries,
                reservation,
            })
        }

        /// Returns the maximum number of entries per emitted batch.
        #[inline]
        #[must_use]
        pub(crate) const fn max_entries(&self) -> usize {
            self.max_entries
        }

        /// Returns bytes currently reserved on this bounded batch buffer.
        #[cfg(test)]
        #[must_use]
        pub(crate) fn reserved_bytes(&self) -> usize {
            self.reservation
                .as_ref()
                .map_or(0, FusedReservation::reserved)
        }

        /// Appends `entry` and flushes via `on_batch` once `max_entries` is reached.
        ///
        /// # Errors
        ///
        /// Propagates any error returned by `on_batch`.
        fn push_and_flush_if_full(
            &mut self,
            entry: Phase1OrderEntry,
            on_batch: &mut dyn FnMut(&[Phase1OrderEntry]) -> DataFusionResult<()>,
        ) -> DataFusionResult<()> {
            self.entries.push(entry);
            if self.entries.len() >= self.max_entries {
                self.flush(on_batch)?;
            }
            Ok(())
        }

        /// Emits any buffered entries to `on_batch` and clears the buffer for reuse.
        ///
        /// # Errors
        ///
        /// Propagates any error returned by `on_batch`.
        fn flush(
            &mut self,
            on_batch: &mut dyn FnMut(&[Phase1OrderEntry]) -> DataFusionResult<()>,
        ) -> DataFusionResult<()> {
            if !self.entries.is_empty() {
                on_batch(&self.entries)?;
                self.entries.clear();
            }
            Ok(())
        }
    }

    /// Configuration for a Q23 Phase-1 scan over filter and order columns.
    pub(crate) struct Q23Phase1Config<'a> {
        /// Zero-based part/file index recorded in emitted [`RowLocator`]s.
        pub(crate) part_id: u32,
        /// Name of the dictionary or string URL filter column (e.g. `"url"`).
        pub(crate) filter_col: &'a str,
        /// Name of the native integer or temporal order column (e.g. `"event_time"`).
        pub(crate) order_col: &'a str,
        /// Optional query memory pool governing dictionary match bitsets.
        pub(crate) pool: Option<&'a Arc<dyn MemoryPool>>,
        /// Cancellation token polled across granules, dictionaries, tiles, and batches.
        pub(crate) cancel: &'a CancellationToken,
    }

    /// Dictionary codes paired with a pre-admitted code-match bitset.
    pub(crate) struct DictFilterState {
        codes: PreparedDictCodes,
        matched_words: Vec<u64>,
        dict_len: usize,
        any_matched: bool,
        _bitset_charge: Option<Arc<FusedReservation>>,
    }

    /// Prepared per-granule filter state supporting dictionary-encoded URL
    /// predicates (evaluated once per unique dictionary entry) and non-dictionary
    /// string fallback.
    pub(crate) enum PreparedFilterLane {
        /// Dictionary codes paired with a pre-admitted code-match bitset.
        Dict(Box<DictFilterState>),
        /// Non-dictionary `VarBinView` fallback with conjoined ancestor validity.
        VarBinView {
            vbv: VarBinViewArray,
            valid_mask: Mask,
        },
        /// Constant URL granule evaluated once at granule open, retaining
        /// conjoined ancestor validity.
        Constant {
            len: usize,
            matched: bool,
            valid_mask: Mask,
        },
    }

    impl PreparedFilterLane {
        /// Returns `true` when at least one row in this granule can satisfy the filter.
        #[inline]
        fn may_match_any(&self) -> bool {
            match self {
                Self::Dict(state) => state.any_matched,
                Self::VarBinView { vbv, .. } => !vbv.is_empty(),
                Self::Constant {
                    len,
                    matched,
                    valid_mask,
                } => *len > 0 && *matched && !valid_mask.all_false(),
            }
        }

        /// Evaluates matching tile-local row indices for `row_off..tile_end` into
        /// `selected_out` and returns the match count.
        ///
        /// Dictionary lanes decode codes into `storage`, whose tile buffers are
        /// admitted and allocated on first use and reused afterwards;
        /// `VarBinView` and constant lanes read their arrays in place.
        ///
        /// # Errors
        ///
        /// Returns [`DataFusionError::External`] if decoding dictionary codes
        /// fails or the storage reservation refuses a first-use buffer.
        fn eval_tile(
            &self,
            row_off: usize,
            tile_end: usize,
            url_pred: &dyn Fn(&[u8]) -> bool,
            storage: &mut PreparedLaneStorage,
            selected_out: &mut [u32; TILE_ROWS],
        ) -> DataFusionResult<usize> {
            let tile_len = tile_end - row_off;
            match self {
                Self::Dict(state) => {
                    let (decoded_len, mode) = state
                        .codes
                        .decode_into_storage(row_off..tile_end, storage)
                        .map_err(df_vortex_err)?;
                    let (codes, code_valid) = lazy_code_buffers(
                        &mut storage.codes_u32,
                        &mut storage.code_valid,
                        &mut storage.reservation,
                    )
                    .map_err(df_vortex_err)?;
                    let mut sel = 0_usize;
                    for (i, &code) in codes[..decoded_len].iter().enumerate() {
                        if !mode.is_valid(code_valid.as_ref(), i) {
                            continue;
                        }
                        let code = code as usize;
                        if code < state.dict_len
                            && (state.matched_words[code / 64] >> (code % 64)) & 1 == 1
                        {
                            selected_out[sel] = u32::try_from(i).unwrap_or(u32::MAX);
                            sel += 1;
                        }
                    }
                    Ok(sel)
                }
                Self::VarBinView { vbv, valid_mask } => {
                    let mut sel = 0_usize;
                    let all_valid = valid_mask.all_true();
                    for i in 0..tile_len {
                        let g_row = row_off + i;
                        if (all_valid || valid_mask.value(g_row))
                            && url_pred(vbv.bytes_at(g_row).as_slice())
                        {
                            selected_out[sel] = u32::try_from(i).unwrap_or(u32::MAX);
                            sel += 1;
                        }
                    }
                    Ok(sel)
                }
                Self::Constant {
                    matched,
                    valid_mask,
                    ..
                } => {
                    if !*matched || valid_mask.all_false() {
                        return Ok(0);
                    }
                    if valid_mask.all_true() {
                        for (i, slot) in selected_out[..tile_len].iter_mut().enumerate() {
                            *slot = u32::try_from(i).unwrap_or(u32::MAX);
                        }
                        return Ok(tile_len);
                    }
                    let mut sel = 0_usize;
                    for i in 0..tile_len {
                        if valid_mask.value(row_off + i) {
                            selected_out[sel] = u32::try_from(i).unwrap_or(u32::MAX);
                            sel += 1;
                        }
                    }
                    Ok(sel)
                }
            }
        }
    }

    /// Pre-admitted code-match bitset for a dictionary values array.
    struct DictMatchBitset {
        words: Vec<u64>,
        dict_len: usize,
        any_matched: bool,
        charge: Option<Arc<FusedReservation>>,
    }

    /// Scans a single Vortex `file` in Phase 1, reading ONLY `cfg.filter_col` and
    /// `cfg.order_col` in `GRANULE_ROWS` granules and 1,024-row prepared tiles,
    /// never touching payload segments.
    ///
    /// Emits surviving `(order_key, RowLocator)` entries through bounded,
    /// pre-admitted `batch` slices into `on_batch`, polling `cfg.cancel` across
    /// granules, dictionaries, tiles, and batch flushes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if cancelled or unsupported column
    /// encodings are encountered, [`DataFusionError::ResourcesExhausted`] if pool
    /// admission fails, or [`DataFusionError::External`] if layout reading,
    /// projection evaluation, or tile decoding fails.
    pub(crate) async fn scan_q23_phase1(
        file: &VortexFile,
        cfg: &Q23Phase1Config<'_>,
        url_pred: impl Fn(&[u8]) -> bool,
        storage: &mut PreparedLaneStorage,
        batch: &mut Phase1LocatorBatch,
        mut on_batch: impl FnMut(&[Phase1OrderEntry]) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        poll_cancel(Some(cfg.cancel), "Q23 Phase-1 scan")?;
        let reader = file.layout_reader().map_err(df_vortex_err)?;
        let total_rows = file.row_count();
        let proj_expr = select([cfg.filter_col, cfg.order_col], root())
            .bind(reader.dtype())
            .map_err(df_vortex_err)?;
        let mut ctx = file.session().create_execution_ctx();
        let granule_u64 = u64::try_from(GRANULE_ROWS).unwrap_or(u64::MAX);
        let mut g_start = 0_u64;

        while g_start < total_rows {
            poll_cancel(Some(cfg.cancel), "Q23 Phase-1 granule")?;
            let g_end = g_start.saturating_add(granule_u64).min(total_rows);
            let g_len = usize::try_from(g_end - g_start).unwrap_or(usize::MAX);
            let arr = reader
                .projection_evaluation(
                    &(g_start..g_end),
                    &proj_expr,
                    MaskFuture::ready(Mask::new_true(g_len)),
                )
                .map_err(df_vortex_err)?
                .await
                .map_err(df_vortex_err)?;
            let struct_arr = arr
                .execute::<StructArray>(&mut ctx)
                .map_err(df_vortex_err)?;
            let parent_val = struct_arr.as_ref().validity().map_err(df_vortex_err)?;
            let ancestors = if matches!(parent_val, Validity::NonNullable | Validity::AllValid) {
                Vec::new()
            } else {
                vec![parent_val]
            };
            let filter_arr = struct_arr.unmasked_field(0).clone();
            let order_arr = struct_arr.unmasked_field(1).clone();
            let filter_lane = prepare_granule_filter_lane(
                &filter_arr,
                &ancestors,
                &url_pred,
                cfg.pool,
                cfg.cancel,
                &mut ctx,
            )?;
            if filter_lane.may_match_any() {
                let order_lane = open_granule_order_lane(order_arr, &ancestors, &mut ctx)?;
                let lanes = Q23GranuleLanes {
                    filter: &filter_lane,
                    order: &order_lane,
                    url_pred: &url_pred,
                };
                scan_phase1_granule_tiles(
                    cfg.part_id,
                    g_start..g_end,
                    &lanes,
                    cfg.cancel,
                    storage,
                    batch,
                    &mut on_batch,
                )?;
            }
            g_start = g_end;
        }
        poll_cancel(Some(cfg.cancel), "Q23 Phase-1 final flush")?;
        batch.flush(&mut on_batch)
    }

    /// Prepares a granule filter lane from `array`, evaluating `url_pred` once per
    /// unique dictionary entry when dictionary-encoded.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if memory admission fails, execution is
    /// cancelled, or decoding dictionary values or validity fails.
    pub(crate) fn prepare_granule_filter_lane(
        array: &ArrayRef,
        ancestors: &[Validity],
        url_pred: &dyn Fn(&[u8]) -> bool,
        pool: Option<&Arc<dyn MemoryPool>>,
        cancel: &CancellationToken,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<PreparedFilterLane> {
        poll_cancel(Some(cancel), "Q23 filter lane open")?;
        let (cur, slice_bounds) = unwrap_slices(array);
        if let Some(dict) = cur.as_opt::<Dict>() {
            let codes_raw = match slice_bounds {
                Some(range) => dict.codes().slice(range).map_err(df_vortex_err)?,
                None => dict.codes().clone(),
            };
            if let Some(codes) =
                PreparedDictCodes::try_open(codes_raw, ancestors, ctx).map_err(df_vortex_err)?
            {
                let bitset = eval_dict_url_bitset(dict.values(), url_pred, pool, cancel, ctx)?;
                return Ok(PreparedFilterLane::Dict(Box::new(DictFilterState {
                    codes,
                    matched_words: bitset.words,
                    dict_len: bitset.dict_len,
                    any_matched: bitset.any_matched,
                    _bitset_charge: bitset.charge,
                })));
            }
        }
        if let Some(constant) = cur.as_opt::<Constant>() {
            let len = array.len();
            let matched = if constant.scalar().is_null() {
                false
            } else {
                with_constant_scalar_bytes(constant.scalar(), url_pred)?
            };
            let valid_mask = if matched {
                conjoin_ancestors_mask(Mask::new_true(len), ancestors, len, ctx)?
            } else {
                Mask::new_false(len)
            };
            return Ok(PreparedFilterLane::Constant {
                len,
                matched,
                valid_mask,
            });
        }
        let vbv = array
            .clone()
            .execute::<VarBinViewArray>(ctx)
            .map_err(df_vortex_err)?;
        let vbv_mask = vbv
            .validity()
            .map_err(df_vortex_err)?
            .execute_mask(vbv.len(), ctx)
            .map_err(df_vortex_err)?;
        let valid_mask = conjoin_ancestors_mask(vbv_mask, ancestors, vbv.len(), ctx)?;
        Ok(PreparedFilterLane::VarBinView { vbv, valid_mask })
    }

    /// Conjoins `ancestors` validity masks onto `mask` across `len` rows.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] if mask execution fails.
    fn conjoin_ancestors_mask(
        mut mask: Mask,
        ancestors: &[Validity],
        len: usize,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Mask> {
        for anc in ancestors {
            let am = anc.execute_mask(len, ctx).map_err(df_vortex_err)?;
            mask = mask & &am;
        }
        Ok(mask)
    }

    /// Peels nested `Slice` wrappers and returns `(inner_array, effective_range)`.
    fn unwrap_slices(array: &ArrayRef) -> (ArrayRef, Option<Range<usize>>) {
        let mut cur = array.clone();
        let mut bounds: Option<Range<usize>> = None;
        while let Some(sliced) = cur.as_opt::<Slice>() {
            let r = sliced.slice_range().clone();
            bounds = Some(match bounds {
                None => r,
                Some(outer) => (r.start + outer.start)..(r.start + outer.end),
            });
            cur = sliced.child().clone();
        }
        (cur, bounds)
    }

    /// Evaluates `url_pred` once per unique entry in `values` into a pre-admitted
    /// bitset (`words`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if pool admission fails, execution is
    /// cancelled, or decoding dictionary entries fails.
    fn eval_dict_url_bitset(
        values: &ArrayRef,
        url_pred: &dyn Fn(&[u8]) -> bool,
        pool: Option<&Arc<dyn MemoryPool>>,
        cancel: &CancellationToken,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<DictMatchBitset> {
        let (inner, slice_bounds) = unwrap_slices(values);
        let full_len = inner.len();
        let range = slice_bounds.unwrap_or(0..full_len);
        let dict_len = range.len();
        let word_count = dict_len.div_ceil(64);
        let (mut words, charge) =
            alloc_admitted_vec::<u64>(word_count, "bifrost-vortex-q23-dict-url-bitset", pool)?;
        words.resize(word_count, 0_u64);
        let mut any_matched = false;

        if let Some(constant) = inner.as_opt::<Constant>() {
            let matched = !constant.scalar().is_null()
                && with_constant_scalar_bytes(constant.scalar(), url_pred)?;
            if matched && dict_len > 0 {
                words.fill(u64::MAX);
                let rem = dict_len % 64;
                if rem != 0 {
                    words[word_count - 1] = (1_u64 << rem) - 1;
                }
                any_matched = true;
            }
            return Ok(DictMatchBitset {
                words,
                dict_len,
                any_matched,
                charge,
            });
        }

        if inner.as_opt::<OnPair>().is_some() {
            any_matched =
                eval_front_coded_bitset(&inner, &range, url_pred, pool, cancel, ctx, &mut words)?;
        } else if let Some(vbv) = inner.as_opt::<VarBinView>() {
            any_matched = eval_varbinview_bitset(
                &vbv.into_owned(),
                &range,
                url_pred,
                cancel,
                ctx,
                &mut words,
            )?;
        } else if let Some(vb) = inner.as_opt::<VarBin>() {
            any_matched =
                eval_varbin_bitset(&vb.into_owned(), &range, url_pred, cancel, ctx, &mut words)?;
        } else {
            let vbv = inner
                .clone()
                .execute::<VarBinViewArray>(ctx)
                .map_err(df_vortex_err)?;
            any_matched = eval_varbinview_bitset(&vbv, &range, url_pred, cancel, ctx, &mut words)?;
        }

        Ok(DictMatchBitset {
            words,
            dict_len,
            any_matched,
            charge,
        })
    }

    /// Evaluates `url_pred` across a front-coded `OnPair` dictionary using a single
    /// bounded rolling buffer, returning whether any entry matched.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if pool admission fails, execution is
    /// cancelled, or front-coded prefix decoding fails.
    fn eval_front_coded_bitset(
        values: &ArrayRef,
        range: &Range<usize>,
        url_pred: &dyn Fn(&[u8]) -> bool,
        pool: Option<&Arc<dyn MemoryPool>>,
        cancel: &CancellationToken,
        ctx: &mut ExecutionCtx,
        words: &mut [u64],
    ) -> DataFusionResult<bool> {
        // `_source_res` binds before `source`, so the source drops first.
        let (_source_res, source) = open_front_coded_source(values, pool, ctx)?;
        let mask = source.validity_mask(ctx).map_err(df_vortex_err)?;
        let mut scratch_res =
            pool.map(|p| FusedReservation::new("bifrost-vortex-q23-fc-rolling", p));
        let mut rolling = Vec::new();
        let mut prev_len = 0_usize;
        let mut any_matched = false;
        for idx in 0..range.end {
            if idx.is_multiple_of(CANCEL_POLL_STRIDE) {
                poll_cancel(Some(cancel), "Q23 front-coded dictionary predicate")?;
            }
            if !mask.value(idx) {
                rolling.clear();
                prev_len = 0;
                continue;
            }
            let encoded = source
                .encoded_slice(idx)
                .ok_or_else(|| df_vortex_err(vortex_err!("corrupt front-coded entry at {idx}")))?;
            prev_len = step_front_coded_entry(
                idx,
                encoded,
                prev_len,
                true,
                &mut rolling,
                &mut scratch_res,
            )?;
            if idx >= range.start && url_pred(&rolling) {
                let local = idx - range.start;
                words[local / 64] |= 1_u64 << (local % 64);
                any_matched = true;
            }
        }
        Ok(any_matched)
    }

    /// Evaluates `url_pred` across `VarBinViewArray` dictionary entries zero-copy,
    /// returning whether any entry matched.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if cancelled or validity execution fails.
    fn eval_varbinview_bitset(
        vbv: &VarBinViewArray,
        range: &Range<usize>,
        url_pred: &dyn Fn(&[u8]) -> bool,
        cancel: &CancellationToken,
        ctx: &mut ExecutionCtx,
        words: &mut [u64],
    ) -> DataFusionResult<bool> {
        let mask = vbv
            .validity()
            .map_err(df_vortex_err)?
            .execute_mask(vbv.len(), ctx)
            .map_err(df_vortex_err)?;
        let all_valid = mask.all_true();
        let mut any_matched = false;
        for idx in range.clone() {
            if idx.is_multiple_of(CANCEL_POLL_STRIDE) {
                poll_cancel(Some(cancel), "Q23 VarBinView dictionary predicate")?;
            }
            if (all_valid || mask.value(idx)) && url_pred(vbv.bytes_at(idx).as_slice()) {
                let local = idx - range.start;
                words[local / 64] |= 1_u64 << (local % 64);
                any_matched = true;
            }
        }
        Ok(any_matched)
    }

    /// Evaluates `url_pred` across `VarBinArray` dictionary entries zero-copy,
    /// returning whether any entry matched.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if cancelled or offsets/validity are invalid.
    fn eval_varbin_bitset(
        vb: &VarBinArray,
        range: &Range<usize>,
        url_pred: &dyn Fn(&[u8]) -> bool,
        cancel: &CancellationToken,
        ctx: &mut ExecutionCtx,
        words: &mut [u64],
    ) -> DataFusionResult<bool> {
        let mask = vb
            .validity()
            .map_err(df_vortex_err)?
            .execute_mask(vb.len(), ctx)
            .map_err(df_vortex_err)?;
        let all_valid = mask.all_true();
        let offsets = vb
            .offsets()
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(df_vortex_err)?;
        let bytes = vb.bytes();
        let mut any_matched = false;
        for idx in range.clone() {
            if idx.is_multiple_of(CANCEL_POLL_STRIDE) {
                poll_cancel(Some(cancel), "Q23 VarBin dictionary predicate")?;
            }
            if !all_valid && !mask.value(idx) {
                continue;
            }
            let (start, end) = varbin_offset_pair(&offsets, idx).map_err(df_vortex_err)?;
            let slice = bytes.get(start..end).ok_or_else(|| {
                df_vortex_err(vortex_err!("VarBin offsets {start}..{end} out of bounds"))
            })?;
            if url_pred(slice) {
                let local = idx - range.start;
                words[local / 64] |= 1_u64 << (local % 64);
                any_matched = true;
            }
        }
        Ok(any_matched)
    }

    /// Unwraps `Extension`, `Slice(Extension)`, and `Constant(Extension)` layers
    /// onto their underlying primitive-backed array without canonicalizing encoded
    /// storage when possible.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] if slicing an unwrapped storage array
    /// fails.
    fn unwrap_order_extension(mut array: ArrayRef) -> DataFusionResult<ArrayRef> {
        loop {
            if let Some(ext) = array.as_opt::<Extension>() {
                array = ext.storage_array().clone();
                continue;
            }
            if let Some(constant) = array.as_opt::<Constant>()
                && let Some(ext_scalar) = constant.scalar().as_extension_opt()
            {
                let storage_scalar = ext_scalar.to_storage_scalar();
                array = ConstantArray::new(storage_scalar, constant.len()).into_array();
                continue;
            }
            let (inner, slice_bounds) = unwrap_slices(&array);
            if let Some(range) = slice_bounds
                && let Some(ext) = inner.as_opt::<Extension>()
            {
                array = ext.storage_array().slice(range).map_err(df_vortex_err)?;
                continue;
            }
            break;
        }
        Ok(array)
    }

    /// Opens a native integer or temporal (`EventTime` `Extension`) order lane,
    /// canonicalizing non-FastLanes encodings once at granule open outside tile
    /// loops.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] if preparation or canonicalization
    /// fails, or [`DataFusionError::Execution`] if `array` is not a supported
    /// integer or primitive-backed temporal type.
    pub(crate) fn open_granule_order_lane(
        array: ArrayRef,
        ancestors: &[Validity],
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<PreparedPrimitiveAny> {
        let unwrapped = unwrap_order_extension(array)?;
        if let Some(lane) = PreparedPrimitiveAny::try_open(unwrapped.clone(), ancestors, ctx)
            .map_err(df_vortex_err)?
        {
            return Ok(lane);
        }
        let mut canon = unwrapped.execute::<Canonical>(ctx).map_err(df_vortex_err)?;
        while let Canonical::Extension(ext) = canon {
            canon = ext
                .storage_array()
                .clone()
                .execute::<Canonical>(ctx)
                .map_err(df_vortex_err)?;
        }
        let canonical = match canon {
            Canonical::Primitive(p) => p.into_array(),
            other => {
                return Err(DataFusionError::Execution(format!(
                    "Q23 Phase-1 order lane expected primitive storage, got {}",
                    other.into_array().dtype()
                )));
            }
        };
        PreparedPrimitiveAny::try_open(canonical, ancestors, ctx)
            .map_err(df_vortex_err)?
            .ok_or_else(|| {
                DataFusionError::Execution("Q23 Phase-1 order lane must prepare".to_owned())
            })
    }

    /// Extracts a normalized `i128` order key at `idx` from any native integer or
    /// temporal [`PreparedPrimitiveTile`], returning `None` when NULL.
    #[inline]
    fn extract_order_key(tile: &PreparedPrimitiveTile<'_>, idx: usize) -> Option<i128> {
        match *tile {
            PreparedPrimitiveTile::I8(t) => {
                tile_row_valid(t.validity, idx).then(|| i128::from(t.values[idx]))
            }
            PreparedPrimitiveTile::I16(t) => {
                tile_row_valid(t.validity, idx).then(|| i128::from(t.values[idx]))
            }
            PreparedPrimitiveTile::I32(t) => {
                tile_row_valid(t.validity, idx).then(|| i128::from(t.values[idx]))
            }
            PreparedPrimitiveTile::I64(t) => {
                tile_row_valid(t.validity, idx).then(|| i128::from(t.values[idx]))
            }
            PreparedPrimitiveTile::U8(t) => {
                tile_row_valid(t.validity, idx).then(|| i128::from(t.values[idx]))
            }
            PreparedPrimitiveTile::U16(t) => {
                tile_row_valid(t.validity, idx).then(|| i128::from(t.values[idx]))
            }
            PreparedPrimitiveTile::U32(t) => {
                tile_row_valid(t.validity, idx).then(|| i128::from(t.values[idx]))
            }
            PreparedPrimitiveTile::U64(t) => {
                tile_row_valid(t.validity, idx).then(|| i128::from(t.values[idx]))
            }
        }
    }

    /// Borrowed prepared filter and order lanes for one Q23 granule.
    pub(crate) struct Q23GranuleLanes<'a> {
        /// Prepared dictionary or string filter lane.
        pub(crate) filter: &'a PreparedFilterLane,
        /// Prepared native integer or temporal order lane.
        pub(crate) order: &'a PreparedPrimitiveAny,
        /// URL byte-slice predicate.
        pub(crate) url_pred: &'a dyn Fn(&[u8]) -> bool,
    }

    /// Walks 1,024-row tiles inside one granule (`g_range`) using reusable
    /// `storage` and bounded `batch`, emitting surviving `(order_key,
    /// RowLocator)` batches into `on_batch`. Warm `storage` and `batch` make
    /// the walk allocation-free; a fresh `storage` admits and allocates its
    /// tile buffers on first decode.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if cancelled, the error
    /// `on_batch` returns, or [`DataFusionError::External`] if filter or order
    /// tile decoding fails, including a refused first-use buffer charge.
    pub(crate) fn scan_phase1_granule_tiles(
        part_id: u32,
        g_range: Range<u64>,
        lanes: &Q23GranuleLanes<'_>,
        cancel: &CancellationToken,
        storage: &mut PreparedLaneStorage,
        batch: &mut Phase1LocatorBatch,
        on_batch: &mut dyn FnMut(&[Phase1OrderEntry]) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        let g_start = g_range.start;
        let g_len = usize::try_from(g_range.end.saturating_sub(g_start)).unwrap_or(usize::MAX);
        let mut row_off = 0_usize;
        let mut tmp_selected = [0_u32; TILE_ROWS];
        while row_off < g_len {
            poll_cancel(Some(cancel), "Q23 Phase-1 tile")?;
            let tile_end = (row_off + TILE_ROWS).min(g_len);
            let sel_count = lanes.filter.eval_tile(
                row_off,
                tile_end,
                lanes.url_pred,
                storage,
                &mut tmp_selected,
            )?;
            if sel_count > 0 {
                let o_tile = lanes
                    .order
                    .decode_tile(row_off..tile_end, storage)
                    .map_err(df_vortex_err)?;
                for &local_row in &tmp_selected[..sel_count] {
                    let idx = local_row as usize;
                    if let Some(order_key) = extract_order_key(&o_tile, idx) {
                        batch.push_and_flush_if_full(
                            Phase1OrderEntry {
                                order_key,
                                locator: RowLocator {
                                    part_id,
                                    row_idx: g_start + (row_off + idx) as u64,
                                },
                            },
                            on_batch,
                        )?;
                    }
                }
            }
            row_off = tile_end;
        }
        Ok(())
    }
}
