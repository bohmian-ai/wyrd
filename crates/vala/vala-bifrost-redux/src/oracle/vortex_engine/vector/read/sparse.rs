//! Sparse string dictionary reads. Only active codes enter the decoded worker arena.

use std::ops::Range;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryReservation;
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use vortex::array::ArrayRef as VortexArrayRef;
use vortex::array::arrays::dict::TakeExecute;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
use vortex::array::arrays::varbinview::{BinaryView, build_views::MAX_BUFFER_LEN};
use vortex::array::arrays::{
    Primitive, PrimitiveArray, Slice, VarBin, VarBinView, VarBinViewArray,
};
use vortex::encodings::fsst::{FSST, FSSTArraySlotsExt as _};
use vortex::mask::Mask;
use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

use super::{
    COMPACT_NULL_ID, DictCodes, GermanStr, WorkerScratch, hash_opt_bytes, visit_dict_codes,
};
use crate::oracle::vortex_engine::german_str::INLINE_STR_MAX;
use crate::resources::memory::{
    estimate_flat_tag_table_bytes, flat_tag_table_next_growth_peak, vec_growth_bytes_for,
};
use crate::storage::dictionary::hash::mix_u64;
use crate::storage::dictionary::onpair::{prim_usize_at_checked, varbinview_bytes_at};

/// Maps logical dictionary codes to a physical source and its valid row range.
/// Sparse gathers require addressable u32 codes and a codec whose decoded
/// bytes can be bounded before the gather. VarBin shares a single view buffer.
pub(super) fn gather_source(
    mut values: &VortexArrayRef,
) -> Option<(&VortexArrayRef, Range<usize>)> {
    let len = values.len();
    let mut base = 0;
    while let Some(slice) = values.as_opt::<Slice>() {
        base += slice.slice_range().start;
        values = slice.child();
    }
    u32::try_from(base + len).ok()?;
    (values.is::<VarBinView>()
        || values.is::<OnPair>()
        || values.is::<FSST>()
        || values
            .as_opt::<VarBin>()
            .is_some_and(|v| v.bytes().len() <= MAX_BUFFER_LEN))
    .then_some((values, base..base + len))
}

/// Decompresses ONLY the unique active dictionary codes referenced by a sparse
/// filtered `VortexColumn::Dict` segment (`len * 4 < values.len()`) via
/// `values.take(unique_codes)`, copying the few decoded strings into
/// `scratch.arena` instead of decompressing the entire dictionary.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if FastLanes code unpacking, Vortex `take`,
/// memory admission, or `VarBinViewArray` execution fails.
///
/// # Panics
///
/// The validated physical range and its unique IDs must fit the u32 code space.
pub(super) fn resolve_sparse_str_dict_segment(
    codes: &DictCodes,
    codes_validity: &Mask,
    (values, range): (&VortexArrayRef, Range<usize>),
    offset: usize,
    len: usize,
    scratch: &mut WorkerScratch<'_>,
    out: &mut Vec<(GermanStr, u64)>,
) -> DataFusionResult<()> {
    #[cfg(test)]
    super::SPARSE_STR_DICT_TAKE_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let null_h = hash_opt_bytes(scratch.hasher, None);
    let temp_res = datafusion::execution::memory_pool::MemoryConsumer::new(
        "VortexAggregateExec::sparse_dict_take",
    )
    .register(scratch.shared_dicts.memory_pool());
    let row_bytes = len.saturating_mul(size_of::<u32>());
    temp_res.try_grow(row_bytes)?;
    let mut row_to_unique = Vec::with_capacity(len);
    let mut invalid_code = None;
    visit_dict_codes(codes, offset, len, scratch.ctx, |r, code| {
        if !codes_validity.value(offset + r) {
            row_to_unique.push(COMPACT_NULL_ID);
        } else if code < range.len() {
            row_to_unique
                .push(u32::try_from(range.start + code).expect("validated physical range"));
        } else {
            invalid_code = Some(code);
        }
    })?;
    if let Some(code) = invalid_code {
        return Err(DataFusionError::Execution(format!(
            "string dictionary code {code} exceeds the logical dictionary length {}",
            range.len()
        )));
    }

    let unique_codes = deduplicate_sparse_codes(&mut row_to_unique, values.len(), &temp_res)?;

    if unique_codes.is_empty() {
        out.resize(len, (GermanStr::NULL, null_h));
        return Ok(());
    }

    let count = unique_codes.len();
    let descriptors = count.saturating_mul(size_of::<BinaryView>() + size_of::<(GermanStr, u64)>());
    // A nullable take can own a validity buffer and a separately executed mask.
    let masks = count.div_ceil(64).saturating_mul(2 * size_of::<u64>());
    temp_res.try_grow(descriptors.saturating_add(masks))?;
    let indices = PrimitiveArray::new(
        vortex::buffer::Buffer::from(unique_codes),
        vortex::array::validity::Validity::NonNullable,
    );
    let mut resolved_unique = Vec::with_capacity(count);
    if let Some(gathered) = gather(values, &indices, &temp_res, scratch)? {
        resolve_gathered(gathered, scratch, &mut resolved_unique)?;
    } else {
        // Some codecs decline a sparse take on small dictionaries. A normal
        // take would then expand the *whole* input. Both compressed codecs
        // push slices into their encoded children without expanding the rest.
        for &code in indices.as_slice::<u32>() {
            let row = code as usize;
            let sliced = values
                .slice(row..row + 1)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            resolve_gathered(sliced, scratch, &mut resolved_unique)?;
        }
    }

    for &uidx in &row_to_unique {
        if uidx == u32::MAX {
            out.push((GermanStr::NULL, null_h));
        } else {
            out.push(resolved_unique[uidx as usize]);
        }
    }
    Ok(())
}

