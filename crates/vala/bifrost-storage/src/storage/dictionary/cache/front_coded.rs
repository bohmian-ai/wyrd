/// Zero-copy or contiguous-decoded reader over front-coded dictionary entries
/// backed directly by a Vortex `VarBinView`, `VarBin`, or direct `OnPair`
/// contiguous byte/offset decode without staging a canonical `VarBinViewArray`.
pub enum FrontCodedEncodedSource {
    /// Direct host-buffer view over a `VarBinViewArray`.
    VarBinView {
        /// Owned `VarBinViewArray` handle keeping host buffers alive.
        vbv: vortex::array::arrays::VarBinViewArray,
    },
    /// Direct host-buffer view over a `VarBinArray` (`offsets + bytes`) with
    /// zero `VarBinViewArray` staging copy.
    VarBin {
        /// Owned `VarBinArray` handle keeping offsets and bytes alive.
        vb: vortex::array::arrays::VarBinArray,
        /// Primitive offsets array (`u32`, `u64`, `i32`, or `i64`).
        offsets: vortex::array::arrays::PrimitiveArray,
        /// Contiguous encoded bytes buffer.
        bytes: ByteBuffer,
    },
    /// Direct contiguous decode of a compressed `OnPair` values array into
    /// `(bytes, u32 offsets)` with zero intermediate `BinaryView` table.
    ContiguousDecoded {
        /// Contiguous decompressed front-coded entry bytes.
        bytes: ByteBuffer,
        /// Monotonic `u32` byte offsets (`len + 1` entries).
        offsets: Vec<u32>,
        /// Whether the underlying array dtype is binary rather than UTF-8.
        is_binary: bool,
        /// Entry validity carried from the source array.
        validity: vortex::array::validity::Validity,
    },
}

/// Borrowed per-pass cursor hoisted out of the `0..n` front-coded scan loop so
/// `as_host()` and `PType` dispatch execute once per dictionary instead of once
/// per entry.
pub enum FrontCodedSliceCursor<'a> {
    /// Borrowed `BinaryView` slice plus host data-buffer slices.
    VarBinView {
        /// One view per dictionary entry.
        views: &'a [vortex::array::arrays::varbinview::BinaryView],
        /// Host data buffers the out-of-line views index.
        buffers: Vec<&'a [u8]>,
    },
    /// Borrowed `u32` offsets over a contiguous byte slice.
    OffsetsU32 {
        /// `n + 1` entry boundaries into `bytes`.
        offsets: &'a [u32],
        /// Concatenated entry bytes.
        bytes: &'a [u8],
    },
    /// Borrowed `u64` offsets over a contiguous byte slice.
    OffsetsU64 {
        /// `n + 1` entry boundaries into `bytes`.
        offsets: &'a [u64],
        /// Concatenated entry bytes.
        bytes: &'a [u8],
    },
    /// Borrowed `i32` offsets over a contiguous byte slice.
    OffsetsI32 {
        /// `n + 1` entry boundaries into `bytes`.
        offsets: &'a [i32],
        /// Concatenated entry bytes.
        bytes: &'a [u8],
    },
    /// Borrowed `i64` offsets over a contiguous byte slice.
    OffsetsI64 {
        /// `n + 1` entry boundaries into `bytes`.
        offsets: &'a [i64],
        /// Concatenated entry bytes.
        bytes: &'a [u8],
    },
}

impl<'a> FrontCodedSliceCursor<'a> {
    /// Returns the raw front-coded byte slice for entry `idx`.
    #[inline]
    pub fn encoded_slice(&self, idx: usize) -> Option<&'a [u8]> {
        match self {
            Self::VarBinView { views, buffers } => {
                let view = views.get(idx)?;
                if view.is_inlined() {
                    Some(view.as_inlined().value())
                } else {
                    let vref = view.as_view();
                    buffers
                        .get(vref.buffer_index as usize)?
                        .get(vref.as_range())
                }
            }
            Self::OffsetsU32 { offsets, bytes } => {
                let start = usize::try_from(*offsets.get(idx)?).ok()?;
                let end = usize::try_from(*offsets.get(idx + 1)?).ok()?;
                bytes.get(start..end)
            }
            Self::OffsetsU64 { offsets, bytes } => {
                let start = usize::try_from(*offsets.get(idx)?).ok()?;
                let end = usize::try_from(*offsets.get(idx + 1)?).ok()?;
                bytes.get(start..end)
            }
            Self::OffsetsI32 { offsets, bytes } => {
                let start = usize::try_from(*offsets.get(idx)?).ok()?;
                let end = usize::try_from(*offsets.get(idx + 1)?).ok()?;
                bytes.get(start..end)
            }
            Self::OffsetsI64 { offsets, bytes } => {
                let start = usize::try_from(*offsets.get(idx)?).ok()?;
                let end = usize::try_from(*offsets.get(idx + 1)?).ok()?;
                bytes.get(start..end)
            }
        }
    }
}

