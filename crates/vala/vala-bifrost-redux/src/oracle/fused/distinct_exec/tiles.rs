/// Reusable per-column `<= 1,024`-row tile scratch buffers for prepared
/// primitive columns and dictionary code tiles.
#[derive(Default)]
struct ColTileScratch {
    /// Scratch for `i8` primitive tiles.
    i8: Option<Box<PrimitiveTileScratch<i8>>>,
    /// Scratch for `i16` primitive tiles.
    i16: Option<Box<PrimitiveTileScratch<i16>>>,
    /// Scratch for `i32` primitive tiles (and `Date32`).
    i32: Option<Box<PrimitiveTileScratch<i32>>>,
    /// Scratch for `i64` primitive tiles (and `Date64` / `Timestamp`).
    i64: Option<Box<PrimitiveTileScratch<i64>>>,
    /// Scratch for `u8` primitive or dictionary code tiles.
    u8: Option<Box<PrimitiveTileScratch<u8>>>,
    /// Scratch for `u16` primitive or dictionary code tiles.
    u16: Option<Box<PrimitiveTileScratch<u16>>>,
    /// Scratch for `u32` primitive or dictionary code tiles.
    u32: Option<Box<PrimitiveTileScratch<u32>>>,
    /// Scratch for `u64` primitive tiles.
    u64: Option<Box<PrimitiveTileScratch<u64>>>,
    /// Tile-bounded (`<= FL_CHUNK_SIZE` rows) Arrow fallback array for
    /// unsupported encodings, explicitly charged against `scratch_res`.
    fallback_arrow: Option<ArrayRef>,
}

impl ColTileScratch {
    /// Returns heap bytes currently allocated by this column's scratch buffers
    /// (including any active tile-bounded Arrow fallback array).
    fn allocated_bytes(&self) -> usize {
        let mut bytes = 0usize;
        if self.i8.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<i8>>());
        }
        if self.i16.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<i16>>());
        }
        if self.i32.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<i32>>());
        }
        if self.i64.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<i64>>());
        }
        if self.u8.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u8>>());
        }
        if self.u16.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u16>>());
        }
        if self.u32.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u32>>());
        }
        if self.u64.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u64>>());
        }
        if let Some(ref arr) = self.fallback_arrow {
            bytes = bytes.saturating_add(arr.get_array_memory_size());
        }
        bytes
    }
}

/// Reusable lane storage for `<= 1,024`-row decoded [`TileColumn`] slices,
/// allocated once per worker outside the tile loop so every tile decodes
/// with zero per-tile `Vec<Option<TileColumn>>` heap allocation.
struct TileColsScratch {
    /// Empty backing allocation recycled across tile lifetimes via
    /// `std::vec::IntoIter` in-place collection.
    storage: Vec<Option<TileColumn<'static>>>,
    /// Number of tile iterations served (tests only).
    #[cfg(test)]
    reuses: usize,
    /// Number of times the backing heap pointer changed after initial sizing
    /// (tests only; must remain 0).
    #[cfg(test)]
    reallocs: usize,
    /// Test-only fault-injection hook that performs a small heap allocation
    /// during lane recycling to verify [`super::test_support::WorkerAllocScope`]
    /// catches recycling allocations.
    #[cfg(test)]
    inject_recycle_alloc: bool,
}

impl TileColsScratch {
    /// Allocates reusable tile-lane storage sized for `num_raw_cols` columns.
    #[must_use]
    fn with_capacity(num_raw_cols: usize) -> Self {
        Self {
            storage: Vec::with_capacity(num_raw_cols),
            #[cfg(test)]
            reuses: 0,
            #[cfg(test)]
            reallocs: 0,
            #[cfg(test)]
            inject_recycle_alloc: false,
        }
    }

    /// Enables test-only allocation injection during lane recycling.
    #[cfg(test)]
    #[must_use]
    const fn with_recycle_alloc_injection(mut self) -> Self {
        self.inject_recycle_alloc = true;
        self
    }

    /// Prepares the `num_raw_cols`-element lane vector in place from
    /// [`Self::storage`] without reallocating when capacity is sufficient.
    fn take_lanes<'a>(&mut self, num_raw_cols: usize) -> Vec<Option<TileColumn<'a>>> {
        #[cfg(test)]
        let (ptr_before, cap_before) = (self.storage.as_ptr(), self.storage.capacity());

        let empty = std::mem::take(&mut self.storage);
        debug_assert!(empty.is_empty());
        let mut lanes: Vec<Option<TileColumn<'a>>> = empty.into_iter().map(|_| None).collect();
        lanes.resize_with(num_raw_cols, || None);

        #[cfg(test)]
        {
            self.reuses = self.reuses.saturating_add(1);
            if cap_before >= num_raw_cols
                && (lanes.as_ptr().addr() != ptr_before.addr() || lanes.capacity() != cap_before)
            {
                self.reallocs = self.reallocs.saturating_add(1);
            }
        }

        lanes
    }