/// Deduplicates physical dictionary codes in `row_to_unique` in place,
/// rewriting each non-null entry to its index in the returned `unique_codes`
/// vector while charging temporary hash-table memory to `temp_res`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if growing `temp_res` exceeds the pool budget.
///
/// # Panics
///
/// Panics if the number of distinct codes exceeds `u32::MAX`.
fn deduplicate_sparse_codes(
    row_to_unique: &mut [u32],
    values_len: usize,
    temp_res: &MemoryReservation,
) -> DataFusionResult<Vec<u32>> {
    let mut capacity = row_to_unique.len().min(values_len);
    while capacity > 0 {
        let bytes = estimate_flat_tag_table_bytes(capacity)
            .saturating_add(capacity.saturating_mul(size_of::<u32>()));
        if temp_res.try_grow(bytes).is_ok() {
            break;
        }
        capacity /= 2;
    }
    let mut unique_codes = Vec::with_capacity(capacity);
    let mut table = FlatTagTable::<u32>::with_capacity(capacity);
    let hash = |code| mix_u64(u64::from(code));
    for code in row_to_unique {
        if *code == COMPACT_NULL_ID {
            continue;
        }
        let h = hash(*code);
        if let Some(&id) = table.find(h, |&id| unique_codes[id as usize] == *code) {
            *code = id;
            continue;
        }
        let growth = flat_tag_table_next_growth_peak(&table);
        let old = table.allocation_size();
        let code_growth = vec_growth_bytes_for(&unique_codes, 1);
        let replaced = if code_growth == 0 {
            0
        } else {
            unique_codes.capacity() * size_of::<u32>()
        };
        let extra = growth.saturating_add(code_growth).saturating_add(replaced);
        if extra > 0 {
            temp_res.try_grow(extra)?;
        }
        let id = u32::try_from(unique_codes.len()).expect("unique codes fit in u32");
        unique_codes.push(*code);
        table.insert_unique(h, id, |&id| hash(unique_codes[id as usize]));
        if extra > 0 {
            temp_res.shrink(replaced + if growth > 0 { old } else { 0 });
        }
        *code = id;
    }
    let table_bytes = table.allocation_size();
    drop(table);
    temp_res.shrink(table_bytes);
    Ok(unique_codes)
}

/// Reserves a fixed-width metadata child before a codec materializes it.
/// Canonical primitive children are borrowed directly from the pinned source.
///
/// # Errors
/// Returns query exhaustion if the decoded child cannot fit.
fn admit_metadata(child: &VortexArrayRef, reservation: &MemoryReservation) -> DataFusionResult<()> {
    if !child.is::<Primitive>() {
        reservation.try_grow(
            child
                .len()
                .saturating_mul(child.dtype().as_ptype().byte_width()),
        )?;
    }
    Ok(())
}