/// Prefix-sums an integer length slice into `u32` byte offsets covering
/// `total_bytes`, returning `None` on negative values, `u32` overflow, or
/// length mismatch.
fn prefix_sum_u32_offsets<T>(slice: &[T], total_bytes: usize) -> Option<Vec<u32>>
where
    T: Copy,
    u32: TryFrom<T>,
{
    let mut offsets = Vec::with_capacity(slice.len().saturating_add(1));
    offsets.push(0_u32);
    let mut acc = 0_u32;
    for &l in slice {
        let len = u32::try_from(l).ok()?;
        acc = acc.checked_add(len)?;
        offsets.push(acc);
    }
    (usize::try_from(acc).ok() == Some(total_bytes)).then_some(offsets)
}

/// Prefix-sums a primitive `lengths` array into `u32` byte offsets covering
/// `total_bytes`, returning `None` on negative values, length mismatch, or
/// `u32` overflow.
fn build_u32_offsets_from_lengths(
    lengths: &vortex::array::arrays::PrimitiveArray,
    total_bytes: usize,
) -> Option<Vec<u32>> {
    use vortex::array::dtype::PType;

    match lengths.ptype() {
        PType::U8 => prefix_sum_u32_offsets(lengths.as_slice::<u8>(), total_bytes),
        PType::U16 => prefix_sum_u32_offsets(lengths.as_slice::<u16>(), total_bytes),
        PType::U32 => prefix_sum_u32_offsets(lengths.as_slice::<u32>(), total_bytes),
        PType::U64 => prefix_sum_u32_offsets(lengths.as_slice::<u64>(), total_bytes),
        PType::I8 => prefix_sum_u32_offsets(lengths.as_slice::<i8>(), total_bytes),
        PType::I16 => prefix_sum_u32_offsets(lengths.as_slice::<i16>(), total_bytes),
        PType::I32 => prefix_sum_u32_offsets(lengths.as_slice::<i32>(), total_bytes),
        PType::I64 => prefix_sum_u32_offsets(lengths.as_slice::<i64>(), total_bytes),
        _ => None,
    }
}

