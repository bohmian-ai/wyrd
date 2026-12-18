/// Single-column row filter (a pattern match, or any conjunct reading only the
/// sort column of a lazy front-coded plan) lifted out of the Phase 1 Vortex
/// scan so its verdict is judged once per dictionary entry and reused by every
/// segment and worker that reads the same dictionary values.
struct Phase1RowFilter {
    /// Lifted conjunct rebound to column `0` of [`Self::schema`]: a literal
    /// pattern match or an [`is_entry_judgeable`] term, so it is never `TRUE`
    /// for NULL and a NULL-coded row is rejected without evaluating it.
    expr: Arc<dyn PhysicalExpr>,
    /// One-column schema of the filtered string column.
    schema: SchemaRef,
    /// Ordinal of the filtered column inside each Phase 1 segment.
    seg_col: usize,
    /// Query-scoped single-flight registry of per-dictionary verdict lanes;
    /// it pins each judged values array, so address keys stay sound.
    verdicts: crate::oracle::vortex_engine::dict_eval::SharedDictEvalRegistry,
}

/// Process-wide test counter of the input rows (dictionary entries or plain
/// rows) every [`Phase1RowFilter`] has evaluated.
/// Tests read exact deltas, which relies on nextest running each test in
/// its own process (`.config/nextest.toml`).
#[cfg(test)]
static ROW_FILTER_EVALUATED_ROWS: AtomicUsize = AtomicUsize::new(0);

/// Per-entry verdict lane (`1` = selected) of one dictionary, resolved before
/// a segment's synchronous ingest, plus the charge keeping a lane the registry
/// did not cache accounted until the segment's rows consume it.
struct VerdictLane {
    /// One verdict byte per dictionary entry.
    lane: vortex::array::arrays::PrimitiveArray,
    /// Charge for an uncached lane; `None` when the registry holds it.
    _charge: Option<MemoryReservation>,
}

impl Phase1RowFilter {
    /// Registry expression slot holding this filter's verdict lanes.
    const VERDICT_SLOT: usize = 0;

    /// Most reconstructed entries [`Self::judge_deferred`] evaluates at once.
    const DEFERRED_CHUNK: usize = 1024;

    /// Resolves the verdict lane of `seg`'s filtered dictionary, judging
    /// every entry once under the registry's single flight. A worker whose
    /// peer is judging the same dictionary awaits it (or `cancel`) without
    /// parking its thread. Returns `None` when the column is not
    /// dictionary-encoded.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if decoding or evaluation fails, the
    /// pool refuses the evaluation charge, or `cancel` fires.
    async fn resolve_lane(
        &self,
        seg: &DecodedSegment,
        ctx: &mut ExecutionCtx,
        cancel: &CancellationToken,
    ) -> DataFusionResult<Option<VerdictLane>> {
        use crate::oracle::vortex_engine::dict_eval::CachedEvalResult;
        let VortexColumn::Dict { values, .. } = &seg.columns[self.seg_col] else {
            return Ok(None);
        };
        let mut built = None;
        let charged = self
            .verdicts
            .get_or_eval_async(values, Self::VERDICT_SLOT, cancel, |reservation| {
                let lane = self.judge_dictionary(values, &mut *ctx, reservation)?;
                // The lane keeps its own charge in case the registry refuses
                // the cached copy; it is released once the registry holds it.
                let own = reservation.split(lane.len().min(reservation.size()));
                built = Some((lane.clone(), own));
                Ok(Some(CachedEvalResult::Values {
                    values: lane.into_array(),
                    compacted: None,
                }))
            })
            .await?;
        let (lane, charge) = match (charged, built) {
            (Some(cached), _) => match &**cached {
                CachedEvalResult::Values { values: lane, .. } => (
                    lane.clone()
                        .execute::<vortex::array::arrays::PrimitiveArray>(ctx)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?,
                    None,
                ),
                CachedEvalResult::Constant(_) => {
                    return Err(DataFusionError::Internal(
                        "row filter verdict lane cached as a constant".to_owned(),
                    ));
                }
            },
            (None, Some((lane, own))) => (lane, Some(own)),
            (None, None) => {
                let mut own = self.verdicts.new_eval_scratch_reservation();
                (self.judge_dictionary(values, ctx, &mut own)?, Some(own))
            }
        };
        Ok(Some(VerdictLane {
            lane,
            _charge: charge,
        }))
    }