/// Admits compressed metadata, the selected token spans, decoded bytes and
/// long-string destination together. Plain takes share the input data buffers.
///
/// # Errors
/// Returns resource exhaustion or propagates malformed metadata or gather errors.
fn gather(
    values: &VortexArrayRef,
    indices: &PrimitiveArray,
    reservation: &MemoryReservation,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<Option<VortexArrayRef>> {
    if let Some(op) = values.as_opt::<OnPair>() {
        admit_compressed(
            op.uncompressed_lengths(),
            op.codes_offsets(),
            size_of::<u16>(),
            indices.as_slice::<u32>(),
            reservation,
            scratch,
        )?;
        <OnPair as TakeExecute>::take(op, indices.as_ref(), scratch.ctx)
    } else if let Some(fsst) = values.as_opt::<FSST>() {
        admit_compressed(
            fsst.uncompressed_lengths(),
            fsst.codes_offsets(),
            size_of::<u8>(),
            indices.as_slice::<u32>(),
            reservation,
            scratch,
        )?;
        <FSST as TakeExecute>::take(fsst, indices.as_ref(), scratch.ctx)
    } else {
        if let Some(vb) = values.as_opt::<VarBin>() {
            admit_metadata(vb.offsets(), reservation)?;
        }
        values.take(indices.as_ref().clone()).map(Some)
    }
    .map_err(|e| DataFusionError::External(Box::new(e)))
}

/// Reads the selected lengths and compressed ranges before decoding any string.
/// The arena owns its charge independently of transient Vortex allocations.
///
/// # Errors
/// Returns query exhaustion or invalid length or offset metadata.
fn admit_compressed(
    lengths: &VortexArrayRef,
    offsets: &VortexArrayRef,
    code_width: usize,
    indices: &[u32],
    reservation: &MemoryReservation,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<()> {
    admit_metadata(lengths, reservation)?;
    admit_metadata(offsets, reservation)?;
    let lengths = lengths
        .clone()
        .execute::<PrimitiveArray>(scratch.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let offsets = offsets
        .clone()
        .execute::<PrimitiveArray>(scratch.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let mut payload = 0usize;
    let mut arena_bytes = 0usize;
    let mut code_bytes = 0usize;
    for &code in indices {
        let row = code as usize;
        if row >= lengths.len() || row + 1 >= offsets.len() {
            return Err(DataFusionError::Execution(
                "dictionary code outside string metadata".into(),
            ));
        }
        let len = prim_usize_at_checked(&lengths, row)?;
        payload = payload.saturating_add(len);
        if len > INLINE_STR_MAX {
            arena_bytes = arena_bytes.saturating_add(len);
        }
        let span = prim_usize_at_checked(&offsets, row + 1)?
            .checked_sub(prim_usize_at_checked(&offsets, row)?)
            .ok_or_else(|| DataFusionError::Execution("decreasing string code offsets".into()))?;
        code_bytes = code_bytes.saturating_add(span.saturating_mul(code_width));
    }
    // Each selected row has a decoded length and a code offset. The list
    // gather additionally records one start and length per selected run.
    // Both codecs need spare space for the final token.
    let metadata = indices
        .len()
        .saturating_mul(4)
        .saturating_add(1)
        .saturating_mul(size_of::<u64>());
    reservation.try_grow(
        metadata
            .saturating_add(code_bytes)
            .saturating_add(payload)
            .saturating_add(vortex_onpair::MAX_TOKEN_SIZE),
    )?;
    scratch
        .arena
        .try_reserve(arena_bytes, scratch.shared_dicts.memory_pool())
}

/// Resolves one admitted gather. Borrowed view buffers require only an arena
/// copy for out-of-line strings, charged before the first copy.
///
/// # Errors
/// Propagates decoding, validity mask and arena admission failures.
fn resolve_gathered(
    gathered: VortexArrayRef,
    scratch: &mut WorkerScratch<'_>,
    resolved: &mut Vec<(GermanStr, u64)>,
) -> DataFusionResult<()> {
    let compressed = gathered.is::<OnPair>() || gathered.is::<FSST>();
    let taken = gathered
        .execute::<VarBinViewArray>(scratch.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let validity = taken
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(taken.len(), scratch.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    if !compressed {
        let arena_bytes = taken
            .views()
            .iter()
            .enumerate()
            .filter(|(i, view)| !view.is_inlined() && validity.value(*i))
            .fold(0usize, |bytes, (_, view)| {
                bytes.saturating_add(view.len() as usize)
            });
        scratch
            .arena
            .try_reserve(arena_bytes, scratch.shared_dicts.memory_pool())?;
    }
    let mut saw_non_empty = false;
    for row in 0..taken.len() {
        let bytes = validity
            .value(row)
            .then(|| varbinview_bytes_at(&taken, row));
        saw_non_empty |= bytes.is_some_and(|b| !b.is_empty());
        resolved.push((
            GermanStr::from_opt_bytes_in_arena(bytes, scratch.arena),
            hash_opt_bytes(scratch.hasher, bytes),
        ));
    }
    if saw_non_empty {
        scratch.shared_dicts.mark_non_compressed_seen();
    }
    Ok(())
}