impl FrontCodedEncodedSource {
    /// Attempts to borrow `values` directly as a `VarBinView` or `VarBin`
    /// front-coded source without staging a `VarBinViewArray` copy.
    pub fn try_borrow(
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> Option<Self> {
        Self::borrow_with(values, exec_ctx, None).ok().flatten()
    }

    /// [`Self::try_borrow`] charging any offset materialization to `charge`
    /// first: a `VarBin` whose offsets are encoded admits their decoded
    /// primitive bytes before decoding them. The charge stays held for the
    /// caller to release with the borrowed source; a decode that fails
    /// returns it and borrows nothing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the pool refuses the
    /// offsets.
    pub fn try_borrow_charged(
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
        charge: &MemoryReservation,
    ) -> DataFusionResult<Option<Self>> {
        Self::borrow_with(values, exec_ctx, Some(charge))
    }

    /// Shared body of [`Self::try_borrow`] and [`Self::try_borrow_charged`];
    /// `charge`, when present, admits encoded offsets before they decode.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `charge` refuses the
    /// offsets.
    fn borrow_with(
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
        charge: Option<&MemoryReservation>,
    ) -> DataFusionResult<Option<Self>> {
        use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
        use vortex::array::arrays::{Primitive, PrimitiveArray, VarBin, VarBinView};

        if let Some(vbv) = values.as_opt::<VarBinView>() {
            return Ok(Some(Self::VarBinView {
                vbv: vbv.into_owned(),
            }));
        }
        let Some(vb) = values.as_opt::<VarBin>() else {
            return Ok(None);
        };
        let owned = vb.into_owned();
        let offsets_ref = owned.offsets();
        let offsets = if let Some(prim) = offsets_ref.as_opt::<Primitive>() {
            prim.into_owned()
        } else {
            let bytes = Self::decoded_offsets_bytes(offsets_ref);
            if let Some(charge) = charge {
                charge.try_grow(bytes)?;
            }
            let Ok(offsets) = offsets_ref.clone().execute::<PrimitiveArray>(exec_ctx) else {
                if let Some(charge) = charge {
                    charge.shrink(bytes);
                }
                return Ok(None);
            };
            offsets
        };
        let bytes = owned.bytes().clone();
        Ok(Some(Self::VarBin {
            vb: owned,
            offsets,
            bytes,
        }))
    }

    /// Returns the bytes borrowing `values` decodes before any entry reads: a
    /// `VarBin`'s encoded offsets at their primitive width, `0` for primitive
    /// offsets or a `VarBinView`, or `None` when `values` cannot be borrowed.
    fn borrow_offsets_bytes(values: &vortex::array::ArrayRef) -> Option<usize> {
        use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
        use vortex::array::arrays::{VarBin, VarBinView};

        if values.as_opt::<VarBinView>().is_some() {
            return Some(0);
        }
        Some(Self::decoded_offsets_bytes(values.as_opt::<VarBin>()?.into_owned().offsets()))
    }

    /// Returns the bytes decoding `offsets` to a primitive array allocates, `0`
    /// when they are already primitive.
    fn decoded_offsets_bytes(offsets: &vortex::array::ArrayRef) -> usize {
        use vortex::array::arrays::Primitive;
        use vortex::array::dtype::DType;

        if offsets.as_opt::<Primitive>().is_some() {
            return 0;
        }
        let width = match offsets.dtype() {
            DType::Primitive(ptype, _) => ptype.byte_width(),
            _ => size_of::<u64>(),
        };
        offsets.len().saturating_mul(width)
    }

    /// Decodes an `OnPair`-compressed front-coded dictionary directly into
    /// contiguous bytes and `u32` offsets without building an intermediate
    /// `VarBinViewArray` view table.
    ///
    /// Returns `Ok(None)` if `values` is not an `OnPair` array or if its
    /// decompressed payload overflows `u32` offsets.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `OnPair` decompression or validity lookup
    /// fails.
    pub fn try_decode_onpair(
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Option<Self>> {
        use vortex::array::dtype::DType;
        use vortex_onpair::OnPair;

        let Some(onpair) = values.as_opt::<OnPair>() else {
            return Ok(None);
        };
        let (bytes, lengths) = vortex_onpair::decode_contiguous_bytes(onpair, exec_ctx)?;
        let Some(offsets) = build_u32_offsets_from_lengths(&lengths, bytes.len()) else {
            return Ok(None);
        };
        let is_binary = matches!(onpair.dtype(), DType::Binary(_));
        let validity = onpair.validity()?;
        Ok(Some(Self::ContiguousDecoded {
            bytes,
            offsets,
            is_binary,
            validity,
        }))
    }

    /// Creates a hoisted [`FrontCodedSliceCursor`] borrowing this source's
    /// buffers once before iterating over entries.
    pub fn cursor(&self) -> Option<FrontCodedSliceCursor<'_>> {
        use vortex::array::dtype::PType;

        match self {
            Self::VarBinView { vbv } => {
                let buffers = vbv
                    .data_buffers()
                    .iter()
                    .map(|buf| buf.as_host().as_slice())
                    .collect();
                Some(FrontCodedSliceCursor::VarBinView {
                    views: vbv.views(),
                    buffers,
                })
            }
            Self::VarBin { offsets, bytes, .. } => match offsets.ptype() {
                PType::U32 => Some(FrontCodedSliceCursor::OffsetsU32 {
                    offsets: offsets.as_slice::<u32>(),
                    bytes: bytes.as_slice(),
                }),
                PType::U64 => Some(FrontCodedSliceCursor::OffsetsU64 {
                    offsets: offsets.as_slice::<u64>(),
                    bytes: bytes.as_slice(),
                }),
                PType::I32 => Some(FrontCodedSliceCursor::OffsetsI32 {
                    offsets: offsets.as_slice::<i32>(),
                    bytes: bytes.as_slice(),
                }),
                PType::I64 => Some(FrontCodedSliceCursor::OffsetsI64 {
                    offsets: offsets.as_slice::<i64>(),
                    bytes: bytes.as_slice(),
                }),
                _ => None,
            },
            Self::ContiguousDecoded { bytes, offsets, .. } => {
                Some(FrontCodedSliceCursor::OffsetsU32 {
                    offsets: offsets.as_slice(),
                    bytes: bytes.as_slice(),
                })
            }
        }
    }

    /// Returns the heap byte footprint retained by this encoded source for
    /// staging memory-pool reconciliation and fallback size estimation.
    #[inline]
    pub fn staged_bytes(&self) -> usize {
        match self {
            Self::VarBinView { vbv } => usize::try_from(vbv.nbytes()).unwrap_or(0),
            Self::VarBin { vb, .. } => usize::try_from(vb.nbytes()).unwrap_or(0),
            Self::ContiguousDecoded { bytes, offsets, .. } => bytes
                .len()
                .saturating_add(offsets.capacity().saturating_mul(std::mem::size_of::<u32>())),
        }
    }

    /// Returns the number of dictionary entries.
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::VarBinView { vbv, .. } => vbv.len(),
            Self::VarBin { vb, .. } => vb.len(),
            Self::ContiguousDecoded { offsets, .. } => offsets.len().saturating_sub(1),
        }
    }

    /// Reports whether this source holds no dictionary entries.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns whether the underlying array dtype is binary rather than UTF-8.
    #[inline]
    pub fn is_binary(&self) -> bool {
        use vortex::array::dtype::DType;
        match self {
            Self::VarBinView { vbv, .. } => matches!(vbv.dtype(), DType::Binary(_)),
            Self::VarBin { vb, .. } => matches!(vb.dtype(), DType::Binary(_)),
            Self::ContiguousDecoded { is_binary, .. } => *is_binary,
        }
    }

    /// Evaluates the dictionary entry validity mask.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if validity execution fails.
    pub fn validity_mask(
        &self,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::mask::Mask> {
        let n = self.len();
        match self {
            Self::VarBinView { vbv, .. } => vbv.validity()?.execute_mask(n, exec_ctx),
            Self::VarBin { vb, .. } => vb.validity()?.execute_mask(n, exec_ctx),
            Self::ContiguousDecoded { validity, .. } => validity.execute_mask(n, exec_ctx),
        }
    }

    /// Returns the raw front-coded encoded byte slice for entry `idx`.
    #[inline]
    pub fn encoded_slice(&self, idx: usize) -> Option<&[u8]> {
        use vortex::array::dtype::PType;

        match self {
            Self::VarBinView { vbv } => {
                let view = vbv.views().get(idx)?;
                if view.is_inlined() {
                    Some(view.as_inlined().value())
                } else {
                    let vref = view.as_view();
                    vbv.data_buffers()
                        .get(vref.buffer_index as usize)?
                        .as_host()
                        .get(vref.as_range())
                }
            }
            Self::VarBin { offsets, bytes, .. } => {
                let (start, end) = match offsets.ptype() {
                    PType::U32 => {
                        let s = offsets.as_slice::<u32>();
                        (
                            usize::try_from(*s.get(idx)?).ok()?,
                            usize::try_from(*s.get(idx + 1)?).ok()?,
                        )
                    }
                    PType::U64 => {
                        let s = offsets.as_slice::<u64>();
                        (
                            usize::try_from(*s.get(idx)?).ok()?,
                            usize::try_from(*s.get(idx + 1)?).ok()?,
                        )
                    }
                    PType::I32 => {
                        let s = offsets.as_slice::<i32>();
                        (
                            usize::try_from(*s.get(idx)?).ok()?,
                            usize::try_from(*s.get(idx + 1)?).ok()?,
                        )
                    }
                    PType::I64 => {
                        let s = offsets.as_slice::<i64>();
                        (
                            usize::try_from(*s.get(idx)?).ok()?,
                            usize::try_from(*s.get(idx + 1)?).ok()?,
                        )
                    }
                    _ => return None,
                };
                bytes.get(start..end)
            }
            Self::ContiguousDecoded { bytes, offsets, .. } => {
                let start = usize::try_from(*offsets.get(idx)?).ok()?;
                let end = usize::try_from(*offsets.get(idx + 1)?).ok()?;
                bytes.get(start..end)
            }
        }
    }
}
