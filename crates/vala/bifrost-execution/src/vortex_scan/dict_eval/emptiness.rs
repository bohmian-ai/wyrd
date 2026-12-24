//! Column length/emptiness demand analysis and native emptiness (`= ''` / `<> ''`)
//! evaluation kernels for [`crate::aggregate_exec::VortexAggregateExec`].

use super::*;

/// Returns `true` when `expr` is an empty string or binary literal (`""` / `b""`).
fn is_empty_string_lit(expr: &Arc<dyn PhysicalExpr>) -> bool {
    (expr.as_ref() as &dyn Any)
        .downcast_ref::<Literal>()
        .is_some_and(|lit| match lit.value() {
            ScalarValue::Utf8(Some(s))
            | ScalarValue::LargeUtf8(Some(s))
            | ScalarValue::Utf8View(Some(s)) => s.is_empty(),
            ScalarValue::Binary(Some(b))
            | ScalarValue::LargeBinary(Some(b))
            | ScalarValue::BinaryView(Some(b)) => b.is_empty(),
            _ => false,
        })
}

/// Returns whether `expr` references column `(col_idx, col_name)` at any node.
fn expr_references_col(expr: &Arc<dyn PhysicalExpr>, col_idx: usize, col_name: &str) -> bool {
    if let Some(col) = (expr.as_ref() as &dyn Any).downcast_ref::<Column>() {
        return col.index() == col_idx || col.name() == col_name;
    }
    expr.children()
        .iter()
        .any(|child| expr_references_col(child, col_idx, col_name))
}

/// Returns `true` when `expr` is a direct reference to column `(col_idx, col_name)`
/// (optionally wrapped in a transparent UTF-8/binary `CAST`).
fn is_target_col_expr(expr: &Arc<dyn PhysicalExpr>, col_idx: usize, col_name: &str) -> bool {
    if let Some(col) = (expr.as_ref() as &dyn Any).downcast_ref::<Column>() {
        return col.index() == col_idx || col.name() == col_name;
    }
    if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>()
        && matches!(
            cast.cast_type(),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Binary
        )
    {
        return is_target_col_expr(cast.expr(), col_idx, col_name);
    }
    false
}

