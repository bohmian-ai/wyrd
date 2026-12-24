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
    verdicts: crate::vortex_scan::dict_eval::SharedDictEvalRegistry,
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

/// Process-wide test counter of dictionary entries whose UTF-8 validity was
/// checked because the source lacked validated UTF-8 provenance. Same
/// exact-delta contract as [`ROW_FILTER_EVALUATED_ROWS`].
#[cfg(test)]
static ROW_FILTER_UTF8_VALIDATED_ROWS: AtomicUsize = AtomicUsize::new(0);

/// Process-wide test counter of contiguous, ascending, UTF-8-validated
/// `VarBin` dictionaries evaluated by whole-buffer substring search. Same
/// exact-delta contract as [`ROW_FILTER_EVALUATED_ROWS`].
#[cfg(test)]
static ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS: AtomicUsize = AtomicUsize::new(0);

/// Process-wide test counter of whole-buffer search invocations performed by
/// [`LiteralMatch::judge_varbin_contains_contiguous`]. Same exact-delta
/// contract as [`ROW_FILTER_EVALUATED_ROWS`].
#[cfg(test)]
static ROW_FILTER_CONTIGUOUS_SCAN_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Process-wide test counter of adaptive rare-pair byte-histogram recounts
/// triggered by [`vortex::functions::like::substr::AdaptiveNeedleScan`]. Same
/// exact-delta contract as [`ROW_FILTER_EVALUATED_ROWS`].
#[cfg(test)]
static ROW_FILTER_RARE_PAIR_RECOUNTS: AtomicUsize = AtomicUsize::new(0);

/// Process-wide test counter of adaptive rare-pair recounts that switched to a
/// different byte pair. Same exact-delta contract as
/// [`ROW_FILTER_EVALUATED_ROWS`].
#[cfg(test)]
static ROW_FILTER_RARE_PAIR_PAIR_SWITCHES: AtomicUsize = AtomicUsize::new(0);

/// Process-wide test counter of candidate needle comparisons rejected by
/// [`vortex::functions::like::substr::AdaptiveNeedleScan`]. Same exact-delta
/// contract as [`ROW_FILTER_EVALUATED_ROWS`].
#[cfg(test)]
static ROW_FILTER_RARE_PAIR_REJECTED: AtomicUsize = AtomicUsize::new(0);

/// Returns the exact byte size of a packed bitset covering `ncodes` entries.
fn packed_verdict_bytes(ncodes: usize) -> usize {
    ncodes.div_ceil(64).saturating_mul(size_of::<u64>())
}

/// Sets verdict bit `idx` inside packed little-endian `u64` `words`.
///
/// # Panics
///
/// Panics if `idx / 64 >= words.len()`.
fn set_verdict_bit(words: &mut [u64], idx: usize) {
    words[idx / 64] |= 1_u64 << (idx % 64);
}

/// Applies optional negation (clearing tail bits past `ncodes`) and masks NULL
/// entries out of packed `words`.
fn finish_packed_verdicts(words: &mut [u64], ncodes: usize, negated: bool, mask: &Mask) {
    if negated {
        for (w, slot) in words.iter_mut().enumerate() {
            let rem = ncodes.saturating_sub(w * 64);
            let keep = if rem < 64 { (1_u64 << rem) - 1 } else { u64::MAX };
            *slot = (!*slot) & keep;
        }
    }
    if !mask.all_true() {
        for (w, slot) in words.iter_mut().enumerate() {
            let start = w * 64;
            let end = (start + 64).min(ncodes);
            let mut valid_bits = 0_u64;
            for i in start..end {
                valid_bits |= u64::from(mask.value(i)) << (i - start);
            }
            *slot &= valid_bits;
        }
    }
}

