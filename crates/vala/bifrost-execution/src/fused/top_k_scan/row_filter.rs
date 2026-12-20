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
    verdicts: crate::vortex_engine::dict_eval::SharedDictEvalRegistry,
}

/// Process-wide test counter of the input rows (dictionary entries or plain
/// rows) every [`Phase1RowFilter`] has evaluated, natively or through Arrow.
/// Tests read exact deltas, which relies on nextest running each test in
/// its own process (`.config/nextest.toml`).
#[cfg(test)]
static ROW_FILTER_EVALUATED_ROWS: AtomicUsize = AtomicUsize::new(0);

/// Process-wide test counter of the input rows every [`Phase1RowFilter`]
/// evaluated through the Arrow evaluator; a [`LiteralMatch`] predicate adds
/// none. Same exact-delta contract as [`ROW_FILTER_EVALUATED_ROWS`].
#[cfg(test)]
static ROW_FILTER_ARROW_ROWS: AtomicUsize = AtomicUsize::new(0);

/// Process-wide test counter of the input rows
/// [`Phase1RowFilter::cast_admitted`] actually cast. Same exact-delta
/// contract as [`ROW_FILTER_EVALUATED_ROWS`].
#[cfg(test)]
static ROW_FILTER_CAST_ROWS: AtomicUsize = AtomicUsize::new(0);

/// Process-wide test counter of the dictionary entries
/// [`LiteralMatch::judge_values`] decoded into a rebuilt `VarBinView` before
/// judging; `VarBin` and `VarBinView` dictionaries add none. Same
/// exact-delta contract as [`ROW_FILTER_EVALUATED_ROWS`].
#[cfg(test)]
static ROW_FILTER_VIEW_REBUILT_ROWS: AtomicUsize = AtomicUsize::new(0);

/// Process-wide test counter of compiled [`memchr::memmem::Finder`] values
/// constructed by [`LiteralMatch::new`]. Same exact-delta contract as
/// [`ROW_FILTER_EVALUATED_ROWS`].
#[cfg(test)]
static LITERAL_FINDER_BUILDS: AtomicUsize = AtomicUsize::new(0);

/// Where a [`LiteralMatch`] needle must sit in an entry.
#[derive(Clone, Copy)]
enum LiteralShape {
    /// The whole entry (`= 'x'`, `LIKE 'x'`).
    Exact,
    /// The entry's start (`LIKE 'x%'`).
    Prefix,
    /// The entry's end (`LIKE '%x'`).
    Suffix,
    /// Anywhere in the entry (`LIKE '%x%'`).
    Contains,
}

/// A lifted predicate that is a literal string test, judged directly on a
/// dictionary entry's native bytes with no Arrow array: case-sensitive
/// `col [NOT] LIKE` a pattern without `_`, `\` escapes, or any `%` beyond
/// one leading and one trailing anchor, or
/// `col = / <> 'x'` in either operand order. The needle borrows the
/// predicate's literal. Like the predicate, it is never `TRUE` for a NULL
/// entry, in either polarity.
struct LiteralMatch<'a> {
    /// Where `needle` must sit.
    shape: LiteralShape,
    /// The pattern with its `%` anchors stripped, or the compared literal.
    needle: &'a str,
    /// `true` for `NOT LIKE` and `<>`.
    negated: bool,
    /// Borrowed substring searcher compiled once for nonempty
    /// [`LiteralShape::Contains`] needles.
    finder: Option<memchr::memmem::Finder<'a>>,
}

/// Direct zero-copy UTF-8 dictionary storage (`VarBin` or `VarBinView`) for
/// checked per-entry byte access without whole-value conversion.
enum DirectDictValues {
    /// Flat `VarBin` with primitive offsets and contiguous payload bytes.
    VarBin { offsets: vortex::array::arrays::PrimitiveArray, bytes: vortex::buffer::ByteBuffer, mask: Mask },
    /// Flat `VarBinView` sharing its view buffers.
    VarBinView { view: VarBinViewArray, mask: Mask },
}