    /// Clears `lanes` and recycles its backing allocation into [`Self::storage`]
    /// without freeing or reallocating.
    fn recycle_lanes(&mut self, mut lanes: Vec<Option<TileColumn<'_>>>) {
        lanes.clear();
        self.storage = lanes.into_iter().map(|_| None).collect();
        #[cfg(test)]
        if self.inject_recycle_alloc {
            let _ = std::hint::black_box(Vec::<u8>::with_capacity(64));
        }
    }

    /// Borrows a zero-allocation `num_raw_cols`-element lane slice initialized
    /// to `None` for the duration of one tile, then clears and recycles the
    /// backing allocation in place without freeing it.
    ///
    /// Under `#[cfg(test)]`, both lane setup ([`Self::take_lanes`]) and lane
    /// recycling ([`Self::recycle_lanes`]) execute inside
    /// [`crate::oracle::fused::test_support::run_in_worker_setup_scope`] so
    /// setup/recycle allocations are caught without counting as kernel
    /// activation or consuming kernel-only allocation injections, while `f`
    /// owns any legitimate aggregator state growth outside the scope.
    fn with_lanes<'a, R>(
        &mut self,
        num_raw_cols: usize,
        f: impl FnOnce(&mut [Option<TileColumn<'a>>]) -> R,
    ) -> R {
        #[cfg(test)]
        let mut lanes: Vec<Option<TileColumn<'a>>> =
            crate::oracle::fused::test_support::run_in_worker_setup_scope(|| {
                self.take_lanes(num_raw_cols)
            });
        #[cfg(not(test))]
        let mut lanes: Vec<Option<TileColumn<'a>>> = self.take_lanes(num_raw_cols);

        let res = f(&mut lanes);

        #[cfg(test)]
        crate::oracle::fused::test_support::run_in_worker_setup_scope(|| self.recycle_lanes(lanes));
        #[cfg(not(test))]
        self.recycle_lanes(lanes);

        res
    }

    /// Returns the raw backing pointer of the recycled lane buffer (tests only).
    #[cfg(test)]
    fn as_ptr(&self) -> *const Option<TileColumn<'static>> {
        self.storage.as_ptr()
    }

    /// Returns the retained capacity of the recycled lane buffer (tests only).
    #[cfg(test)]
    fn capacity(&self) -> usize {
        self.storage.capacity()
    }

    /// Returns the number of tile iterations served (tests only).
    #[cfg(test)]
    const fn reuses(&self) -> usize {
        self.reuses
    }

    /// Returns the number of unexpected backing reallocations observed (tests only).
    #[cfg(test)]
    const fn reallocs(&self) -> usize {
        self.reallocs
    }
}

/// Prepared column representation over one peeled Vortex `StructArray` span.
///
/// Consumes Journey 2 [`PreparedPrimitive`] tiles for supported integer/temporal
/// columns and Journey 3 [`RetainedFlatDict`] + [`PreparedPrimitive`] codes for
/// dictionary-encoded string/binary columns, falling back to Arrow only for
/// unsupported encodings.
enum PreparedDistinctCol {
    /// Prepared `i8` primitive column.
    I8(PreparedPrimitive<i8>),
    /// Prepared `i16` primitive column.
    I16(PreparedPrimitive<i16>),
    /// Prepared `i32` primitive column (`Int32`, `Date32`).
    I32(PreparedPrimitive<i32>),
    /// Prepared `i64` primitive column (`Int64`, `Date64`, `Timestamp`).
    I64(PreparedPrimitive<i64>),
    /// Prepared `u8` primitive column.
    U8(PreparedPrimitive<u8>),
    /// Prepared `u16` primitive column.
    U16(PreparedPrimitive<u16>),
    /// Prepared `u32` primitive column.
    U32(PreparedPrimitive<u32>),
    /// Prepared `u64` primitive column.
    U64(PreparedPrimitive<u64>),
    /// Dictionary-encoded string/binary column with retained [`RetainedFlatDict`]
    /// and prepared `u32` codes.
    DictFlatU32 {
        /// Retained flat dictionary owner.
        dict: RetainedFlatDict,
        /// Prepared `u32` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u32>,
    },
    /// Dictionary-encoded string/binary column with retained [`RetainedFlatDict`]
    /// and prepared `u16` codes.
    DictFlatU16 {
        /// Retained flat dictionary owner.
        dict: RetainedFlatDict,
        /// Prepared `u16` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u16>,
    },
    /// Dictionary-encoded string/binary column with retained [`RetainedFlatDict`]
    /// and prepared `u8` codes.
    DictFlatU8 {
        /// Retained flat dictionary owner.
        dict: RetainedFlatDict,
        /// Prepared `u8` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u8>,
    },
    /// Dictionary-encoded string/binary column backed by a shared
    /// [`CachedDecodedVarBinView`] and prepared `u32` codes.
    DictVarBinViewU32 {
        /// Shared decoded `VarBinView` dictionary owner.
        dict: Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: Mask,
        /// Prepared `u32` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u32>,
    },
    /// Dictionary-encoded string/binary column backed by a shared
    /// [`CachedDecodedVarBinView`] and prepared `u16` codes.
    DictVarBinViewU16 {
        /// Shared decoded `VarBinView` dictionary owner.
        dict: Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: Mask,
        /// Prepared `u16` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u16>,
    },
    /// Dictionary-encoded string/binary column backed by a shared
    /// [`CachedDecodedVarBinView`] and prepared `u8` codes.
    DictVarBinViewU8 {
        /// Shared decoded `VarBinView` dictionary owner.
        dict: Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: Mask,
        /// Prepared `u8` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u8>,
    },
    /// Dictionary-encoded string/binary column backed by a retained
    /// [`CachedFrontCodedFingerprintsEntry`] and prepared `u32` codes.
    DictFrontCodedU32 {
        /// Front-coded dictionary fingerprint entry resolved lazily on demand.
        dict: Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>,
        /// Prepared `u32` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u32>,
    },
    /// Dictionary-encoded string/binary column backed by a retained
    /// [`CachedFrontCodedFingerprintsEntry`] and prepared `u16` codes.
    DictFrontCodedU16 {
        /// Front-coded dictionary fingerprint entry resolved lazily on demand.
        dict: Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>,
        /// Prepared `u16` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u16>,
    },
    /// Dictionary-encoded string/binary column backed by a retained
    /// [`CachedFrontCodedFingerprintsEntry`] and prepared `u8` codes.
    DictFrontCodedU8 {
        /// Front-coded dictionary fingerprint entry resolved lazily on demand.
        dict: Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>,
        /// Prepared `u8` codes with ancestor validity conjoined.
        codes: PreparedPrimitive<u8>,
    },
    /// Generic Arrow fallback for unsupported encodings or floating-point
    /// columns, tiled into `<= FL_CHUNK_SIZE`-row Arrow slices so fallback
    /// conversion never materializes a whole span outside scratch accounting.
    ArrowFallback {
        /// Underlying Vortex array covering `base_offset..base_offset + span_len`.
        array: VortexArrayRef,
        /// Starting row offset inside `array`.
        base_offset: usize,
        /// Target Arrow field for `execute_arrow`.
        target_field: arrow::datatypes::Field,
    },
}