/// Whether dictionary entry bytes carry positive UTF-8 validation provenance
/// from the repository's validated retained flat-dictionary constructor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Utf8Provenance {
    /// Unsliced `DType::Utf8` `VarBin` backed by `FlatDictBytesOwner` whose
    /// `build_varbin_array_from_retained` constructor validated every non-NULL
    /// entry and monotonic ascending `u32` offsets before publishing it.
    Validated,
    /// Bytes without positive retained flat-dictionary UTF-8 certification;
    /// every non-NULL entry must be validated before matching.
    Untrusted,
}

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

    /// Returns [`Utf8Provenance::Validated`] only for an unsliced
    /// `DType::Utf8` `VarBin` carrying positive `FlatDictBytesOwner`
    /// provenance from `build_varbin_array_from_retained` with `!is_binary`.
    /// All other `VarBin`, `VarBinView`, rebuilt, binary, and raw inputs
    /// return [`Utf8Provenance::Untrusted`].
    fn retained_utf8_provenance(values: &VortexArrayRef) -> Utf8Provenance {
        if values.as_opt::<vortex::array::arrays::VarBin>().is_some()
            && matches!(values.dtype(), vortex::dtype::DType::Utf8(_))
            && crate::storage::file_cache::extract_retained_flat_dict_any(values)
                .is_some_and(|retained| !retained.flat().is_binary)
        {
            Utf8Provenance::Validated
        } else {
            Utf8Provenance::Untrusted
        }
    }

    /// Validates that `bytes` is well-formed UTF-8, matching the error format
    /// produced when converting an entry to an Arrow string.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `bytes` is not valid UTF-8.
    fn validate_utf8_entry(bytes: &[u8]) -> DataFusionResult<()> {
        #[cfg(test)]
        ROW_FILTER_UTF8_VALIDATED_ROWS.fetch_add(1, AtomicOrdering::Relaxed);
        if simdutf8::basic::from_utf8(bytes).is_err() {
            let msg = std::str::from_utf8(bytes)
                .err()
                .map_or_else(|| "invalid utf-8".to_owned(), |e| e.to_string());
            return Err(DataFusionError::Execution(format!("dictionary entry: {msg}")));
        }
        Ok(())
    }

    /// Returns the verdict for one untrusted entry (`None` is NULL and never
    /// matches), validating UTF-8 before matching.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if a non-NULL entry is not
    /// UTF-8, as converting it to an Arrow string would.
    fn matches(&self, entry: Option<&[u8]>) -> DataFusionResult<bool> {
        self.matches_with_provenance(entry, Utf8Provenance::Untrusted)
    }

    /// Returns the verdict for one entry (`None` is NULL and never matches),
    /// validating UTF-8 only when `provenance` is
    /// [`Utf8Provenance::Untrusted`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `provenance` is
    /// [`Utf8Provenance::Untrusted`] and a non-NULL entry is not valid UTF-8.
    fn matches_with_provenance(
        &self,
        entry: Option<&[u8]>,
        provenance: Utf8Provenance,
    ) -> DataFusionResult<bool> {
        #[cfg(test)]
        ROW_FILTER_EVALUATED_ROWS.fetch_add(1, AtomicOrdering::Relaxed);
        let Some(bytes) = entry else {
            return Ok(false);
        };
        if provenance == Utf8Provenance::Untrusted {
            Self::validate_utf8_entry(bytes)?;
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

    /// Returns the packed verdict bitset of the `mask.len()` entries, charging
    /// `reservation` for `mask.len().div_ceil(64) * 8` bytes before it
    /// allocates and reading a valid entry's bytes through `entry` (a NULL
    /// entry never matches and is not read). UTF-8 validation runs only when
    /// `provenance` is [`Utf8Provenance::Untrusted`].
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if the charge, `entry`, or
    /// [`Self::matches_with_provenance`] fails.
    fn verdict_lane<'b>(
        &self,
        mask: &Mask,
        reservation: &MemoryReservation,
        provenance: Utf8Provenance,
        entry: impl Fn(usize) -> DataFusionResult<&'b [u8]>,
    ) -> DataFusionResult<Vec<u64>> {
        let len = mask.len();
        reservation.try_grow(packed_verdict_bytes(len))?;
        let mut words = vec![0_u64; len.div_ceil(64)];
        let all_valid = mask.all_true();
        for i in 0..len {
            let bytes = if all_valid || mask.value(i) { Some(entry(i)?) } else { None };
            if self.matches_with_provenance(bytes, provenance)? {
                set_verdict_bit(&mut words, i);
            }
        }
        Ok(words)
    }

    /// Finds the next match offset in `hay[from..]` using the shared
    /// [`vortex::functions::like::substr::AdaptiveNeedleScan`] matcher.
    fn next_contiguous_hit(
        scan: &mut vortex::functions::like::substr::AdaptiveNeedleScan<'_>,
        hay: &[u8],
        from: usize,
    ) -> Option<usize> {
        #[cfg(test)]
        {
            use vortex::functions::like::substr::ScanEvent;

            scan.next_hit_observed(hay, from, |event| match event {
                ScanEvent::Step { rejected } => {
                    ROW_FILTER_CONTIGUOUS_SCAN_CALLS.fetch_add(1, AtomicOrdering::Relaxed);
                    ROW_FILTER_RARE_PAIR_REJECTED.fetch_add(
                        usize::try_from(rejected).unwrap_or(usize::MAX),
                        AtomicOrdering::Relaxed,
                    );
                }
                ScanEvent::Recount { switched } => {
                    ROW_FILTER_RARE_PAIR_RECOUNTS.fetch_add(1, AtomicOrdering::Relaxed);
                    if switched {
                        ROW_FILTER_RARE_PAIR_PAIR_SWITCHES.fetch_add(1, AtomicOrdering::Relaxed);
                    }
                }
            })
        }
        #[cfg(not(test))]
        scan.next_hit(hay, from)
    }

    /// Resolves the last entry index `c >= lo` whose start offset is `<= pos`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if an offset is out of bounds.
    fn entry_at_offset<P: num_traits::ToPrimitive>(
        offsets: &[P],
        bytes_len: usize,
        lo: usize,
        len: usize,
        pos: usize,
    ) -> DataFusionResult<usize> {
        let offset_at = |idx: usize| {
            offsets
                .get(idx)
                .and_then(num_traits::ToPrimitive::to_usize)
                .filter(|&o| o <= bytes_len)
                .ok_or_else(|| {
                    DataFusionError::Execution(format!("dictionary entry {idx}: offsets out of bounds"))
                })
        };
        if offset_at(lo + 1)? > pos {
            return Ok(lo);
        }
        let (mut l, mut hi) = (lo + 2, len);
        while l < hi {
            let mid = l + (hi - l) / 2;
            if offset_at(mid)? <= pos {
                l = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(l - 1)
    }

    /// Scans a contiguous, ascending, positively UTF-8-certified `VarBin`
    /// dictionary byte buffer once for a nonempty case-sensitive
    /// `LIKE '%needle%'` or `NOT LIKE '%needle%'` predicate using adaptive
    /// rare-pair search and writes results into a packed `u64` bitset.
    ///
    /// Each candidate match in `bytes[first..last]` is mapped to its owning
    /// dictionary entry via monotonic ascending binary search over `offsets`.
    /// Hits that cross an entry boundary or land in a NULL entry are rejected
    /// and scanning resumes at `pos + 1`; accepted hits set their bit and
    /// resume at `entry_end`. For negated predicates, bits are inverted only
    /// within `0..len`; NULLs and unused tail bits are always cleared.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if `reservation` refuses the packed
    /// bitset, `offsets.len()` does not match `mask.len() + 1`, or any offset
    /// cannot convert to `usize`, is non-ascending, or exceeds `bytes.len()`.
    fn judge_varbin_contains_contiguous<P: num_traits::ToPrimitive>(
        &self,
        needle: &[u8],
        offsets: &[P],
        bytes: &[u8],
        mask: &Mask,
        reservation: &MemoryReservation,
    ) -> DataFusionResult<Vec<u64>> {
        let len = mask.len();
        #[cfg(test)]
        {
            ROW_FILTER_EVALUATED_ROWS.fetch_add(len, AtomicOrdering::Relaxed);
            ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS.fetch_add(1, AtomicOrdering::Relaxed);
        }
        reservation.try_grow(packed_verdict_bytes(len))?;
        let mut words = vec![0_u64; len.div_ceil(64)];
        if len == 0 || mask.all_false() {
            return Ok(words);
        }
        if offsets.len() != len.saturating_add(1) {
            return Err(DataFusionError::Execution(format!(
                "dictionary offsets length {} does not match {len} entries",
                offsets.len()
            )));
        }
        let offset_at = |idx: usize| -> DataFusionResult<usize> {
            offsets
                .get(idx)
                .and_then(num_traits::ToPrimitive::to_usize)
                .filter(|&o| o <= bytes.len())
                .ok_or_else(|| {
                    DataFusionError::Execution(format!(
                        "dictionary entry {idx}: offsets out of bounds"
                    ))
                })
        };
        let (first, last) = (offset_at(0)?, offset_at(len)?);
        if first > last {
            return Err(DataFusionError::Execution("dictionary offsets are not ascending".to_owned()));
        }

        let all_valid = mask.all_true();
        let needle_len = needle.len();
        let haystack = &bytes[..last];
        let mut scan = vortex::functions::like::substr::AdaptiveNeedleScan::new(needle, first);
        let (mut from, mut lo) = (first, 0_usize);

        while from.saturating_add(needle_len) <= last {
            let Some(pos) = Self::next_contiguous_hit(&mut scan, haystack, from) else {
                break;
            };
            let c = Self::entry_at_offset(offsets, bytes.len(), lo, len, pos)?;
            let (entry_start, entry_end) = (offset_at(c)?, offset_at(c + 1)?);
            if entry_start > entry_end {
                return Err(DataFusionError::Execution(format!(
                    "dictionary entry {c}: offsets out of bounds"
                )));
            }
            if pos >= entry_start
                && pos.saturating_add(needle_len) <= entry_end
                && (all_valid || mask.value(c))
            {
                set_verdict_bit(&mut words, c);
                from = entry_end;
                lo = c + 1;
            } else {
                from = pos + 1;
                lo = c;
            }
        }
        finish_packed_verdicts(&mut words, len, self.negated, mask);
        Ok(words)
    }

    /// Evaluates an emptiness predicate (`= ''` or `<> ''`) directly over an
    /// `OnPair` dictionary's `uncompressed_lengths` child without decompressing
    /// any dictionary payload bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if memory admission, validity decoding, or
    /// executing `uncompressed_lengths` fails.
    fn judge_onpair_emptiness(
        onpair: vortex::array::ArrayView<'_, vortex_onpair::OnPair>,
        selects_empty: bool,
        ctx: &mut ExecutionCtx,
        reservation: &mut MemoryReservation,
    ) -> DataFusionResult<Vec<u64>> {
        use num_traits::ToPrimitive as _;
        use vortex::array::arrays::PrimitiveArray;
        use vortex_onpair::OnPairArraySlotsExt as _;

        let external = |e| DataFusionError::External(Box::new(e));
        let len = onpair.len();
        let lengths_child = onpair.uncompressed_lengths();
        let lengths_bytes = if lengths_child.is::<vortex::array::arrays::Primitive>() {
            0
        } else {
            len.saturating_mul(lengths_child.dtype().as_ptype().byte_width())
        };
        let mask_bytes = len.div_ceil(8);
        let packed_bytes = packed_verdict_bytes(len);
        reservation.try_grow(
            lengths_bytes
                .saturating_add(mask_bytes)
                .saturating_add(packed_bytes),
        )?;
        let lengths = lengths_child
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(external)?;
        let mask = onpair
            .array()
            .validity()
            .map_err(external)?
            .execute_mask(len, ctx)
            .map_err(external)?;
        let all_valid = mask.all_true();
        let mut words = vec![0_u64; len.div_ceil(64)];
        vortex::array::match_each_integer_ptype!(lengths.ptype(), |P| {
            for (i, &n) in lengths.as_slice::<P>().iter().enumerate() {
                let byte_len = n.to_u64().ok_or_else(|| {
                    DataFusionError::Execution(format!(
                        "OnPair dictionary entry {i}: negative uncompressed length"
                    ))
                })?;
                if (all_valid || mask.value(i)) && ((byte_len == 0) == selects_empty) {
                    set_verdict_bit(&mut words, i);
                }
            }
        });
        #[cfg(test)]
        ROW_FILTER_EVALUATED_ROWS.fetch_add(len, AtomicOrdering::Relaxed);
        Ok(words)
    }

    /// Evaluates emptiness (`= ''` / `<> ''`) directly from `offsets` of a
    /// positively UTF-8-validated `VarBin` dictionary without touching the
    /// string byte buffer.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if verdict bitset
    /// reservation fails, or [`DataFusionError::Execution`] on out-of-bounds
    /// offsets.
    fn judge_varbin_emptiness<P: num_traits::ToPrimitive>(
        offsets: &[P],
        bytes_len: usize,
        mask: &Mask,
        selects_empty: bool,
        reservation: &MemoryReservation,
    ) -> DataFusionResult<Vec<u64>> {
        let len = mask.len();
        reservation.try_grow(packed_verdict_bytes(len))?;
        let mut words = vec![0_u64; len.div_ceil(64)];
        let all_valid = mask.all_true();
        for i in 0..len {
            if !all_valid && !mask.value(i) {
                continue;
            }
            let start = offsets.get(i).and_then(num_traits::ToPrimitive::to_usize);
            let end = offsets
                .get(i + 1)
                .and_then(num_traits::ToPrimitive::to_usize);
            let Some((s, e)) = start.zip(end).filter(|&(s, e)| s <= e && e <= bytes_len) else {
                return Err(DataFusionError::Execution(format!(
                    "dictionary entry {i}: offsets out of bounds"
                )));
            };
            if (s == e) == selects_empty {
                set_verdict_bit(&mut words, i);
            }
        }
        #[cfg(test)]
        ROW_FILTER_EVALUATED_ROWS.fetch_add(len, AtomicOrdering::Relaxed);
        Ok(words)
    }

    /// Judges every entry of `values` from its native string bytes into a
    /// packed `u64` bitset, never converting to Arrow or casting. Only an
    /// unsliced `DType::Utf8` `VarBin` carrying positive `FlatDictBytesOwner`
    /// provenance from `build_varbin_array_from_retained` (`!is_binary`) skips
    /// per-entry UTF-8 re-validation and, for nonempty case-sensitive
    /// `LIKE '%needle%'` / `NOT LIKE '%needle%'`, scans its contiguous buffer
    /// once via [`Self::judge_varbin_contains_contiguous`]. Emptiness checks
    /// (`= ''` / `<> ''`) over `OnPair` dictionaries inspect
    /// `uncompressed_lengths` directly without decompressing dictionary text.
    /// All other `VarBin`, `VarBinView`, rebuilt (`OnPair`), and binary
    /// dictionaries validate every non-NULL entry. On return `reservation`
    /// holds exactly the packed bitset's bytes (`len.div_ceil(64) * 8`).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if a charge, decoding, reading the
    /// validity or offsets, or an entry fails.
    fn judge_values(
        &self,
        values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
        reservation: &mut MemoryReservation,
        work: Option<&mut TopKWork>,
    ) -> DataFusionResult<(vortex::array::arrays::PrimitiveArray, usize)> {
        use crate::storage::dictionary::onpair::varbinview_bytes_at;
        use num_traits::ToPrimitive;
        use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
        use vortex::array::arrays::{Primitive, PrimitiveArray, VarBin, VarBinView};
        use vortex::array::stats::{Stat, StatsProviderExt as _};
        let external = |e| DataFusionError::External(Box::new(e));
        let len = values.len();
        let (words, is_direct) = if let Some(selects_empty) = self.emptiness()
            && let Some(onpair) = values.as_opt::<vortex_onpair::OnPair>()
        {
            (
                Self::judge_onpair_emptiness(onpair, selects_empty, ctx, reservation)?,
                true,
            )
        } else if let Some(vb) = values.as_opt::<VarBin>() {
            let offsets_array = vb.offsets();
            let provenance = Self::retained_utf8_provenance(values);
            let offsets_sorted = offsets_array
                .statistics()
                .get_as::<bool>(Stat::IsSorted)
                .as_exact()
                == Some(true);
            let decoded_offsets = (!offsets_array.is::<Primitive>())
                .then(|| len.saturating_add(1).saturating_mul(8));
            reservation.try_grow(len.div_ceil(8).saturating_add(decoded_offsets.unwrap_or(0)))?;
            let offsets = offsets_array
                .clone()
                .execute::<PrimitiveArray>(ctx)
                .map_err(external)?;
            let mask = vb
                .validity()
                .map_err(external)?
                .execute_mask(len, ctx)
                .map_err(external)?;
            let bytes = vb.bytes().as_slice();
            let is_contains = matches!(self.shape, LiteralShape::Contains) && !self.needle.is_empty();
            let words = vortex::array::match_each_integer_ptype!(offsets.ptype(), |P| {
                let offsets = offsets.as_slice::<P>();
                if provenance == Utf8Provenance::Validated && let Some(sel) = self.emptiness() {
                    Self::judge_varbin_emptiness(offsets, bytes.len(), &mask, sel, reservation)?
                } else if provenance == Utf8Provenance::Validated && offsets_sorted && is_contains {
                    self.judge_varbin_contains_contiguous(self.needle.as_bytes(), offsets, bytes, &mask, reservation)?
                } else {
                    self.verdict_lane(&mask, reservation, provenance, |i| {
                        let start = offsets.get(i).and_then(ToPrimitive::to_usize);
                        let end = offsets.get(i + 1).and_then(ToPrimitive::to_usize);
                        start.zip(end).and_then(|(s, e)| bytes.get(s..e)).ok_or_else(|| {
                            DataFusionError::Execution(format!("dictionary entry {i}: offsets out of bounds"))
                        })
                    })?
                }
            });
            (words, true)
        } else {
            let (view, is_direct) = match values.as_opt::<VarBinView>() {
                Some(view) => {
                    reservation.try_grow(len.div_ceil(8))?;
                    (view.into_owned(), true)
                }
                None => (Self::rebuild_view(values, ctx, reservation)?, false),
            };
            let mask = view
                .validity()
                .map_err(external)?
                .execute_mask(len, ctx)
                .map_err(external)?;
            let words = self.verdict_lane(&mask, reservation, Utf8Provenance::Untrusted, |i| {
                Ok(varbinview_bytes_at(&view, i))
            })?;
            (words, is_direct)
        };
        if let Some(w) = work {
            if is_direct {
                w.direct_entries = w
                    .direct_entries
                    .saturating_add(u64::try_from(len).unwrap_or(u64::MAX));
            } else {
                w.record_rebuilt(values, len);
            }
        }
        reservation.try_resize(packed_verdict_bytes(len))?;
        Ok((
            vortex::array::arrays::PrimitiveArray::new(Buffer::from(words), Validity::NonNullable),
            len,
        ))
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
            crate::vortex_scan::vector::arrow::vortex_array_decode_payload_bound(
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

/// Packed per-entry verdict bitset (`u64` words, little-endian bit `code & 63`
/// of word `code >> 6`; tail bits at or above `ncodes` are always `0`) of one
/// dictionary, plus the charge keeping an uncached lane accounted until the
/// segment's rows consume it.
struct VerdictLane {
    /// Packed `u64` verdict words (`ncodes.div_ceil(64)` words).
    words: vortex::array::arrays::PrimitiveArray,
    /// Number of dictionary entries represented by this bitset.
    ncodes: usize,
    /// Charge for an uncached lane; `None` when the registry holds it.
    _charge: Option<MemoryReservation>,
}

/// Borrowed packed verdict bitset (`u64` words, little-endian bit `code & 63`
/// of word `code >> 6`) hoisted outside per-code loops so lookups never call
/// `PrimitiveArray::as_slice::<u64>()` per row.
#[derive(Clone, Copy)]
struct VerdictBits<'a> {
    /// Packed `u64` verdict words (`ncodes.div_ceil(64)` words).
    words: &'a [u64],
    /// Number of dictionary entries represented by this bitset.
    ncodes: usize,
}

impl VerdictBits<'_> {
    /// Returns `true` when dictionary entry `code` is selected.
    ///
    /// # Panics
    ///
    /// Panics if `code >= self.ncodes` in debug builds or past `self.words`.
    #[inline]
    fn is_selected(self, code: usize) -> bool {
        debug_assert!(code < self.ncodes);
        ((self.words[code >> 6] >> (code & 63)) & 1) != 0
    }
}

impl VerdictLane {
    /// Borrows the packed `u64` verdict words once for direct bit testing in
    /// per-code loops.
    fn bits(&self) -> VerdictBits<'_> {
        VerdictBits {
            words: self.words.as_slice::<u64>(),
            ncodes: self.ncodes,
        }
    }

    /// Returns the packed `u64` verdict words.
    #[cfg(test)]
    fn words(&self) -> &[u64] {
        self.words.as_slice::<u64>()
    }

    /// Returns the exact verdict backing size in bytes (`ncodes.div_ceil(64) * 8`).
    #[cfg(test)]
    fn byte_len(&self) -> usize {
        self.words.len().saturating_mul(size_of::<u64>())
    }

    /// Returns `true` when dictionary entry `code` is selected.
    ///
    /// # Panics
    ///
    /// Panics if `code >= self.ncodes` in debug builds or past `self.words()`.
    #[cfg(test)]
    fn is_selected(&self, code: usize) -> bool {
        self.bits().is_selected(code)
    }

    /// Builds an uncharged packed verdict lane from explicit booleans for unit tests.
    #[cfg(test)]
    fn from_bools(bits: impl IntoIterator<Item = bool>) -> Self {
        let mut words = Vec::<u64>::new();
        let mut ncodes = 0_usize;
        for hit in bits {
            if ncodes.is_multiple_of(64) {
                words.push(0);
            }
            if hit {
                set_verdict_bit(&mut words, ncodes);
            }
            ncodes += 1;
        }
        Self {
            words: vortex::array::arrays::PrimitiveArray::new(
                Buffer::from(words),
                Validity::NonNullable,
            ),
            ncodes,
            _charge: None,
        }
    }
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
        use crate::vortex_scan::dict_eval::CachedEvalResult;
        let VortexColumn::Dict { values, .. } = &seg.columns[self.seg_col] else {
            return Ok(None);
        };
        let mut built = None;
        let charged = self
            .verdicts
            .get_or_eval_async(values, Self::VERDICT_SLOT, cancel, |reservation| {
                let (lane, ncodes) = self.judge_dictionary(values, &mut *ctx, reservation, work.as_deref_mut())?;
                // The packed bitset keeps its own charge in case the registry refuses
                // the cached copy; it is released once the registry holds it.
                let packed_bytes = packed_verdict_bytes(ncodes);
                let own = reservation.split(packed_bytes.min(reservation.size()));
                built = Some((lane.clone(), own));
                Ok(Some(CachedEvalResult::Values {
                    values: lane.into_array(),
                    compacted: None,
                }))
            })
            .await?;
        let (words, charge) = match (charged, built) {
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
                let (lane, _) = self.judge_dictionary(values, ctx, &mut own, work)?;
                (lane, Some(own))
            }
        };
        Ok(Some(VerdictLane {
            words,
            ncodes: values.len(),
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
            let col = &seg.columns[self.seg_col];
            let bitmap = seg.len.div_ceil(8);
            let scratch = self.verdicts.new_eval_scratch_reservation();
            scratch.try_grow(seg.len.saturating_mul(16).saturating_add(bitmap))?;
            scratch.try_grow(crate::vortex_scan::vector::arrow::vortex_col_decode_payload_bound(col, &scratch, ctx)?)?;
            let raw = crate::vortex_scan::vector::arrow::vortex_col_to_arrow_raw(col, ctx)?;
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
        let lane = lane.ok_or_else(|| {
            DataFusionError::Internal("dictionary row filter without verdict lane".to_owned())
        })?;
        let bits = lane.bits();
        let all_valid = matches!(codes_validity, Mask::AllTrue(_));
        let mut count = 0_usize;
        let mut out_of_range = None;
        crate::vortex_scan::vector::visit_dict_codes(
            codes,
            *offset,
            seg.len,
            ctx,
            |r, code| {
                // NULL rows stay rejected: `expr` is never `TRUE` for NULL.
                if !all_valid && !codes_validity.value(offset + r) {
                    return;
                }
                if code >= bits.ncodes {
                    out_of_range = Some(code);
                    return;
                }
                let hit = bits.is_selected(code);
                selected[r] = hit;
                count += usize::from(hit);
            },
        )?;
        match out_of_range {
            Some(code) => Err(DataFusionError::Execution(format!(
                "dictionary code {code} out of range for {}-entry dictionary",
                lane.ncodes
            ))),
            None => Ok(count),
        }
    }

    /// Evaluates the predicate over every entry of `values`, returning the
    /// packed `u64` verdict bitset and entry count. On return `reservation`
    /// holds exactly the packed bitset's bytes.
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
    ) -> DataFusionResult<(vortex::array::arrays::PrimitiveArray, usize)> {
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
        let packed_bytes = packed_verdict_bytes(len);
        reservation.try_grow(len.saturating_mul(16).saturating_add(len.div_ceil(8)))?;
        let entry_bytes =
            crate::vortex_scan::vector::arrow::vortex_array_decode_payload_bound(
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
                .saturating_add(packed_bytes),
        )?;
        let verdict = self.evaluate(decoded)?;
        if let Some(w) = work {
            w.record_rebuilt(values, len);
        }
        let mut words = vec![0_u64; len.div_ceil(64)];
        for i in 0..verdict.len() {
            if verdict.is_valid(i) && verdict.value(i) {
                set_verdict_bit(&mut words, i);
            }
        }
        drop(verdict);
        reservation.try_resize(packed_bytes)?;
        Ok((
            vortex::array::arrays::PrimitiveArray::new(Buffer::from(words), Validity::NonNullable),
            len,
        ))
    }

    /// Judges deferred front-coded `dict` without expanding it whole, storing
    /// verdicts in a packed `u64` bitset. On return `reservation` holds
    /// exactly the packed bitset's bytes.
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
    ) -> DataFusionResult<(vortex::array::arrays::PrimitiveArray, usize)> {
        let len = dict.len();
        reservation.try_grow(packed_verdict_bytes(len))?;
        let mut words = vec![0_u64; len.div_ceil(64)];
        if let Some(selects_empty) = literal.and_then(LiteralMatch::emptiness) {
            let mut idx = 0_usize;
            dict.visit_byte_lengths(ctx, reservation, |bytes| {
                if bytes.is_some_and(|n| (n == 0) == selects_empty) {
                    set_verdict_bit(&mut words, idx);
                }
                idx += 1;
            })?;
        } else if let Some(literal) = literal {
            dict.visit_entries(ctx, reservation, |idx, entry| {
                if literal.matches(entry)? {
                    set_verdict_bit(&mut words, idx);
                }
                Ok(())
            })?;
        } else {
            let chunk_charge = reservation.new_empty();
            let mut chunk = DeferredChunk::default();
            let mut base = 0_usize;
            dict.visit_entries(ctx, reservation, |_, entry| {
                chunk.push(entry, Self::DEFERRED_CHUNK, &chunk_charge)?;
                if chunk.views.len() == Self::DEFERRED_CHUNK {
                    let count = chunk.views.len();
                    self.judge_chunk(chunk.finish()?, &chunk_charge, base, &mut words)?;
                    base += count;
                }
                Ok(())
            })?;
            if !chunk.views.is_empty() {
                self.judge_chunk(chunk.finish()?, &chunk_charge, base, &mut words)?;
            }
        }
        Ok((
            vortex::array::arrays::PrimitiveArray::new(
                vortex::buffer::Buffer::from(words),
                vortex::array::validity::Validity::NonNullable,
            ),
            len,
        ))
    }

    /// Evaluates the entries of `binary` (charged to `charge`), sets their
    /// verdict bits starting at `base` in `words`, and releases the chunk's
    /// charge.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if an entry is not valid for the
    /// predicate's input type, or casting, evaluation, or a charge fails.
    fn judge_chunk(
        &self,
        binary: arrow::array::BinaryViewArray,
        charge: &MemoryReservation,
        base: usize,
        words: &mut [u64],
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
        for i in 0..rows {
            if verdict.is_valid(i) && verdict.value(i) {
                set_verdict_bit(words, base + i);
            }
        }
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

/// Evaluates a single-column Top-K [`Phase1RowFilter`] predicate over a
/// dictionary's `values` array using the production [`Phase1RowFilter::judge_dictionary`]
/// path (including [`crate::vortex_scan::DeferredFrontCoded`] detection) and
/// returns one boolean verdict per dictionary code.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if predicate evaluation or memory reservation
/// fails.
#[cfg(test)]
pub(crate) fn evaluate_dict_values_with_top_k_filter_for_test(
    expr: Arc<dyn PhysicalExpr>,
    schema: SchemaRef,
    values: &VortexArrayRef,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Vec<bool>> {
    use datafusion::execution::memory_pool::{MemoryConsumer, UnboundedMemoryPool};

    let pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
        Arc::new(UnboundedMemoryPool::default());
    let verdicts = crate::vortex_scan::dict_eval::SharedDictEvalRegistry::new(&pool);
    let filter = Phase1RowFilter {
        expr,
        schema,
        seg_col: 0,
        verdicts,
    };
    let mut res = MemoryConsumer::new("top_k_dict_filter_test").register(&pool);
    let (packed, len) = filter.judge_dictionary(values, ctx, &mut res, None)?;
    let words = packed.as_slice::<u64>();
    Ok((0..len)
        .map(|i| ((words[i >> 6] >> (i & 63)) & 1) != 0)
        .collect())
}

/// Regression tests for [`LiteralMatch::next_contiguous_hit`] delegating to
/// the shared [`vortex::functions::like::substr::AdaptiveNeedleScan`] matcher.
#[cfg(test)]
mod row_filter_tests {
    use super::{
        LiteralMatch, LiteralShape, ROW_FILTER_RARE_PAIR_PAIR_SWITCHES,
        ROW_FILTER_RARE_PAIR_RECOUNTS, ROW_FILTER_RARE_PAIR_REJECTED,
    };
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer, MemoryPool};
    use std::sync::Arc;
    use std::sync::atomic::Ordering as AtomicOrdering;
    use vortex::functions::like::substr::AdaptiveNeedleScan;
    use vortex::mask::Mask;

    /// Regression test covering short tails (`< 16` bytes), 16-byte SIMD block
    /// boundary-crossing matches, and dictionary entry boundary-crossing
    /// rejection in [`LiteralMatch::next_contiguous_hit`] and
    /// [`LiteralMatch::judge_varbin_contains_contiguous`].
    #[test]
    fn next_contiguous_hit_handles_short_tails_and_boundary_matches() {
        for needle in [b"g".as_slice(), b"aa".as_slice(), b"google".as_slice()] {
            for len in 0..=36 {
                let absent = vec![b'.'; len];
                let mut scan = AdaptiveNeedleScan::new(needle, 0);
                assert_eq!(
                    LiteralMatch::next_contiguous_hit(&mut scan, &absent, 0),
                    None,
                    "absent needle={needle:?} len={len}"
                );
                if len >= needle.len() {
                    for hit_pos in 0..=len - needle.len() {
                        let mut hay = vec![b'.'; len];
                        hay[hit_pos..hit_pos + needle.len()].copy_from_slice(needle);
                        let mut scan = AdaptiveNeedleScan::new(needle, 0);
                        assert_eq!(
                            LiteralMatch::next_contiguous_hit(&mut scan, &hay, 0),
                            Some(hit_pos),
                            "needle={needle:?} len={len} hit_pos={hit_pos}"
                        );
                    }
                }
            }
        }

        // Dictionary entry boundary-crossing decoy followed by a real hit
        // inside the same 16-byte SIMD window.
        let entries: [&[u8]; 5] = [b"xxgoo", b"gle_google", b"goo", b"gle", b"end"];
        let mut bytes = Vec::new();
        let mut offsets = vec![0_u32];
        for e in entries {
            bytes.extend_from_slice(e);
            offsets.push(u32::try_from(bytes.len()).expect("test offsets fit u32"));
        }
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
        let res = MemoryConsumer::new("row_filter_boundary_test").register(&pool);
        let matcher = LiteralMatch::new(LiteralShape::Contains, "google", false);
        let words = matcher
            .judge_varbin_contains_contiguous(
                b"google",
                &offsets,
                &bytes,
                &Mask::new_true(entries.len()),
                &res,
            )
            .expect("contiguous scan succeeds");
        assert_eq!(words, vec![0b00010_u64], "only entry 1 matches; cross-entry decoys rejected");
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }

    /// Regression test on [`LiteralMatch::next_contiguous_hit`] covering false
    /// rare-pair candidate rejections across SIMD blocks (including a false
    /// candidate and a true hit in the same 16-lane block) and adaptive
    /// rare-pair histogram recounting on a skewed payload.
    #[test]
    fn next_contiguous_hit_handles_rejected_candidates_and_recount() {
        let needle = b"zxaeb";
        // Block 0 (0..16): 2 false candidates ("zx___" at 0 and 5).
        // Block 1 (16..32): 1 false candidate at 16, true hit at 21.
        // Total length 36 keeps remaining small enough that recount does not fire.
        let hay = b"zx___zx_________zx___zxaeb__________";
        let true_pos = 21;
        let rej_before = ROW_FILTER_RARE_PAIR_REJECTED.load(AtomicOrdering::Relaxed);
        let rc_before = ROW_FILTER_RARE_PAIR_RECOUNTS.load(AtomicOrdering::Relaxed);
        let mut scan = AdaptiveNeedleScan::new(needle, 0);
        assert_eq!(LiteralMatch::next_contiguous_hit(&mut scan, hay, 0), Some(true_pos));
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        assert_eq!(
            ROW_FILTER_RARE_PAIR_REJECTED.load(AtomicOrdering::Relaxed) - rej_before,
            3,
            "all 3 false rare-pair candidates must be counted"
        );
        assert_eq!(ROW_FILTER_RARE_PAIR_RECOUNTS.load(AtomicOrdering::Relaxed), rc_before);

        let mut skewed = Vec::with_capacity(64 * 1024);
        for _ in 0..8_000 {
            skewed.extend_from_slice(b"zx___");
        }
        let skewed_hit = skewed.len();
        skewed.extend_from_slice(b"zxaeb---tail");
        let rc0 = ROW_FILTER_RARE_PAIR_RECOUNTS.load(AtomicOrdering::Relaxed);
        let sw0 = ROW_FILTER_RARE_PAIR_PAIR_SWITCHES.load(AtomicOrdering::Relaxed);
        let mut scan = AdaptiveNeedleScan::new(needle, 0);
        assert_eq!(LiteralMatch::next_contiguous_hit(&mut scan, &skewed, 0), Some(skewed_hit));
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            assert!(ROW_FILTER_RARE_PAIR_RECOUNTS.load(AtomicOrdering::Relaxed) > rc0);
            assert!(ROW_FILTER_RARE_PAIR_PAIR_SWITCHES.load(AtomicOrdering::Relaxed) > sw0);
        }
        assert_eq!(LiteralMatch::next_contiguous_hit(&mut scan, &skewed, skewed_hit + 1), None);
    }
}