impl DirectDictValues {
    /// Opens `values` for direct checked access, returning `Ok(None)` for
    /// unsupported encodings (or non-primitive `VarBin` offsets when
    /// `!allow_decode_offsets`). Calls `charge` before allocating buffers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `charge`, offset decode, or validity fails.
    fn try_open(
        values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
        allow_decode_offsets: bool,
        mut charge: impl FnMut(usize) -> DataFusionResult<()>,
    ) -> DataFusionResult<Option<Self>> {
        use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
        use vortex::array::arrays::{Primitive, PrimitiveArray, VarBin, VarBinView};
        let ext = |e| DataFusionError::External(Box::new(e));
        let len = values.len();
        if let Some(vb) = values.as_opt::<VarBin>() {
            let decode = !vb.offsets().is::<Primitive>();
            if decode && !allow_decode_offsets { return Ok(None); }
            charge(len.div_ceil(8).saturating_add(usize::from(decode) * len.saturating_add(1).saturating_mul(8)))?;
            let offsets = vb.offsets().clone().execute::<PrimitiveArray>(ctx).map_err(ext)?;
            let mask = vb.validity().map_err(ext)?.execute_mask(len, ctx).map_err(ext)?;
            Ok(Some(Self::VarBin { offsets, bytes: vb.bytes().clone(), mask }))
        } else if let Some(view) = values.as_opt::<VarBinView>() {
            charge(len.div_ceil(8))?;
            let view = view.into_owned();
            let mask = view.validity().map_err(ext)?.execute_mask(len, ctx).map_err(ext)?;
            Ok(Some(Self::VarBinView { view, mask }))
        } else {
            Ok(None)
        }
    }

    /// Returns the dictionary entry count.
    #[inline] fn len(&self) -> usize { self.mask().len() }

    /// Returns the entry validity mask.
    #[inline] const fn mask(&self) -> &Mask {
        match self { Self::VarBin { mask, .. } | Self::VarBinView { mask, .. } => mask }
    }

    /// Returns heap bytes held by a materialized validity bitmap, if any.
    #[inline] fn mask_bytes(&self) -> usize {
        if matches!(self.mask(), Mask::Values(_)) { self.len().div_ceil(8) } else { 0 }
    }

    /// Returns the byte slice of valid entry `i` after bounds checking.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `i` or its offsets are out of bounds.
    #[inline] fn bytes_at(&self, i: usize) -> DataFusionResult<&[u8]> {
        use crate::storage::dictionary::onpair::varbinview_bytes_at;
        use num_traits::ToPrimitive;
        match self {
            Self::VarBin { offsets, bytes, .. } => vortex::array::match_each_integer_ptype!(offsets.ptype(), |P| {
                let offs = offsets.as_slice::<P>();
                let (s, e) = (offs.get(i).and_then(ToPrimitive::to_usize), offs.get(i + 1).and_then(ToPrimitive::to_usize));
                s.zip(e).and_then(|(s, e)| bytes.as_slice().get(s..e))
                    .ok_or_else(|| DataFusionError::Execution(format!("dictionary entry {i}: offsets out of bounds")))
            }),
            Self::VarBinView { view, .. } if i < view.len() => Ok(varbinview_bytes_at(view, i)),
            Self::VarBinView { view, .. } => Err(DataFusionError::Execution(format!(
                "dictionary entry {i}: index out of bounds for {}-entry dictionary", view.len()
            ))),
        }
    }

    /// Returns entry `i` (`None` for NULL) after checking bounds and validity.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `i` or its offsets are out of bounds.
    #[inline] fn entry(&self, i: usize) -> DataFusionResult<Option<&[u8]>> {
        if i >= self.len() {
            return Err(DataFusionError::Execution(format!("dictionary code {i} out of range for {}-entry dictionary", self.len())));
        }
        if self.mask().all_true() || self.mask().value(i) { self.bytes_at(i).map(Some) } else { Ok(None) }
    }
}

impl<'a> LiteralMatch<'a> {
    /// Builds a matcher for `needle`, compiling a borrowed substring searcher
    /// only for nonempty [`LiteralShape::Contains`] patterns.
    fn new(shape: LiteralShape, needle: &'a str, negated: bool) -> Self {
        let finder = (matches!(shape, LiteralShape::Contains) && !needle.is_empty()).then(|| {
            #[cfg(test)]
            LITERAL_FINDER_BUILDS.fetch_add(1, AtomicOrdering::Relaxed);
            memchr::memmem::Finder::new(needle.as_bytes())
        });
        Self { shape, needle, negated, finder }
    }