/// Returns `true` when every reference to `(col_idx, col_name)` inside `expr`
/// is strictly an emptiness (`= ''` / `<> ''`) or nullability (`IS [NOT] NULL`)
/// predicate, so the column's dictionary does not need full string expansion.
pub(crate) fn expr_uses_col_only_for_emptiness_or_nullability(
    expr: &Arc<dyn PhysicalExpr>,
    col_idx: usize,
    col_name: &str,
) -> bool {
    if !expr_references_col(expr, col_idx, col_name) {
        return true;
    }
    if let Some(not) = (expr.as_ref() as &dyn Any).downcast_ref::<NotExpr>() {
        return expr_uses_col_only_for_emptiness_or_nullability(not.arg(), col_idx, col_name);
    }
    if let Some(is_null) = (expr.as_ref() as &dyn Any).downcast_ref::<IsNullExpr>() {
        return is_target_col_expr(is_null.arg(), col_idx, col_name);
    }
    if let Some(is_not_null) = (expr.as_ref() as &dyn Any).downcast_ref::<IsNotNullExpr>() {
        return is_target_col_expr(is_not_null.arg(), col_idx, col_name);
    }
    if let Some(bin) = (expr.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>() {
        match bin.op() {
            Operator::And | Operator::Or => {
                return expr_uses_col_only_for_emptiness_or_nullability(
                    bin.left(),
                    col_idx,
                    col_name,
                ) && expr_uses_col_only_for_emptiness_or_nullability(
                    bin.right(),
                    col_idx,
                    col_name,
                );
            }
            Operator::Eq | Operator::NotEq => {
                let left_col = is_target_col_expr(bin.left(), col_idx, col_name);
                let right_col = is_target_col_expr(bin.right(), col_idx, col_name);
                return (left_col && is_empty_string_lit(bin.right()))
                    || (right_col && is_empty_string_lit(bin.left()));
            }
            _ => return false,
        }
    }
    false
}

/// Classifies a pushed-down `VortexSource` projection expression `expr` when
/// it is a single-column `octet_length` or `character_length` / `length` call
/// (optionally wrapped in lossless numeric casts), returning
/// `Some((table_col_idx, demand))`.
fn classify_pushed_length_projection(
    expr: &Arc<dyn PhysicalExpr>,
    file_schema: &SchemaRef,
) -> Option<(usize, crate::vortex_scan::FrontCodedLengthDemand)> {
    use crate::vortex_scan::FrontCodedLengthDemand;

    let peeled = peel_lossless_length_output_casts(expr, file_schema);
    let sfn = (peeled.as_ref() as &dyn Any).downcast_ref::<ScalarFunctionExpr>()?;
    if sfn.args().len() != 1 {
        return None;
    }
    let arg = peel_lossless_str_or_bin_casts(&sfn.args()[0], file_schema);
    let col = (arg.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    let table_col_idx = col.index();
    let input_dt = file_schema.fields().get(table_col_idx)?.data_type();
    let udf_any = sfn.fun().inner().as_ref() as &dyn Any;
    if udf_any.is::<datafusion::functions::string::octet_length::OctetLengthFunc>()
        && is_str_or_bin_type(input_dt)
    {
        return Some((
            table_col_idx,
            FrontCodedLengthDemand::ByteLengthsAndEmptiness,
        ));
    }
    if udf_any.is::<datafusion::functions::unicode::character_length::CharacterLengthFunc>()
        && matches!(
            input_dt,
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        )
    {
        return Some((
            table_col_idx,
            FrontCodedLengthDemand::CharLengthsAndEmptiness,
        ));
    }
    None
}

/// Per-column demand flags tracking whether each column requires full string
/// expansion or can be satisfied by front-coded byte/char length tables alone.
struct ColDemandFlags {
    /// Column requires full decoded string bytes.
    needs_full: Vec<bool>,
    /// Column has at least one length/emptiness/nullability consumer.
    has_consumer: Vec<bool>,
    /// Column requires byte-length metadata.
    needs_byte_len: Vec<bool>,
    /// Column requires UTF-8 character-length metadata.
    needs_char_len: Vec<bool>,
}

impl ColDemandFlags {
    /// Allocates zeroed demand vectors for `len` columns.
    fn new(len: usize) -> Self {
        Self {
            needs_full: vec![false; len],
            has_consumer: vec![false; len],
            needs_byte_len: vec![false; len],
            needs_char_len: vec![false; len],
        }
    }

    /// Marks `idx` as requiring full strings if in bounds.
    fn mark_full(&mut self, idx: usize) {
        if let Some(slot) = self.needs_full.get_mut(idx) {
            *slot = true;
        }
    }

    /// Marks every raw scan column referenced directly by `layout` as requiring
    /// full string materialization.
    fn mark_key_layout(&mut self, layout: &crate::aggregate_exec::key_layout::KeyLayout) {
        use crate::aggregate_exec::key_layout::KeyLayout;

        match layout {
            KeyLayout::Empty => {}
            KeyLayout::FixedU32(s) | KeyLayout::FixedU64(s) | KeyLayout::FixedU128(s) => {
                for col in &s.cols {
                    self.mark_full(col.proj_col);
                }
            }
            KeyLayout::SingleString(s) => self.mark_full(s.proj_col),
            KeyLayout::FixedPlusStr(s) => {
                for col in &s.fixed_schema.cols {
                    self.mark_full(col.proj_col);
                }
                self.mark_full(s.str_col.proj_col);
            }
            KeyLayout::Composite(s) => {
                for col in &s.fixed_schema.cols {
                    self.mark_full(col.proj_col);
                }
                for col in &s.str_cols {
                    self.mark_full(col.proj_col);
                }
            }
        }
    }

    /// Marks raw scan columns consumed by aggregate functions: `COUNT(col)`
    /// only checks nullability, while all other aggregates require full values.
    fn mark_aggs(&mut self, aggs: &[crate::aggregate_exec::state::AggKind]) {
        use crate::aggregate_exec::state::AggKind;

        for agg_kind in aggs {
            match agg_kind {
                AggKind::CountStar => {}
                AggKind::Count { proj_col, .. } => {
                    if let Some(slot) = self.has_consumer.get_mut(*proj_col) {
                        *slot = true;
                    }
                }
                AggKind::Sum { proj_col, .. }
                | AggKind::Avg { proj_col, .. }
                | AggKind::Min { proj_col, .. }
                | AggKind::Max { proj_col, .. }
                | AggKind::MinBytes { proj_col, .. }
                | AggKind::MaxBytes { proj_col, .. } => self.mark_full(*proj_col),
            }
        }
    }

    /// Marks raw scan columns consumed by computed columns: only single-column
    /// length or emptiness kernels avoid full string expansion.
    fn mark_computed_cols(&mut self, computed_cols: &[ComputedColSpec]) {
        for cc in computed_cols {
            let single_col = cc.input_proj_cols.len() == 1;
            for &proj_col in &cc.input_proj_cols {
                if proj_col >= self.needs_full.len() {
                    continue;
                }
                match cc.native_kernel {
                    Some(NativeKernel::ByteLength | NativeKernel::BitLength) if single_col => {
                        self.has_consumer[proj_col] = true;
                        self.needs_byte_len[proj_col] = true;
                    }
                    Some(NativeKernel::CharLength) if single_col => {
                        self.has_consumer[proj_col] = true;
                        self.needs_char_len[proj_col] = true;
                    }
                    Some(NativeKernel::IsEmpty | NativeKernel::IsNonEmpty) if single_col => {
                        self.has_consumer[proj_col] = true;
                    }
                    _ => self.needs_full[proj_col] = true,
                }
            }
        }
    }

    /// Records demands from pushed-down `VortexSource` projection expressions.
    fn mark_pushed_projections(
        &mut self,
        proj_exprs: &datafusion::physical_expr::projection::ProjectionExprs,
        file_schema: &SchemaRef,
    ) {
        use crate::vortex_scan::FrontCodedLengthDemand;

        for pexpr in proj_exprs.as_ref() {
            if (pexpr.expr.as_ref() as &dyn Any)
                .downcast_ref::<Column>()
                .is_some()
            {
                continue;
            }
            if let Some((table_col_idx, demand)) =
                classify_pushed_length_projection(&pexpr.expr, file_schema)
                && table_col_idx < self.needs_full.len()
            {
                self.has_consumer[table_col_idx] = true;
                match demand {
                    FrontCodedLengthDemand::ByteLengthsAndEmptiness => {
                        self.needs_byte_len[table_col_idx] = true;
                    }
                    FrontCodedLengthDemand::CharLengthsAndEmptiness => {
                        self.needs_char_len[table_col_idx] = true;
                    }
                }
                continue;
            }
            for (table_col_idx, field) in file_schema.fields().iter().enumerate() {
                if expr_references_col(&pexpr.expr, table_col_idx, field.name()) {
                    self.needs_full[table_col_idx] = true;
                }
            }
        }
    }

    /// Merges projected scan-column demand flags back into file-schema indices.
    fn merge_scan_demands(
        &mut self,
        raw: &Self,
        needed_scan_cols: &[usize],
        proj: Option<&datafusion::physical_expr::projection::ProjectionExprs>,
    ) {
        for (scan_pos, &scan_col_idx) in needed_scan_cols.iter().enumerate() {
            let table_col_idx = match proj {
                None => Some(scan_col_idx),
                Some(proj_exprs) => proj_exprs
                    .as_ref()
                    .get(scan_col_idx)
                    .and_then(|pe| (pe.expr.as_ref() as &dyn Any).downcast_ref::<Column>())
                    .map(Column::index),
            };
            if let Some(idx) = table_col_idx
                && idx < self.needs_full.len()
            {
                self.needs_full[idx] |= raw.needs_full[scan_pos];
                self.has_consumer[idx] |= raw.has_consumer[scan_pos];
                self.needs_byte_len[idx] |= raw.needs_byte_len[scan_pos];
                self.needs_char_len[idx] |= raw.needs_char_len[scan_pos];
            }
        }
    }

    /// Collects eligible `(field_id, FrontCodedLengthDemand)` pairs after
    /// verifying any pushed predicate uses the column strictly for emptiness
    /// or nullability.
    fn collect_eligible_col_ids(
        &self,
        file_schema: &SchemaRef,
        predicate: Option<&Arc<dyn PhysicalExpr>>,
    ) -> Vec<(u32, crate::vortex_scan::FrontCodedLengthDemand)> {
        use crate::vortex_scan::FrontCodedLengthDemand;

        let mut out = Vec::new();
        for (table_col_idx, field) in file_schema.fields().iter().enumerate() {
            if !matches!(
                field.data_type(),
                DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Binary
            ) {
                continue;
            }
            if self.needs_full[table_col_idx]
                || (self.needs_byte_len[table_col_idx] && self.needs_char_len[table_col_idx])
            {
                continue;
            }
            let referenced_in_pred = predicate
                .is_some_and(|pred| expr_references_col(pred, table_col_idx, field.name()));
            if referenced_in_pred
                && predicate.is_some_and(|pred| {
                    !expr_uses_col_only_for_emptiness_or_nullability(
                        pred,
                        table_col_idx,
                        field.name(),
                    )
                })
            {
                continue;
            }
            if !referenced_in_pred && !self.has_consumer[table_col_idx] {
                continue;
            }
            let demand = if self.needs_char_len[table_col_idx] {
                FrontCodedLengthDemand::CharLengthsAndEmptiness
            } else {
                FrontCodedLengthDemand::ByteLengthsAndEmptiness
            };
            let col_id = field
                .metadata()
                .get(crate::tables::fields::PARQUET_FIELD_ID)
                .and_then(|raw| raw.parse::<u32>().ok())
                .unwrap_or_else(|| u32::try_from(table_col_idx).unwrap_or(u32::MAX));
            out.push((col_id, demand));
        }
        out
    }
}

/// Returns the stable column IDs (`PARQUET:field_id`, or fallback schema column
/// index) on `agg` paired with their [`FrontCodedLengthDemand`] whose
/// string/binary columns are consumed strictly for byte length, bit length,
/// UTF-8 character length, emptiness (`= ''` / `<> ''`), or nullability checks
/// (`COUNT(col)`, `IS [NOT] NULL`), so front-coded dictionaries can skip full
/// `FlatDict` string expansion.
#[must_use]
pub(crate) fn length_and_emptiness_only_col_ids(
    agg: &crate::aggregate_exec::VortexAggregateExec,
) -> Vec<(u32, crate::vortex_scan::FrontCodedLengthDemand)> {
    let spec = &agg.spec;
    let file_schema = spec.file_scan_config.file_schema();

    let mut raw = ColDemandFlags::new(spec.needed_scan_cols.len());
    raw.mark_key_layout(&spec.layout);
    raw.mark_aggs(&spec.aggs);
    raw.mark_computed_cols(&spec.computed_cols);

    let proj = spec.file_scan_config.file_source().projection();
    let mut file_flags = ColDemandFlags::new(file_schema.fields().len());
    if let Some(proj_exprs) = proj {
        file_flags.mark_pushed_projections(proj_exprs, file_schema);
    }
    file_flags.merge_scan_demands(&raw, &spec.needed_scan_cols, proj);
    file_flags.collect_eligible_col_ids(file_schema, spec.vortex_source.predicate())
}

/// Extracts `(has_at_most_one_empty_entry, empty_code)` from all-valid
/// front-coded length/fingerprint metadata or retained `FlatDict` values when available.
fn fast_empty_code_info(values: &VortexArrayRef) -> Option<(bool, Option<u32>)> {
    if let Some(fc_lens) = crate::vortex_scan::extract_front_coded_lengths(values)
        && fc_lens.validity().is_none()
    {
        return Some((fc_lens.empty_count() <= 1, fc_lens.empty_code()));
    }
    if let Some(fp_entry) = crate::vortex_scan::extract_front_coded_fingerprints(values) {
        return fp_entry.fast_empty_code_info();
    }
    let retained = crate::storage::file_cache::extract_retained_flat_dict(values)?;
    let flat = retained.flat();
    Some((flat.is_sorted, flat.empty_code))
}

/// Evaluates emptiness when the dictionary contains zero empty-string entries.
fn eval_emptiness_no_empty_entries(
    codes_validity: &Mask,
    offset: usize,
    len: usize,
    want_non_empty: bool,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<(VortexColumn, MemoryReservation)> {
    let reservation =
        MemoryConsumer::new("VortexAggregateExec[native_emptiness_col]").register(pool);
    if codes_validity.all_true() {
        return Ok((
            VortexColumn::Constant {
                scalar: vortex::scalar::Scalar::bool(want_non_empty, Nullability::NonNullable),
                len,
            },
            reservation,
        ));
    }
    let out_bytes = len.div_ceil(8).saturating_mul(2);
    reservation.try_grow(out_bytes)?;
    let mut builder = BooleanBuilder::with_capacity(len);
    for r in 0..len {
        if codes_validity.value(offset + r) {
            builder.append_value(want_non_empty);
        } else {
            builder.append_null();
        }
    }
    Ok((
        VortexColumn::ArrowFallback {
            array: Arc::new(builder.finish()),
            offset: 0,
            len,
        },
        reservation,
    ))
}

/// Evaluates emptiness when a unique dictionary code `empty_idx` holds the
/// empty string, avoiding any byte-length table lookup.
fn eval_emptiness_unique_empty_code(
    codes: &DictCodes,
    codes_validity: &Mask,
    range: std::ops::Range<usize>,
    empty_idx: usize,
    want_non_empty: bool,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<(VortexColumn, MemoryReservation)> {
    let len = range.len();
    let offset = range.start;
    let reservation =
        MemoryConsumer::new("VortexAggregateExec[native_emptiness_col]").register(pool);
    let out_bytes = len.div_ceil(8).saturating_mul(2);
    reservation.try_grow(out_bytes)?;
    let mut builder = BooleanBuilder::with_capacity(len);
    if codes_validity.all_true() {
        crate::vortex_scan::vector::visit_dict_codes(codes, offset, len, ctx, |_, code| {
            builder.append_value((code != empty_idx) == want_non_empty);
        })?;
    } else {
        crate::vortex_scan::vector::visit_dict_codes(codes, offset, len, ctx, |r, code| {
            if codes_validity.value(offset + r) {
                builder.append_value((code != empty_idx) == want_non_empty);
            } else {
                builder.append_null();
            }
        })?;
    }
    Ok((
        VortexColumn::ArrowFallback {
            array: Arc::new(builder.finish()),
            offset: 0,
            len,
        },
        reservation,
    ))
}

/// Evaluates `col <> ''` ([`NativeKernel::IsNonEmpty`]) or `col = ''`
/// ([`NativeKernel::IsEmpty`]) over a [`VortexColumn::Dict`] using shared
/// native byte lengths from [`SharedDictEvalRegistry::get_or_compute_byte_lengths`],
/// avoiding `OnPair` string decompression and preserving SQL `NULL` semantics.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving output bytes
/// fails, or a [`DataFusionError`] if code unpacking or byte-length evaluation fails.
pub(super) fn try_eval_native_emptiness_dict(
    dict: (&DictCodes, &Mask, &VortexArrayRef, usize, usize),
    kernel: NativeKernel,
    shared_eval: &SharedDictEvalRegistry,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<(VortexColumn, MemoryReservation)>> {
    let (codes, codes_validity, values, offset, len) = dict;
    let want_non_empty = matches!(kernel, NativeKernel::IsNonEmpty);
    let codes_all_valid = codes_validity.all_true();
    if let Some((unique_empty, maybe_empty_code)) = fast_empty_code_info(values) {
        let Some(empty_code) = maybe_empty_code else {
            return eval_emptiness_no_empty_entries(
                codes_validity,
                offset,
                len,
                want_non_empty,
                &shared_eval.pool,
            )
            .map(Some);
        };
        if unique_empty {
            return eval_emptiness_unique_empty_code(
                codes,
                codes_validity,
                offset..offset + len,
                empty_code as usize,
                want_non_empty,
                &shared_eval.pool,
                ctx,
            )
            .map(Some);
        }
    }
    let Some(cached_lens) = shared_eval.get_or_compute_byte_lengths(values, ctx)? else {
        return Ok(None);
    };
    let reservation = MemoryConsumer::new("VortexAggregateExec[native_emptiness_col]")
        .register(&shared_eval.pool);
    // 1 bit per row for values + up to 1 bit per row for validity bitmap.
    let out_bytes = len.div_ceil(8).saturating_mul(2);
    if let Err(err) = reservation.try_grow(out_bytes) {
        if matches!(err, DataFusionError::ResourcesExhausted(_)) {
            drop(cached_lens);
            shared_eval.evict_optional_length_cache(values, LengthKind::Bytes);
            return Ok(None);
        }
        return Err(err);
    }

    let lengths = cached_lens.lengths.as_ref();
    let dict_val_mask = cached_lens.validity.as_ref();
    let mut builder = BooleanBuilder::with_capacity(len);
    if codes_all_valid && dict_val_mask.is_none() {
        crate::vortex_scan::vector::visit_dict_codes(codes, offset, len, ctx, |_, code| {
            builder.append_value((lengths[code] > 0) == want_non_empty);
        })?;
    } else {
        crate::vortex_scan::vector::visit_dict_codes(codes, offset, len, ctx, |r, code| {
            let valid = (codes_all_valid || codes_validity.value(offset + r))
                && dict_val_mask.is_none_or(|m| m.value(code));
            if valid {
                builder.append_value((lengths[code] > 0) == want_non_empty);
            } else {
                builder.append_null();
            }
        })?;
    }
    Ok(Some((
        VortexColumn::ArrowFallback {
            array: Arc::new(builder.finish()),
            offset: 0,
            len,
        },
        reservation,
    )))
}

/// Appends emptiness booleans from a primitive byte-length slice `slice`
/// masked by `mask` into `builder`.
fn append_prim_emptiness<T: PartialOrd + Default>(
    slice: &[T],
    mask: &Mask,
    want_non_empty: bool,
    builder: &mut BooleanBuilder,
) {
    let zero = T::default();
    let all_valid = mask.all_true();
    for (r, v) in slice.iter().enumerate() {
        if !all_valid && !mask.value(r) {
            builder.append_null();
        } else {
            builder.append_value((*v > zero) == want_non_empty);
        }
    }
}

/// Evaluates native emptiness on a sliced `OnPair` column using Vortex's
/// `byte_length` kernel without decompressing payloads.
fn eval_onpair_emptiness(
    array: &VortexArrayRef,
    range: std::ops::Range<usize>,
    want_non_empty: bool,
    reservation: MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<(VortexColumn, MemoryReservation)>> {
    let len = range.len();
    let prim_bytes = len.saturating_mul(size_of::<u64>());
    let out_bytes = len.div_ceil(8).saturating_mul(2);
    reservation.try_grow(prim_bytes.saturating_add(out_bytes))?;
    let sliced = if range.start == 0 && len == array.len() {
        array.clone()
    } else {
        array
            .slice(range)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    let Ok(applied) = sliced.apply(&byte_length(root())) else {
        return Ok(None);
    };
    let Ok(prim) = applied.execute::<PrimitiveArray>(ctx) else {
        return Ok(None);
    };
    let mask = prim
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(len, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let mut builder = BooleanBuilder::with_capacity(len);
    match prim.ptype() {
        PType::U8 => {
            append_prim_emptiness(prim.as_slice::<u8>(), &mask, want_non_empty, &mut builder);
        }
        PType::U16 => {
            append_prim_emptiness(prim.as_slice::<u16>(), &mask, want_non_empty, &mut builder);
        }
        PType::U32 => {
            append_prim_emptiness(prim.as_slice::<u32>(), &mask, want_non_empty, &mut builder);
        }
        PType::U64 => {
            append_prim_emptiness(prim.as_slice::<u64>(), &mask, want_non_empty, &mut builder);
        }
        PType::I32 => {
            append_prim_emptiness(prim.as_slice::<i32>(), &mask, want_non_empty, &mut builder);
        }
        PType::I64 => {
            append_prim_emptiness(prim.as_slice::<i64>(), &mask, want_non_empty, &mut builder);
        }
        _ => return Ok(None),
    }
    drop(prim);
    let release = reservation.size().saturating_sub(out_bytes);
    if release > 0 {
        reservation.shrink(release);
    }
    Ok(Some((
        VortexColumn::ArrowFallback {
            array: Arc::new(builder.finish()),
            offset: 0,
            len,
        },
        reservation,
    )))
}

/// Appends emptiness booleans from Arrow `ByteView` descriptors (`StringView` / `BinaryView`).
fn append_view_emptiness(
    views: &[u128],
    array: &dyn arrow::array::Array,
    range: std::ops::Range<usize>,
    want_non_empty: bool,
    builder: &mut BooleanBuilder,
) {
    for i in range {
        if array.is_null(i) {
            builder.append_null();
        } else {
            let byte_len = ByteView::from(views[i]).length;
            builder.append_value((byte_len > 0) == want_non_empty);
        }
    }
}

/// Appends emptiness booleans from Arrow offset-based string or binary arrays.
fn append_offset_emptiness<O: arrow::array::OffsetSizeTrait>(
    offsets: &[O],
    array: &dyn arrow::array::Array,
    range: std::ops::Range<usize>,
    want_non_empty: bool,
    builder: &mut BooleanBuilder,
) {
    for i in range {
        if array.is_null(i) {
            builder.append_null();
        } else {
            builder.append_value((offsets[i + 1] > offsets[i]) == want_non_empty);
        }
    }
}

/// Evaluates native emptiness on an Arrow string or binary `ArrowFallback` column.
fn eval_arrow_emptiness(
    array: &ArrayRef,
    range: std::ops::Range<usize>,
    want_non_empty: bool,
    reservation: MemoryReservation,
) -> DataFusionResult<Option<(VortexColumn, MemoryReservation)>> {
    let len = range.len();
    let out_bytes = len.div_ceil(8).saturating_mul(2);
    let mut builder = BooleanBuilder::with_capacity(len);
    let any = array.as_any();
    if let Some(a) = any.downcast_ref::<StringViewArray>() {
        reservation.try_grow(out_bytes)?;
        append_view_emptiness(a.views(), a, range, want_non_empty, &mut builder);
    } else if let Some(a) = any.downcast_ref::<BinaryViewArray>() {
        reservation.try_grow(out_bytes)?;
        append_view_emptiness(a.views(), a, range, want_non_empty, &mut builder);
    } else if let Some(a) = any.downcast_ref::<StringArray>() {
        reservation.try_grow(out_bytes)?;
        append_offset_emptiness(a.value_offsets(), a, range, want_non_empty, &mut builder);
    } else if let Some(a) = any.downcast_ref::<LargeStringArray>() {
        reservation.try_grow(out_bytes)?;
        append_offset_emptiness(a.value_offsets(), a, range, want_non_empty, &mut builder);
    } else if let Some(a) = any.downcast_ref::<BinaryArray>() {
        reservation.try_grow(out_bytes)?;
        append_offset_emptiness(a.value_offsets(), a, range, want_non_empty, &mut builder);
    } else if let Some(a) = any.downcast_ref::<LargeBinaryArray>() {
        reservation.try_grow(out_bytes)?;
        append_offset_emptiness(a.value_offsets(), a, range, want_non_empty, &mut builder);
    } else {
        return Ok(None);
    }
    Ok(Some((
        VortexColumn::ArrowFallback {
            array: Arc::new(builder.finish()),
            offset: 0,
            len,
        },
        reservation,
    )))
}

/// Evaluates `col <> ''` ([`NativeKernel::IsNonEmpty`]) or `col = ''`
/// ([`NativeKernel::IsEmpty`]) natively on non-dictionary [`VortexColumn`]
/// variants (`OnPair` and Arrow string/binary arrays) without decompressing
/// `OnPair` payloads.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving output bytes
/// fails, or a [`DataFusionError`] if Vortex execution fails.
pub(super) fn try_eval_native_emptiness_on_col(
    col: &VortexColumn,
    kernel: NativeKernel,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<(VortexColumn, MemoryReservation)>> {
    let want_non_empty = matches!(kernel, NativeKernel::IsNonEmpty);
    let reservation =
        MemoryConsumer::new("VortexAggregateExec[native_emptiness_col]").register(pool);
    match col {
        VortexColumn::OnPair { array, offset, len } => eval_onpair_emptiness(
            array,
            *offset..*offset + *len,
            want_non_empty,
            reservation,
            ctx,
        ),
        VortexColumn::ArrowFallback { array, offset, len } => {
            eval_arrow_emptiness(array, *offset..*offset + *len, want_non_empty, reservation)
        }
        _ => Ok(None),
    }
}