impl PreparedDistinctCol {
    /// Estimates an upper bound on Arrow fallback buffer bytes for one
    /// `<= FL_CHUNK_SIZE` tile so callers can pre-admit fallback memory BEFORE
    /// invoking `execute_arrow`, returning `0` for prepared primitive/dict
    /// columns.
    fn estimate_fallback_tile_bytes(&self, tile_len: usize) -> usize {
        let Self::ArrowFallback {
            array,
            target_field,
            ..
        } = self
        else {
            return 0;
        };
        estimate_vortex_decoded_array_bytes(array, target_field.data_type(), tile_len)
    }

    /// Pre-materializes the reusable [`PrimitiveTileScratch`] slot in `scratch`
    /// for prepared columns once per span (already pre-admitted against
    /// `scratch_res`) so the per-tile [`Self::decode_tile`] hot loop performs
    /// zero heap allocations.
    fn ensure_scratch(&self, scratch: &mut ColTileScratch) {
        match self {
            Self::I8(_) => {
                let _ = scratch.i8.get_or_insert_with(Box::default);
            }
            Self::I16(_) => {
                let _ = scratch.i16.get_or_insert_with(Box::default);
            }
            Self::I32(_) => {
                let _ = scratch.i32.get_or_insert_with(Box::default);
            }
            Self::I64(_) => {
                let _ = scratch.i64.get_or_insert_with(Box::default);
            }
            Self::U8(_)
            | Self::DictFlatU8 { .. }
            | Self::DictVarBinViewU8 { .. }
            | Self::DictFrontCodedU8 { .. } => {
                let _ = scratch.u8.get_or_insert_with(Box::default);
            }
            Self::U16(_)
            | Self::DictFlatU16 { .. }
            | Self::DictVarBinViewU16 { .. }
            | Self::DictFrontCodedU16 { .. } => {
                let _ = scratch.u16.get_or_insert_with(Box::default);
            }
            Self::U32(_)
            | Self::DictFlatU32 { .. }
            | Self::DictVarBinViewU32 { .. }
            | Self::DictFrontCodedU32 { .. } => {
                let _ = scratch.u32.get_or_insert_with(Box::default);
            }
            Self::U64(_) => {
                let _ = scratch.u64.get_or_insert_with(Box::default);
            }
            Self::ArrowFallback { .. } => {}
        }
    }