    /// Classifies `expr`, rebound to column `0`, returning `None` for every
    /// predicate that needs the Arrow evaluator: `ILIKE`, `_` or escaped
    /// patterns, any `%` beyond one leading and one trailing anchor (so
    /// `%%x%%` and `%x%y%`), NULL literals, other operators, and any other
    /// expression shape.
    fn classify(expr: &'a Arc<dyn PhysicalExpr>) -> Option<Self> {
        use datafusion::physical_expr::expressions::LikeExpr;
        let is_column = |e: &Arc<dyn PhysicalExpr>| (e.as_ref() as &dyn Any).is::<Column>();
        let literal = |e: &'a Arc<dyn PhysicalExpr>| {
            (e.as_ref() as &dyn Any)
                .downcast_ref::<Literal>()?
                .value()
                .try_as_str()
                .flatten()
        };
        let any = expr.as_ref() as &dyn Any;
        if let Some(like) = any.downcast_ref::<LikeExpr>() {
            if like.case_insensitive() || !is_column(like.expr()) {
                return None;
            }
            let pattern = literal(like.pattern())?;
            let (body, leading) = pattern.strip_prefix('%').map_or((pattern, false), |b| (b, true));
            let (needle, trailing) = body.strip_suffix('%').map_or((body, false), |n| (n, true));
            if needle.contains(['%', '_', '\\']) {
                return None;
            }
            let shape = match (leading, trailing) {
                (false, false) => LiteralShape::Exact,
                (false, true) => LiteralShape::Prefix,
                (true, false) => LiteralShape::Suffix,
                (true, true) => LiteralShape::Contains,
            };
            return Some(Self::new(shape, needle, like.negated()));
        }
        let bin = any.downcast_ref::<BinaryExpr>()?;
        let negated = match bin.op() {
            Operator::Eq => false,
            Operator::NotEq => true,
            _ => return None,
        };
        let (l, r) = (bin.left(), bin.right());
        let needle = if is_column(l) { literal(r)? } else { literal(l).filter(|_| is_column(r))? };
        Some(Self::new(LiteralShape::Exact, needle, negated))
    }

    /// Returns `Some(selects_empty)` when the verdict needs only an entry's
    /// byte length (`= ''` selects empty entries, `<> ''` non-empty ones).
    fn emptiness(&self) -> Option<bool> {
        (matches!(self.shape, LiteralShape::Exact) && self.needle.is_empty())
            .then_some(!self.negated)
    }

    /// Returns the verdict for one entry (`None` is NULL and never matches).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if a non-NULL entry is not
    /// UTF-8, as converting it to an Arrow string would.
    fn matches(&self, entry: Option<&[u8]>) -> DataFusionResult<bool> {
        #[cfg(test)]
        ROW_FILTER_EVALUATED_ROWS.fetch_add(1, AtomicOrdering::Relaxed);
        let Some(bytes) = entry else {
            return Ok(false);
        };
        if simdutf8::basic::from_utf8(bytes).is_err() {
            let msg = std::str::from_utf8(bytes)
                .err()
                .map_or_else(|| "invalid utf-8".to_owned(), |e| e.to_string());
            return Err(DataFusionError::Execution(format!("dictionary entry: {msg}")));
        }
        let needle = self.needle.as_bytes();
        let hit = match self.shape {
            LiteralShape::Exact => bytes == needle,
            LiteralShape::Prefix => bytes.starts_with(needle),
            LiteralShape::Suffix => bytes.ends_with(needle),
            LiteralShape::Contains => self.finder.as_ref().is_none_or(|f| f.find(bytes).is_some()),
        };
        Ok(hit != self.negated)
    }

    /// Returns the verdict lane of the `mask.len()` entries, charging
    /// `reservation` for it before it allocates and reading a valid entry's
    /// bytes through `entry` (a NULL entry never matches and is not read).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if the charge, `entry`, or
    /// [`Self::matches`] fails.
    fn verdict_lane<'b>(
        &self,
        mask: &Mask,
        reservation: &MemoryReservation,
        entry: impl Fn(usize) -> DataFusionResult<&'b [u8]>,
    ) -> DataFusionResult<Vec<u8>> {
        reservation.try_grow(mask.len())?;
        let mut lane = Vec::with_capacity(mask.len());
        let all_valid = mask.all_true();
        for i in 0..mask.len() {
            let bytes = if all_valid || mask.value(i) { Some(entry(i)?) } else { None };
            lane.push(u8::from(self.matches(bytes)?));
        }
        Ok(lane)
    }

    /// Judges every entry of `values` from its native string bytes, never
    /// converting to Arrow or casting. A `VarBin` dictionary (a warm retained
    /// flat dictionary) is read in place through its offsets and contiguous
    /// bytes, and a `VarBinView` one through its views; neither allocates
    /// beyond the validity mask, the lane, and, for non-primitive `VarBin`
    /// offsets, their decoded copy. Any other encoding (`OnPair`, FSST) is
    /// first decoded to a canonical `VarBinView` ([`Self::rebuild_view`]).
    /// Each buffer is charged to `reservation` before it allocates; on return
    /// `reservation` holds exactly the lane's bytes.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if a charge, decoding, reading the
    /// validity or offsets, or an entry ([`Self::matches`]) fails.
    fn judge_values(
        &self,
        values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
        reservation: &mut MemoryReservation,
        work: Option<&mut TopKWork>,
    ) -> DataFusionResult<vortex::array::arrays::PrimitiveArray> {
        use crate::storage::dictionary::onpair::varbinview_bytes_at;
        use vortex::array::arrays::PrimitiveArray;
        let external = |e| DataFusionError::External(Box::new(e));
        let len = values.len();
        let (lane, is_direct) = if let Some(direct) =
            DirectDictValues::try_open(values, ctx, true, |b| reservation.try_grow(b))?
        {
            let lane = self.verdict_lane(direct.mask(), reservation, |i| direct.bytes_at(i))?;
            (lane, true)
        } else {
            let view = Self::rebuild_view(values, ctx, reservation)?;
            let mask = view
                .validity()
                .map_err(external)?
                .execute_mask(len, ctx)
                .map_err(external)?;
            let lane =
                self.verdict_lane(&mask, reservation, |i| Ok(varbinview_bytes_at(&view, i)))?;
            (lane, false)
        };
        if let Some(w) = work {
            if is_direct {
                w.direct_entries = w.direct_entries.saturating_add(u64::try_from(len).unwrap_or(u64::MAX));
            } else {
                w.record_rebuilt(values, len);
            }
        }
        reservation.try_resize(len)?;
        Ok(PrimitiveArray::new(Buffer::from(lane), Validity::NonNullable))
    }

    /// Decodes `values` (neither `VarBin` nor `VarBinView`) to a canonical
    /// `VarBinView`, charging `reservation` one view slot plus validity per
    /// entry and then the decoded payload bound (staging any stored
    /// uncompressed lengths) before it allocates. The caller releases the
    /// charge.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if a charge or decoding fails.
    fn rebuild_view(
        values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
        reservation: &MemoryReservation,
    ) -> DataFusionResult<VarBinViewArray> {
        let len = values.len();
        #[cfg(test)]
        ROW_FILTER_VIEW_REBUILT_ROWS.fetch_add(len, AtomicOrdering::Relaxed);
        reservation.try_grow(len.saturating_mul(16).saturating_add(len.div_ceil(8)))?;
        let entry_bytes =
            crate::vortex_engine::key_layout::vortex_array_decode_payload_bound(
                values,
                0..len,
                reservation,
                ctx,
            )?
            .unwrap_or_else(|| usize::try_from(values.nbytes()).unwrap_or(usize::MAX));
        reservation.try_grow(entry_bytes)?;
        values
            .clone()
            .execute::<VarBinViewArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))
    }
}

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
        mut work: Option<&mut TopKWork>,
    ) -> DataFusionResult<Option<VerdictLane>> {
        use crate::vortex_engine::dict_eval::CachedEvalResult;
        let VortexColumn::Dict { values, .. } = &seg.columns[self.seg_col] else {
            return Ok(None);
        };
        let mut built = None;
        let charged = self
            .verdicts
            .get_or_eval_async(values, Self::VERDICT_SLOT, cancel, |reservation| {
                let lane = self.judge_dictionary(values, &mut *ctx, reservation, work.as_deref_mut())?;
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
            (Some(cached), built) => {
                if built.is_none()
                    && let Some(w) = work
                {
                    w.lane_reuses = w.lane_reuses.saturating_add(1);
                }
                match &**cached {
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
                }
            }
            (None, Some((lane, own))) => (lane, Some(own)),
            (None, None) => {
                let mut own = self.verdicts.new_eval_scratch_reservation();
                (self.judge_dictionary(values, ctx, &mut own, work)?, Some(own))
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
        work: Option<&mut TopKWork>,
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
            use crate::vortex_engine::key_layout as kl;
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
            if let Some(w) = work {
                w.plain_rows = w.plain_rows.saturating_add(u64::try_from(seg.len).unwrap_or(u64::MAX));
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
        crate::vortex_engine::vector::visit_dict_codes(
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

    /// Evaluates the predicate over every entry of `values`. Raw front-coded
    /// values a lazy sort column left deferred are judged by
    /// [`Self::judge_deferred`] without expanding the dictionary; a
    /// [`LiteralMatch`] predicate is judged on the native entry bytes
    /// ([`LiteralMatch::judge_values`]). Any other predicate runs the
    /// ordinary Arrow evaluator, charging each buffer to `reservation`
    /// before it is allocated: one view slot plus validity per entry first,
    /// then the stored uncompressed lengths when `OnPair`- or FSST-compressed
    /// (held through decoding, which materializes them again), then the
    /// decoded payload (bounded by those lengths, else by the encoded size),
    /// any cast copy (both live together), and the boolean verdict and lane.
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
        mut work: Option<&mut TopKWork>,
    ) -> DataFusionResult<vortex::array::arrays::PrimitiveArray> {
        use vortex::arrow::ExecuteArrowExt as _;
        if let Some(w) = work.as_deref_mut() {
            w.lane_builds = w.lane_builds.saturating_add(1);
        }
        let literal = LiteralMatch::classify(&self.expr);
        if let Some(dict) = crate::vortex_scan::DeferredFrontCoded::detect(values, ctx) {
            if let Some(w) = work {
                w.deferred_entries = w.deferred_entries.saturating_add(u64::try_from(dict.len()).unwrap_or(u64::MAX));
            }
            return self.judge_deferred(&dict, literal.as_ref(), ctx, reservation);
        }
        if let Some(literal) = literal {
            return literal.judge_values(values, ctx, reservation, work);
        }
        let len = values.len();
        reservation.try_grow(len.saturating_mul(16).saturating_add(len.div_ceil(8)))?;
        let entry_bytes =
            crate::vortex_engine::key_layout::vortex_array_decode_payload_bound(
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
        if let Some(w) = work {
            w.record_rebuilt(values, len);
        }
        let lane = (0..verdict.len())
            .map(|i| u8::from(verdict.is_valid(i) && verdict.value(i)))
            .collect();
        drop(verdict);
        reservation.try_resize(len)?;
        Ok(lane)
    }

    /// Judges deferred front-coded `dict` without expanding it whole. An
    /// emptiness test ([`LiteralMatch::emptiness`]) is judged from each
    /// entry's header byte length
    /// ([`visit_byte_lengths`](crate::vortex_scan::DeferredFrontCoded::visit_byte_lengths)),
    /// reconstructing no entry and validating no UTF-8. Any other `literal`
    /// is judged on each rolling reconstructed entry's bytes with no Arrow
    /// array. Any other predicate runs the same Arrow evaluator as
    /// [`Self::judge_dictionary`], over chunks of at most
    /// [`Self::DEFERRED_CHUNK`] reconstructed entries.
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
        dict: &crate::vortex_scan::DeferredFrontCoded,
        literal: Option<&LiteralMatch<'_>>,
        ctx: &mut ExecutionCtx,
        reservation: &mut MemoryReservation,
    ) -> DataFusionResult<vortex::array::arrays::PrimitiveArray> {
        let len = dict.len();
        reservation.try_grow(len)?;
        let mut lane = Vec::with_capacity(len);
        if let Some(selects_empty) = literal.and_then(LiteralMatch::emptiness) {
            // A NULL entry fails both: `NULL = ''` and `NULL <> ''` are NULL.
            dict.visit_byte_lengths(ctx, reservation, |bytes| {
                lane.push(u8::from(bytes.is_some_and(|n| (n == 0) == selects_empty)));
            })?;
        } else if let Some(literal) = literal {
            dict.visit_entries(ctx, reservation, |_, entry| {
                lane.push(u8::from(literal.matches(entry)?));
                Ok(())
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
        #[cfg(test)]
        ROW_FILTER_CAST_ROWS.fetch_add(len, AtomicOrdering::Relaxed);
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
        {
            ROW_FILTER_EVALUATED_ROWS.fetch_add(len, AtomicOrdering::Relaxed);
            ROW_FILTER_ARROW_ROWS.fetch_add(len, AtomicOrdering::Relaxed);
        }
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