    /// Writes the filter verdict of every row of `seg` into `selected`
    /// (`true` only where the predicate is `TRUE`; `NULL` rejects) and returns
    /// the selected row count. A dictionary-encoded column reads `lane`, the
    /// result of [`Self::resolve_lane`] for the same segment. A plain column
    /// is converted to Arrow and evaluated under an evaluation-scratch charge
    /// on the registry's query pool: one view slot plus validity per row and
    /// the decoded payload bound are admitted before conversion, any cast to
    /// the predicate's input type before the cast, the converted column plus
    /// the boolean verdict's value and validity bitmaps before evaluation, and
    /// the charge is released when the verdict has been read.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if decoding the column, evaluating the
    /// predicate, or reading dictionary codes fails, if a dictionary-encoded
    /// column arrives without its lane, or if the pool refuses the plain
    /// column's evaluation scratch.
    fn select_rows(
        &self,
        seg: &DecodedSegment,
        lane: Option<&VerdictLane>,
        selected: &mut Vec<bool>,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<usize> {
        selected.clear();
        selected.resize(seg.len, false);
        let VortexColumn::Dict {
            codes,
            codes_validity,
            offset,
            ..
        } = &seg.columns[self.seg_col]
        else {
            use crate::oracle::vortex_engine::key_layout as kl;
            let col = &seg.columns[self.seg_col];
            let bitmap = seg.len.div_ceil(8);
            let scratch = self.verdicts.new_eval_scratch_reservation();
            scratch.try_grow(seg.len.saturating_mul(16).saturating_add(bitmap))?;
            scratch.try_grow(kl::vortex_col_decode_payload_bound(col, &scratch, ctx)?)?;
            let raw = kl::vortex_col_to_arrow_raw(col, ctx)?;
            scratch.try_resize(raw.get_array_memory_size())?;
            let input = self.cast_admitted(raw, &scratch)?;
            scratch.try_resize(
                input
                    .get_array_memory_size()
                    .saturating_add(bitmap.saturating_mul(2)),
            )?;
            let verdict = self.evaluate(input)?;
            let mut count = 0_usize;
            for (r, hit) in selected.iter_mut().enumerate() {
                *hit = verdict.is_valid(r) && verdict.value(r);
                count += usize::from(*hit);
            }
            return Ok(count);
        };
        let lane = lane
            .ok_or_else(|| {
                DataFusionError::Internal("dictionary row filter without verdict lane".to_owned())
            })?
            .lane
            .as_slice::<u8>();
        let all_valid = matches!(codes_validity, Mask::AllTrue(_));
        let mut count = 0_usize;
        let mut out_of_range = None;
        crate::oracle::vortex_engine::vector::visit_dict_codes(
            codes,
            *offset,
            seg.len,
            ctx,
            |r, code| {
                // NULL rows stay rejected: `expr` is never `TRUE` for NULL.
                if !all_valid && !codes_validity.value(offset + r) {
                    return;
                }
                match lane.get(code) {
                    Some(&verdict) => {
                        selected[r] = verdict != 0;
                        count += usize::from(verdict);
                    }
                    None => out_of_range = Some(code),
                }
            },
        )?;
        match out_of_range {
            Some(code) => Err(DataFusionError::Execution(format!(
                "dictionary code {code} out of range for {}-entry dictionary",
                lane.len()
            ))),
            None => Ok(count),
        }
    }

    /// Evaluates the predicate over every entry of `values` with the ordinary
    /// Arrow evaluator, charging each buffer to `reservation` before it is
    /// allocated: one view slot plus validity per entry first, then the
    /// stored uncompressed lengths when `OnPair`- or FSST-compressed (held
    /// through decoding, which materializes them again), then the decoded
    /// payload (bounded by those lengths, else by the encoded size), any cast
    /// copy (both live together), and the boolean verdict and lane. Raw
    /// front-coded values a lazy sort column left deferred are judged by
    /// [`Self::judge_deferred`] without expanding the dictionary.
    /// On return `reservation` holds exactly the lane's bytes.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Arrow decoding, casting, evaluation,
    /// or a memory charge fails.
    fn judge_dictionary(
        &self,
        values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
        reservation: &mut MemoryReservation,
    ) -> DataFusionResult<vortex::array::arrays::PrimitiveArray> {
        use vortex::arrow::ExecuteArrowExt as _;
        if let Some(dict) = crate::oracle::vortex_scan::DeferredFrontCoded::detect(values, ctx) {
            return self.judge_deferred(&dict, ctx, reservation);
        }
        let len = values.len();
        reservation.try_grow(len.saturating_mul(16).saturating_add(len.div_ceil(8)))?;
        let entry_bytes =
            crate::oracle::vortex_engine::key_layout::vortex_array_decode_payload_bound(
                values,
                0..len,
                reservation,
                ctx,
            )?
            .unwrap_or_else(|| usize::try_from(values.nbytes()).unwrap_or(usize::MAX));
        reservation.try_grow(entry_bytes)?;
        let decoded = values
            .clone()
            .execute_arrow(None, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        reservation.try_resize(decoded.get_array_memory_size())?;
        let decoded = self.cast_admitted(decoded, reservation)?;
        reservation.try_resize(
            decoded
                .get_array_memory_size()
                .saturating_add(len.div_ceil(8).saturating_mul(2))
                .saturating_add(len),
        )?;
        let verdict = self.evaluate(decoded)?;
        let lane = (0..verdict.len())
            .map(|i| u8::from(verdict.is_valid(i) && verdict.value(i)))
            .collect();
        drop(verdict);
        reservation.try_resize(len)?;
        Ok(lane)
    }

    /// Judges deferred front-coded `dict` without expanding it whole. An
    /// emptiness test ([`Self::emptiness`]) is judged from each entry's
    /// header byte length
    /// ([`visit_byte_lengths`](crate::oracle::vortex_scan::DeferredFrontCoded::visit_byte_lengths)),
    /// reconstructing no entry and validating no UTF-8. Any other predicate
    /// runs the same Arrow evaluator as [`Self::judge_dictionary`], over
    /// chunks of at most [`Self::DEFERRED_CHUNK`] reconstructed entries.
    /// `reservation` holds the lane for the whole pass;
    /// restart-block decoding and rolling reconstruction are charged to its
    /// children before they allocate, and each chunk ([`DeferredChunk`])
    /// charges its view, validity, and payload buffers before they allocate
    /// or grow, then its cast copy and verdict bitmaps, all released once the
    /// chunk's verdicts are in the lane. On return `reservation` holds
    /// exactly the lane's bytes.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if a memory charge, decoding, an entry,
    /// casting, or evaluation fails.
    fn judge_deferred(
        &self,
        dict: &crate::oracle::vortex_scan::DeferredFrontCoded,
        ctx: &mut ExecutionCtx,
        reservation: &mut MemoryReservation,
    ) -> DataFusionResult<vortex::array::arrays::PrimitiveArray> {
        let len = dict.len();
        reservation.try_grow(len)?;
        let mut lane = Vec::with_capacity(len);
        if let Some(selects_empty) = self.emptiness() {
            // A NULL entry fails both: `NULL = ''` and `NULL <> ''` are NULL.
            dict.visit_byte_lengths(ctx, reservation, |bytes| {
                lane.push(u8::from(bytes.is_some_and(|n| (n == 0) == selects_empty)));
            })?;
        } else {
            let chunk_charge = reservation.new_empty();
            let mut chunk = DeferredChunk::default();
            dict.visit_entries(ctx, reservation, |_, entry| {
                chunk.push(entry, Self::DEFERRED_CHUNK, &chunk_charge)?;
                if chunk.views.len() == Self::DEFERRED_CHUNK {
                    self.judge_chunk(chunk.finish()?, &chunk_charge, &mut lane)?;
                }
                Ok(())
            })?;
            if !chunk.views.is_empty() {
                self.judge_chunk(chunk.finish()?, &chunk_charge, &mut lane)?;
            }
        }
        Ok(vortex::array::arrays::PrimitiveArray::new(
            vortex::buffer::Buffer::from(lane),
            vortex::array::validity::Validity::NonNullable,
        ))
    }

    /// Returns whether the lifted predicate is an emptiness test of its
    /// column, `Some(true)` for `col = ''` and `Some(false)` for `col <> ''`
    /// (either operand order), whose per-entry verdict needs only the entry's
    /// byte length; `None` for any other predicate.
    fn emptiness(&self) -> Option<bool> {
        let bin = (self.expr.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>()?;
        let selects_empty = match bin.op() {
            Operator::Eq => true,
            Operator::NotEq => false,
            _ => return None,
        };
        let is_column = |e: &Arc<dyn PhysicalExpr>| (e.as_ref() as &dyn Any).is::<Column>();
        let is_empty = |e: &Arc<dyn PhysicalExpr>| {
            (e.as_ref() as &dyn Any)
                .downcast_ref::<Literal>()
                .is_some_and(|lit| lit.value().try_as_str() == Some(Some("")))
        };
        let (l, r) = (bin.left(), bin.right());
        ((is_column(l) && is_empty(r)) || (is_empty(l) && is_column(r))).then_some(selects_empty)
    }

    /// Evaluates the entries of `binary` (charged to `charge`), appends their
    /// verdicts to `lane`, and releases the chunk's charge.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if an entry is not valid for the
    /// predicate's input type, or casting, evaluation, or a charge fails.
    fn judge_chunk(
        &self,
        binary: arrow::array::BinaryViewArray,
        charge: &MemoryReservation,
        lane: &mut Vec<u8>,
    ) -> DataFusionResult<()> {
        let rows = binary.len();
        let input = if matches!(
            self.schema.field(0).data_type(),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        ) {
            let strings = binary
                .to_string_view()
                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
            Arc::new(strings) as ArrayRef
        } else {
            Arc::new(binary) as ArrayRef
        };
        let input = self.cast_admitted(input, charge)?;
        charge.try_grow(rows.div_ceil(8).saturating_mul(2))?;
        let verdict = self.evaluate(input)?;
        lane.extend((0..rows).map(|i| u8::from(verdict.is_valid(i) && verdict.value(i))));
        charge.free();
        Ok(())
    }

    /// Casts `decoded` to the predicate's input type, admitting the output to
    /// `reservation` before it is allocated. `reservation` must already hold
    /// `decoded`; both stay charged while live together, and on return it
    /// holds the result alone. String views are bounded by their exact value
    /// lengths, because views sharing one buffer are copied once per row; any
    /// other array by its own footprint; both plus one 16-byte slot and
    /// validity per row.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if the pool refuses the charge or the
    /// cast fails.
    fn cast_admitted(
        &self,
        decoded: ArrayRef,
        reservation: &MemoryReservation,
    ) -> DataFusionResult<ArrayRef> {
        use arrow::array::{AsArray as _, ByteView};
        let field_dt = self.schema.field(0).data_type();
        if decoded.data_type() == field_dt {
            return Ok(decoded);
        }
        let views = decoded
            .as_string_view_opt()
            .map(arrow::array::StringViewArray::views)
            .or_else(|| {
                decoded
                    .as_binary_view_opt()
                    .map(arrow::array::BinaryViewArray::views)
            });
        let payload = views.map_or_else(
            || decoded.get_array_memory_size(),
            |v| v.iter().map(|&w| ByteView::from(w).length as usize).sum(),
        );
        let len = decoded.len();
        let decoded_bytes = reservation.size();
        reservation.try_grow(
            payload
                .saturating_add(len.saturating_add(1).saturating_mul(16))
                .saturating_add(len.div_ceil(8)),
        )?;
        let cast = arrow::compute::cast(&decoded, field_dt)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        reservation.try_resize(decoded_bytes.saturating_add(cast.get_array_memory_size()))?;
        drop(decoded);
        reservation.try_resize(cast.get_array_memory_size())?;
        Ok(cast)
    }

    /// Evaluates the rebound predicate over one input column.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if batch assembly or evaluation fails or
    /// the predicate does not produce a boolean array.
    fn evaluate(&self, input: ArrayRef) -> DataFusionResult<arrow::array::BooleanArray> {
        let len = input.len();
        #[cfg(test)]
        ROW_FILTER_EVALUATED_ROWS.fetch_add(len, AtomicOrdering::Relaxed);
        let batch = RecordBatch::try_new(Arc::clone(&self.schema), vec![input])
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        let out = self.expr.evaluate(&batch)?.into_array(len)?;
        out.as_any()
            .downcast_ref::<arrow::array::BooleanArray>()
            .cloned()
            .ok_or_else(|| {
                DataFusionError::Internal("row filter did not produce booleans".to_owned())
            })
    }
}

/// Reconstructed front-coded entries [`Phase1RowFilter::judge_deferred`] has
/// not judged yet, held as the parts of an Arrow `BinaryView` array so every
/// buffer is charged before it allocates or grows (an Arrow builder grows its
/// blocks opaquely).
#[derive(Default)]
struct DeferredChunk {
    /// One Arrow view per entry; entries up to 12 bytes are inlined.
    views: Vec<u128>,
    /// Bytes of the entries longer than 12 bytes, in one data block.
    data: Vec<u8>,
    /// `false` for a NULL entry.
    valid: Vec<bool>,
}

impl DeferredChunk {
    /// Appends `entry` (`None` for NULL), charging `charge` first: views,
    /// validity, and its null bitmap for `cap` entries when the chunk starts,
    /// and the whole replacement data block (at least doubling) before it
    /// grows, releasing the old block's charge once its bytes have moved.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the pool refuses a
    /// charge or the data block would pass `u32` offsets.
    fn push(
        &mut self,
        entry: Option<&[u8]>,
        cap: usize,
        charge: &MemoryReservation,
    ) -> DataFusionResult<()> {
        if self.views.capacity() == 0 {
            charge.try_grow(
                cap.saturating_mul(size_of::<u128>() + size_of::<bool>())
                    .saturating_add(cap.div_ceil(8)),
            )?;
            self.views.reserve_exact(cap);
            self.valid.reserve_exact(cap);
        }
        let bytes = entry.unwrap_or_default();
        let mut offset = 0;
        if bytes.len() > 12 {
            offset = u32::try_from(self.data.len()).map_err(|_| {
                DataFusionError::ResourcesExhausted(
                    "deferred dictionary chunk exceeds u32 view offsets".to_owned(),
                )
            })?;
            let needed = self.data.len().saturating_add(bytes.len());
            if needed > self.data.capacity() {
                // The reallocation holds the old and new blocks at once, so
                // charge the whole new block first and release the old one
                // only after the bytes moved.
                let old = self.data.capacity();
                let grown = needed.max(old.saturating_mul(2));
                charge.try_grow(grown)?;
                self.data.reserve_exact(grown - self.data.len());
                charge.shrink(old);
            }
            self.data.extend_from_slice(bytes);
        }
        self.views.push(arrow::array::builder::make_view(bytes, 0, offset));
        self.valid.push(entry.is_some());
        Ok(())
    }

    /// Moves the buffered entries into a `BinaryView` array without copying,
    /// leaving the chunk empty; the caller's charge still covers them.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Arrow rejects the views.
    fn finish(&mut self) -> DataFusionResult<arrow::array::BinaryViewArray> {
        let valid = std::mem::take(&mut self.valid);
        let nulls = valid.contains(&false).then(|| arrow::buffer::NullBuffer::from(valid));
        arrow::array::BinaryViewArray::try_new(
            std::mem::take(&mut self.views).into(),
            vec![arrow::buffer::Buffer::from_vec(std::mem::take(&mut self.data))],
            nulls,
        )
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
    }
}