    /// Decodes `tile_start..tile_start + tile_len` into a borrowed
    /// [`TileColumn`] using `scratch`.
    ///
    /// For [`Self::ArrowFallback`], the caller has already materialized the
    /// enclosing `<= 65_536`-row fallback chunk into `scratch.fallback_arrow`
    /// (pre-admitted against `scratch_res`), so `decode_tile` borrows a
    /// zero-copy offset slice at `tile_start - fallback_chunk_start` without
    /// re-decoding Pco/FSST pages per 1,024-row tile.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex tile decoding fails.
    fn decode_tile<'a>(
        &'a self,
        tile_start: usize,
        tile_len: usize,
        fallback_chunk_start: usize,
        scratch: &'a mut ColTileScratch,
        ancestor_mask: Option<&'a Mask>,
    ) -> DataFusionResult<TileColumn<'a>> {
        let range = tile_start..tile_start + tile_len;
        match self {
            Self::I8(_)
            | Self::I16(_)
            | Self::I32(_)
            | Self::I64(_)
            | Self::U8(_)
            | Self::U16(_)
            | Self::U32(_)
            | Self::U64(_) => self.decode_primitive_tile(range, scratch),
            Self::DictFlatU32 { .. }
            | Self::DictFlatU16 { .. }
            | Self::DictFlatU8 { .. }
            | Self::DictFrontCodedU32 { .. }
            | Self::DictFrontCodedU16 { .. }
            | Self::DictFrontCodedU8 { .. } => {
                self.decode_flat_or_front_coded_dict_tile(range, scratch)
            }
            Self::DictVarBinViewU32 { .. }
            | Self::DictVarBinViewU16 { .. }
            | Self::DictVarBinViewU8 { .. } => self.decode_varbin_dict_tile(range, scratch),
            Self::ArrowFallback { .. } => {
                let arr_ref: &'a ArrayRef = scratch.fallback_arrow.as_ref().ok_or_else(|| {
                    DataFusionError::Internal(
                        "ArrowFallback chunk not materialized before decode_tile".to_owned(),
                    )
                })?;
                Ok(TileColumn::Arrow {
                    array: arr_ref.as_ref(),
                    offset: tile_start - fallback_chunk_start,
                    mask_offset: tile_start,
                    ancestor_mask,
                })
            }
        }
    }

    /// Decodes a primitive [`PreparedDistinctCol`] tile over `range` into `scratch`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex tile decoding fails or `self` is
    /// not a primitive prepared column.
    fn decode_primitive_tile<'a>(
        &'a self,
        range: std::ops::Range<usize>,
        scratch: &'a mut ColTileScratch,
    ) -> DataFusionResult<TileColumn<'a>> {
        let map_err = |e: vortex::error::VortexError| DataFusionError::External(Box::new(e));
        match self {
            Self::I8(p) => {
                let buf = scratch.i8.get_or_insert_with(Box::default);
                Ok(TileColumn::I8(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::I16(p) => {
                let buf = scratch.i16.get_or_insert_with(Box::default);
                Ok(TileColumn::I16(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::I32(p) => {
                let buf = scratch.i32.get_or_insert_with(Box::default);
                Ok(TileColumn::I32(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::I64(p) => {
                let buf = scratch.i64.get_or_insert_with(Box::default);
                Ok(TileColumn::I64(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::U8(p) => {
                let buf = scratch.u8.get_or_insert_with(Box::default);
                Ok(TileColumn::U8(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::U16(p) => {
                let buf = scratch.u16.get_or_insert_with(Box::default);
                Ok(TileColumn::U16(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::U32(p) => {
                let buf = scratch.u32.get_or_insert_with(Box::default);
                Ok(TileColumn::U32(p.decode_tile(range, buf).map_err(map_err)?))
            }
            Self::U64(p) => {
                let buf = scratch.u64.get_or_insert_with(Box::default);
                Ok(TileColumn::U64(p.decode_tile(range, buf).map_err(map_err)?))
            }
            _ => Err(DataFusionError::Internal(
                "decode_primitive_tile called on non-primitive PreparedDistinctCol".to_owned(),
            )),
        }
    }

    /// Decodes a flat or front-coded dictionary [`PreparedDistinctCol`] tile over
    /// `range` into `scratch`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex tile decoding fails or `self` is
    /// not a flat/front-coded dictionary column.
    fn decode_flat_or_front_coded_dict_tile<'a>(
        &'a self,
        range: std::ops::Range<usize>,
        scratch: &'a mut ColTileScratch,
    ) -> DataFusionResult<TileColumn<'a>> {
        let map_err = |e: vortex::error::VortexError| DataFusionError::External(Box::new(e));
        match self {
            Self::DictFlatU32 { dict, codes } => {
                let buf = scratch.u32.get_or_insert_with(Box::default);
                Ok(TileColumn::DictFlatU32 {
                    dict,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::DictFlatU16 { dict, codes } => {
                let buf = scratch.u16.get_or_insert_with(Box::default);
                Ok(TileColumn::DictFlatU16 {
                    dict,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::DictFlatU8 { dict, codes } => {
                let buf = scratch.u8.get_or_insert_with(Box::default);
                Ok(TileColumn::DictFlatU8 {
                    dict,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::DictFrontCodedU32 { dict, codes } => {
                let buf = scratch.u32.get_or_insert_with(Box::default);
                Ok(TileColumn::DictFrontCodedU32 {
                    dict,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::DictFrontCodedU16 { dict, codes } => {
                let buf = scratch.u16.get_or_insert_with(Box::default);
                Ok(TileColumn::DictFrontCodedU16 {
                    dict,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::DictFrontCodedU8 { dict, codes } => {
                let buf = scratch.u8.get_or_insert_with(Box::default);
                Ok(TileColumn::DictFrontCodedU8 {
                    dict,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            _ => Err(DataFusionError::Internal(
                "decode_flat_or_front_coded_dict_tile called on unexpected PreparedDistinctCol"
                    .to_owned(),
            )),
        }
    }

    /// Decodes a `VarBinView`-backed dictionary [`PreparedDistinctCol`] tile over
    /// `range` into `scratch`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex tile decoding fails or `self` is
    /// not a `VarBinView` dictionary column.
    fn decode_varbin_dict_tile<'a>(
        &'a self,
        range: std::ops::Range<usize>,
        scratch: &'a mut ColTileScratch,
    ) -> DataFusionResult<TileColumn<'a>> {
        let map_err = |e: vortex::error::VortexError| DataFusionError::External(Box::new(e));
        match self {
            Self::DictVarBinViewU32 {
                dict,
                validity,
                codes,
            } => {
                let buf = scratch.u32.get_or_insert_with(Box::default);
                Ok(TileColumn::DictVarBinViewU32 {
                    dict,
                    validity,
                    entry_hashes: None,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::DictVarBinViewU16 {
                dict,
                validity,
                codes,
            } => {
                let buf = scratch.u16.get_or_insert_with(Box::default);
                Ok(TileColumn::DictVarBinViewU16 {
                    dict,
                    validity,
                    entry_hashes: None,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::DictVarBinViewU8 {
                dict,
                validity,
                codes,
            } => {
                let buf = scratch.u8.get_or_insert_with(Box::default);
                Ok(TileColumn::DictVarBinViewU8 {
                    dict,
                    validity,
                    entry_hashes: None,
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            _ => Err(DataFusionError::Internal(
                "decode_varbin_dict_tile called on non-VarBinView PreparedDistinctCol".to_owned(),
            )),
        }
    }

    /// Materializes `chunk_start..chunk_start + chunk_len` once into
    /// `scratch.fallback_arrow` when `self` is [`Self::ArrowFallback`],
    /// avoiding 64x per-tile Pco/FSST re-decompression.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex slicing or Arrow conversion fails.
    fn materialize_fallback_chunk(
        &self,
        chunk_start: usize,
        chunk_len: usize,
        scratch: &mut ColTileScratch,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        let Self::ArrowFallback {
            array,
            base_offset,
            target_field,
        } = self
        else {
            return Ok(());
        };
        let map_err = |e: vortex::error::VortexError| DataFusionError::External(Box::new(e));
        let abs_start = base_offset + chunk_start;
        let abs_end = abs_start + chunk_len;
        let slice_arr = if abs_start == 0 && abs_end == array.len() {
            array.clone()
        } else {
            array.slice(abs_start..abs_end).map_err(map_err)?
        };
        #[cfg(test)]
        EXECUTE_ARROW_ENTRIES.with(|c| c.set(c.get().saturating_add(1)));
        let arrow_arr = slice_arr
            .execute_arrow(Some(target_field), ctx)
            .map_err(map_err)?;
        scratch.fallback_arrow = Some(arrow_arr);
        Ok(())
    }
}

/// Collects the deduplicated, sorted list of raw scan column indices referenced
/// by `spec`.
fn collect_needed_columns(spec: &FusedDistinctSpec) -> Vec<usize> {
    let mut cols = Vec::new();
    for &(g_idx, _) in &spec.group_cols {
        cols.push(g_idx);
    }
    for d in &spec.distincts {
        cols.push(d.col_idx);
    }
    for r in &spec.riders {
        if let Some(c) = r.col_idx {
            cols.push(c);
        }
    }
    cols.sort_unstable();
    cols.dedup();
    cols
}

/// Estimates reusable tile scratch reservation bytes for `needed_cols` so
/// memory is reserved before scanning begins.
fn estimate_tile_scratch_bytes(needed_cols: &[usize], raw_schema: &SchemaRef) -> usize {
    let mut bytes = 0usize;
    for &col_idx in needed_cols {
        let dt = raw_schema.field(col_idx).data_type();
        let col_bytes = match dt {
            DataType::Int8 => size_of::<PrimitiveTileScratch<i8>>(),
            DataType::Int16 => size_of::<PrimitiveTileScratch<i16>>(),
            DataType::Int32 | DataType::Date32 => size_of::<PrimitiveTileScratch<i32>>(),
            DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => {
                size_of::<PrimitiveTileScratch<i64>>()
            }
            DataType::UInt8 => size_of::<PrimitiveTileScratch<u8>>(),
            DataType::UInt16 => size_of::<PrimitiveTileScratch<u16>>(),
            DataType::UInt32
            | DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::Dictionary(_, _) => size_of::<PrimitiveTileScratch<u32>>(),
            DataType::UInt64 => size_of::<PrimitiveTileScratch<u64>>(),
            _ => 0,
        };
        bytes = bytes.saturating_add(col_bytes);
    }
    bytes.max(MIN_SCRATCH_RESERVATION_BYTES)
}

/// Peels any outer [`Slice`] wrappers from `array`, returning a reference to
/// the underlying encoded array.
fn peel_slices(mut array: &VortexArrayRef) -> &VortexArrayRef {
    while let Some(sliced) = array.as_opt::<Slice>() {
        array = sliced.child();
    }
    array
}

/// Estimates auxiliary heap bytes materialized when preparing a [`BitPacked`]
/// array (per-block bit-width metadata, transient decoded block offsets and
/// widened `Buffer<u64>` held simultaneously during preparation, plus
/// host-materialized patch indices and values when patches are present).
fn estimate_bitpacked_aux_bytes<T: FastLanesChunkUnpack>(
    bp: &vortex::array::ArrayView<'_, BitPacked>,
) -> usize {
    let num_chunks = bp.len().div_ceil(FL_CHUNK_SIZE);
    let mut bytes = num_chunks
        .saturating_add(1)
        .saturating_mul(2 * size_of::<u64>())
        .saturating_add(num_chunks);
    if let Some(patches) = bp.patches() {
        let idx_width = match patches.indices().dtype() {
            DType::Primitive(ptype, _) => ptype.byte_width(),
            _ => size_of::<u64>(),
        };
        let patch_indices_bytes = patches.indices().len().saturating_mul(idx_width);
        let patch_values_bytes = patches.values().len().saturating_mul(size_of::<T>());
        bytes = bytes
            .saturating_add(patch_indices_bytes)
            .saturating_add(patch_values_bytes);
    }
    bytes
}

/// Estimates the auxiliary heap bytes materialized by
/// [`PreparedPrimitive::try_new`] for `array` and `ancestor` (descriptor
/// struct, validity bitmasks including conjunction peak, per-block
/// bit-width/offset metadata, materialized patch children, blocked FoR
/// references, and RLE run values/offsets/indices) so they are pre-admitted
/// against [`FusedReservation`] BEFORE preparation allocates them.
fn prepared_aux_bytes<T: FastLanesChunkUnpack>(
    array: &VortexArrayRef,
    ancestor: &Validity,
) -> usize {
    let len = array.len();
    let mask_bytes = len.div_ceil(8);
    let ancestor_mixed = !matches!(ancestor, Validity::NonNullable | Validity::AllValid);
    let array_nullable = array.dtype().is_nullable();
    let mut bytes = size_of::<PreparedPrimitive<T>>();
    if ancestor_mixed {
        bytes = bytes.saturating_add(mask_bytes);
    }
    if array_nullable {
        bytes = bytes.saturating_add(mask_bytes);
    }
    if ancestor_mixed && array_nullable {
        bytes = bytes.saturating_add(mask_bytes);
    }

    let inner = peel_slices(array);
    if let Some(bp) = inner.as_opt::<BitPacked>() {
        bytes = bytes.saturating_add(estimate_bitpacked_aux_bytes::<T>(&bp));
    } else if let Some(for_arr) = inner.as_opt::<FoR>() {
        if let FoRReferences::Blocked(refs_arr) = for_arr.references() {
            bytes = bytes.saturating_add(refs_arr.len().saturating_mul(size_of::<T>()));
        }
        let encoded = peel_slices(for_arr.encoded());
        if let Some(bp) = encoded.as_opt::<BitPacked>() {
            bytes = bytes.saturating_add(estimate_bitpacked_aux_bytes::<T>(&bp));
        }
    } else if let Some(rle) = inner.as_opt::<RLE>() {
        let values_bytes = rle.values().len().saturating_mul(size_of::<T>());
        let raw_offset_width = match rle.values_idx_offsets().dtype() {
            DType::Primitive(ptype, _) => ptype.byte_width(),
            _ => size_of::<u64>(),
        };
        let offsets_bytes = rle
            .values_idx_offsets()
            .len()
            .saturating_mul(size_of::<u64>().saturating_add(raw_offset_width));
        let indices_raw = peel_slices(rle.indices());
        let indices_bytes = if let Some(bp) = indices_raw.as_opt::<BitPacked>()
            && bp.offset() == 0
            && bp.patches().is_none()
            && bp.packed().is_on_host()
            && matches!(bp.dtype().as_ptype(), PType::U8 | PType::U16)
        {
            let idx_chunks = bp.len().div_ceil(FL_CHUNK_SIZE);
            idx_chunks
                .saturating_add(1)
                .saturating_mul(2 * size_of::<u64>())
                .saturating_add(idx_chunks)
        } else {
            let idx_width = match indices_raw.dtype() {
                DType::Primitive(ptype, _) => ptype.byte_width(),
                _ => size_of::<u16>(),
            };
            indices_raw.len().saturating_mul(idx_width)
        };
        let indices_validity_bytes = if indices_raw.dtype().is_nullable() {
            indices_raw.len().div_ceil(8)
        } else {
            0
        };
        bytes = bytes
            .saturating_add(values_bytes)
            .saturating_add(offsets_bytes)
            .saturating_add(indices_bytes)
            .saturating_add(indices_validity_bytes);
    }
    bytes
}

#[cfg(test)]
thread_local! {
    /// Thread-local counter incremented right before [`PreparedPrimitive::try_new`]
    /// (after pre-admission succeeds in [`try_prepare_primitive_admitted`]) so
    /// boundary-OOM tests prove refusal strictly precedes preparation allocation.
    static PREPARED_ENTRIES: Cell<usize> = const { Cell::new(0) };
}

/// Resets the test-only [`PreparedPrimitive::try_new`] entry counter on the
/// current thread.
#[cfg(test)]
fn reset_prepared_entries() {
    PREPARED_ENTRIES.with(|c| c.set(0));
}

/// Returns the test-only [`PreparedPrimitive::try_new`] entry count on the
/// current thread.
#[cfg(test)]
fn prepared_entries() -> usize {
    PREPARED_ENTRIES.with(Cell::get)
}

/// Pre-admits [`prepared_aux_bytes`] against `scratch_res` via
/// [`reserve_high_water`] BEFORE calling [`PreparedPrimitive::try_new`], and
/// accumulates retained auxiliary bytes into `prepared_aux_total` when
/// preparation succeeds.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if admitting the auxiliary
/// preparation buffers exceeds the query memory pool, or
/// [`DataFusionError::External`] if Vortex preparation fails.
fn try_prepare_primitive_admitted<T: FastLanesChunkUnpack>(
    span: &VortexArrayRef,
    ancestor: &Validity,
    live_base_bytes: usize,
    prepared_aux_total: &mut usize,
    scratch_res: &mut FusedReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<PreparedPrimitive<T>>> {
    let aux = prepared_aux_bytes::<T>(span, ancestor);
    let needed = live_base_bytes
        .saturating_add(*prepared_aux_total)
        .saturating_add(aux)
        .max(MIN_SCRATCH_RESERVATION_BYTES);
    reserve_high_water(scratch_res, needed)?;
    #[cfg(test)]
    PREPARED_ENTRIES.with(|c| c.set(c.get().saturating_add(1)));
    let prepared =
        PreparedPrimitive::<T>::try_new(span.clone(), std::slice::from_ref(ancestor), ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
    if prepared.is_some() {
        *prepared_aux_total = prepared_aux_total.saturating_add(aux);
    }
    Ok(prepared)
}

/// Resolved dictionary value backing for [`prepare_column_span_with_cancel`].
enum ResolvedDictBacking {
    /// Retained flat dictionary (`RetainedFlatDict`).
    Flat(RetainedFlatDict),
    /// Shared cached or uncached decoded `VarBinViewArray` dictionary + validity.
    VarBinView {
        /// Shared decoded `VarBinView` dictionary owner.
        dict: Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: Mask,
    },
    /// Retained front-coded fingerprint dictionary resolved lazily on demand.
    FrontCoded(Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>),
}

/// Mutable scratch-accounting bundle for [`resolve_dict_values_backing`].
struct DictBackingBudget<'a> {
    /// Already-reserved base scratch bytes.
    live_base_bytes: usize,
    /// Running auxiliary prepared-column bytes across the current span.
    prepared_aux_total: &'a mut usize,
    /// Shared query scratch reservation.
    scratch_res: &'a mut FusedReservation,
}

/// Resolves a Vortex `Dict` array's string/binary `values` table into a
/// [`RetainedFlatDict`], a lazy [`CachedFrontCodedFingerprintsEntry`], or a
/// shared [`CachedDecodedVarBinView`] once per span, pre-admitting any uncached
/// decode bytes against `budget.scratch_res`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on memory pool OOM,
/// [`DataFusionError::Execution`] on cancellation, or
/// [`DataFusionError::External`] on Vortex decode failure.
fn resolve_dict_values_backing(
    values: &VortexArrayRef,
    target_field: &arrow::datatypes::Field,
    budget: &mut DictBackingBudget<'_>,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
    allow_front_coded: bool,
) -> DataFusionResult<Option<ResolvedDictBacking>> {
    let live_base_bytes = budget.live_base_bytes;
    let prepared_aux_total = &mut *budget.prepared_aux_total;
    let scratch_res = &mut *budget.scratch_res;
    if let Some(retained) = extract_retained_flat_dict(values)
        && !retained.has_nulls()
    {
        return Ok(Some(ResolvedDictBacking::Flat(retained)));
    }
    if allow_front_coded
        && let Some(fp_entry) =
            crate::oracle::vortex_scan::try_resolve_front_coded_fingerprints(values, ctx)?
    {
        return Ok(Some(ResolvedDictBacking::FrontCoded(fp_entry)));
    }
    if !matches!(values.dtype(), DType::Utf8(_) | DType::Binary(_)) {
        return Ok(None);
    }
    let values_len = values.len();
    if let Some(onpair_cache) =
        crate::oracle::vortex_scan::session_decoded_onpair_cache(ctx.session())
    {
        let est = estimate_vortex_decoded_array_bytes(values, target_field.data_type(), values_len);
        let needed = live_base_bytes
            .saturating_add(*prepared_aux_total)
            .saturating_add(est)
            .max(MIN_SCRATCH_RESERVATION_BYTES);
        reserve_high_water(scratch_res, needed)?;
        let cached =
            onpair_cache.get_or_decode_varbinview_with_context(values, ctx, None, cancel)?;
        if let Some(retained) = cached.retained_flat_dict()
            && !retained.has_nulls()
        {
            return Ok(Some(ResolvedDictBacking::Flat(retained.clone())));
        }
        let validity = cached.validity_mask(ctx)?;
        if !cached.is_cache_charged() {
            let actual = cached.retained_bytes().max(est);
            *prepared_aux_total = prepared_aux_total.saturating_add(actual);
            let post_needed = live_base_bytes
                .saturating_add(*prepared_aux_total)
                .max(MIN_SCRATCH_RESERVATION_BYTES);
            reserve_high_water(scratch_res, post_needed)?;
        }
        return Ok(Some(ResolvedDictBacking::VarBinView {
            dict: cached,
            validity,
        }));
    }
    let est = estimate_vortex_decoded_array_bytes(values, target_field.data_type(), values_len);
    let needed = live_base_bytes
        .saturating_add(*prepared_aux_total)
        .saturating_add(est)
        .max(MIN_SCRATCH_RESERVATION_BYTES);
    reserve_high_water(scratch_res, needed)?;
    let vbv = values
        .clone()
        .execute::<VarBinViewArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), ctx))
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let cached = Arc::new(CachedDecodedVarBinView::new_uncached(vbv));
    let actual = cached.retained_bytes().max(est);
    *prepared_aux_total = prepared_aux_total.saturating_add(actual);
    let post_needed = live_base_bytes
        .saturating_add(*prepared_aux_total)
        .max(MIN_SCRATCH_RESERVATION_BYTES);
    reserve_high_water(scratch_res, post_needed)?;
    Ok(Some(ResolvedDictBacking::VarBinView {
        dict: cached,
        validity,
    }))
}

/// Prepares `codes_span` as a [`PreparedPrimitive<T>`], materializing
/// unsupported code encodings (such as `Filter`, `Chunked`, `Pco`, or `Sparse`)
/// into a compact canonical `PrimitiveArray` (1–4 bytes/row) instead of falling
/// back to full string expansion.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on memory pool OOM or
/// [`DataFusionError::External`] if Vortex execution fails.
fn prepare_dict_codes_admitted<T: FastLanesChunkUnpack>(
    codes_span: &VortexArrayRef,
    ancestor: &Validity,
    live_base_bytes: usize,
    prepared_aux_total: &mut usize,
    scratch_res: &mut FusedReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<PreparedPrimitive<T>>> {
    if let Some(codes) = try_prepare_primitive_admitted::<T>(
        codes_span,
        ancestor,
        live_base_bytes,
        prepared_aux_total,
        scratch_res,
        ctx,
    )? {
        return Ok(Some(codes));
    }
    // Walk any outer `Filter` / `Slice` / `Shared` wrappers to capture the
    // transient peak row count before `execute::<PrimitiveArray>` allocates
    // an unfiltered intermediate buffer, then reconcile back down to the
    // retained filtered output size after execution completes.
    let mut peak_rows = codes_span.len();
    let mut cur = unwrap_shared(codes_span.clone());
    loop {
        if let Some(filtered) = cur.as_opt::<Filter>() {
            let child = unwrap_shared(filtered.child().clone());
            peak_rows = peak_rows.max(child.len());
            cur = child;
            continue;
        }
        if let Some(sliced) = cur.as_opt::<Slice>() {
            let child = unwrap_shared(sliced.child().clone());
            peak_rows = peak_rows.max(child.len());
            cur = child;
            continue;
        }
        break;
    }
    let peak_bytes = peak_rows
        .saturating_mul(size_of::<T>())
        .saturating_add(peak_rows.div_ceil(8));
    let prim_bytes = codes_span
        .len()
        .saturating_mul(size_of::<T>())
        .saturating_add(codes_span.len().div_ceil(8));
    // When filtering/slicing a larger child, both the decoded unfiltered child
    // (`peak_bytes`) and the filtered output (`prim_bytes`) are live
    // simultaneously during execution.
    let transient_peak_bytes = if peak_rows > codes_span.len() {
        peak_bytes.saturating_add(prim_bytes)
    } else {
        prim_bytes
    };
    let prior_reserved = scratch_res.reserved();
    let peak_needed = live_base_bytes
        .saturating_add(*prepared_aux_total)
        .saturating_add(transient_peak_bytes)
        .max(MIN_SCRATCH_RESERVATION_BYTES);
    reserve_high_water(scratch_res, peak_needed)?;
    let materialized = codes_span
        .clone()
        .execute::<PrimitiveArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .into_array();
    *prepared_aux_total = prepared_aux_total.saturating_add(prim_bytes);
    let settled_needed = prior_reserved.max(
        live_base_bytes
            .saturating_add(*prepared_aux_total)
            .max(MIN_SCRATCH_RESERVATION_BYTES),
    );
    if scratch_res.reserved() > settled_needed {
        scratch_res.sync_exact(settled_needed)?;
    }
    try_prepare_primitive_admitted::<T>(
        &materialized,
        ancestor,
        live_base_bytes,
        prepared_aux_total,
        scratch_res,
        ctx,
    )
}
