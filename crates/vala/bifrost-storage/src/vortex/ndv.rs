//! `wyrd.ndv.v1`: transparent per-column layout carrying an independently
//! addressable Zstd-3-gated dense HLL-10 (`WHL2`) register segment.
//!
//! Storing per-field HLL register segments as layout segments (in
//! `footer.segment_map()`) instead of Postscript metadata segments keeps
//! Postscript metadata bounded at 4 segments for arbitrarily wide schemas
//! (100+ columns) while guaranteeing:
//! - zero eager I/O on file open, seal validation, or unrelated column scans;
//! - zero runtime wrapper overhead (`new_reader` and `new_plan` delegate
//!   directly to child 0);
//! - fail-open deserialization on malformed optional NDV metadata; and
//! - exact per-field byte attribution in physical census and Iceberg metrics.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures_util::StreamExt;
use prost::Message;
use twox_hash::XxHash64;
use vortex::array::arrays::bool::BoolArrayExt as _;
use vortex::array::arrays::extension::ExtensionArrayExt;
use vortex::array::arrays::fixed_size_list::FixedSizeListArraySlotsExt;
use vortex::array::arrays::{
    BoolArray, Constant, DecimalArray, ExtensionArray, FixedSizeListArray, PrimitiveArray,
    VarBinViewArray,
};
use vortex::array::dtype::{DType, Nullability, PType};
use vortex::array::{
    ArrayRef, DeserializeMetadata, ExecutionCtx, SerializeMetadata, VortexSessionExecute,
};
use vortex::error::{VortexResult, vortex_ensure, vortex_ensure_eq, vortex_err};
use vortex::file::Footer;
use vortex::layout::segments::{SegmentId, SegmentSinkRef, SegmentSource};
use vortex::layout::sequence::{
    SendableSequentialStream, SequencePointer, SequentialStreamAdapter, SequentialStreamExt,
};
use vortex::layout::{
    Layout, LayoutChildType, LayoutDeserializeArgs, LayoutId, LayoutParts, LayoutReaderContext,
    LayoutReaderRef, LayoutRef, LayoutStrategy, LayoutWriterContext, VTable, layout_children,
};
use vortex::mask::Mask;
use vortex::scan::plan::PlanRef;
use vortex::session::VortexSession;
use vortex::session::registry::CachedId;

use super::bloom::auto::SharedColumnHll;
use super::col_stats::{ColumnSketchFeeder, SharedColStatsCollector, hash_sketch_bytes};
use super::hll::{
    FieldHllIdentity, HLL_ALGO_DENSE, HLL_HASH_XXH64_V1, HLL_PRECISION, Hll10, canonical_f32_bytes,
    canonical_f64_bytes, encode_field_hll_segment,
};

/// Validated metadata of one [`WyrdNdvLayout`] (`wyrd.ndv.v1`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WyrdNdvData {
    identity: FieldHllIdentity,
    non_null_rows: u64,
    total_rows: u64,
    zstd_uncompressed_len: u32,
    segment: SegmentId,
}

impl WyrdNdvData {
    /// Verified HLL identity header.
    #[must_use]
    pub const fn identity(&self) -> &FieldHllIdentity {
        &self.identity
    }

    /// Exact non-null row count recorded for this column.
    #[must_use]
    pub const fn non_null_rows(&self) -> u64 {
        self.non_null_rows
    }

    /// Exact total row count recorded for this column.
    #[must_use]
    pub const fn total_rows(&self) -> u64 {
        self.total_rows
    }

    /// Uncompressed byte length when Zstd-3 wrapped, or `0` when stored raw.
    #[must_use]
    pub const fn zstd_uncompressed_len(&self) -> u32 {
        self.zstd_uncompressed_len
    }

    /// Segment ID in `footer.segment_map()` holding the `WHL2` payload.
    #[must_use]
    pub const fn segment(&self) -> SegmentId {
        self.segment
    }
}

/// Deserialized state of a `wyrd.ndv.v1` transparent layout wrapper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WyrdNdvLayoutState {
    /// Validated HLL-10 metadata ready for optional segment reads.
    Valid(WyrdNdvData),
    /// Structurally valid metadata for an unsupported HLL algorithm, precision,
    /// or hash family (degrades gracefully to WCD2 fallback without error).
    Incompatible,
    /// Malformed or corrupt layout metadata (data reads still pass through
    /// transparent child 0, while NDV inspection surfaces the error).
    Malformed(String),
}

impl WyrdNdvLayoutState {
    /// Extracts the validated [`WyrdNdvData`] when state is [`Self::Valid`].
    #[must_use]
    pub fn into_valid(self) -> Option<WyrdNdvData> {
        match self {
            Self::Valid(data) => Some(data),
            Self::Incompatible | Self::Malformed(_) => None,
        }
    }
}

/// Layout vtable for `wyrd.ndv.v1` (transparent per-column HLL-10 NDV segment).
#[derive(Clone, Debug)]
pub struct WyrdNdv;

/// Transparent column layout carrying an independently addressable `WHL2`
/// HLL-10 segment alongside the column's data child.
pub type WyrdNdvLayout = Layout<WyrdNdv>;

/// Protobuf metadata wrapper for `wyrd.ndv.v1`.
#[derive(Debug)]
pub struct NdvMetadata(pub NdvLayoutMetadata);

impl SerializeMetadata for NdvMetadata {
    fn serialize(self) -> Vec<u8> {
        self.0.encode_to_vec()
    }
}

impl DeserializeMetadata for NdvMetadata {
    type Output = VortexResult<NdvLayoutMetadata>;

    fn deserialize(metadata: &[u8]) -> VortexResult<Self::Output> {
        Ok(NdvLayoutMetadata::decode(metadata).map_err(Into::into))
    }
}

/// Serialized layout metadata for `wyrd.ndv.v1`.
#[derive(Clone, prost::Message)]
pub struct NdvLayoutMetadata {
    #[prost(int32, tag = "1")]
    field_id: i32,
    #[prost(uint32, tag = "2")]
    algo: u32,
    #[prost(uint32, tag = "3")]
    precision: u32,
    #[prost(uint32, tag = "4")]
    hash_id: u32,
    #[prost(uint32, tag = "5")]
    type_tag: u32,
    #[prost(uint64, tag = "6")]
    non_null_rows: u64,
    #[prost(uint64, tag = "7")]
    total_rows: u64,
    #[prost(uint32, tag = "8")]
    zstd_uncompressed_len: u32,
}

impl NdvLayoutMetadata {
    /// Builds a test [`NdvLayoutMetadata`] for verifying malformed vs
    /// incompatible classification.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn new_for_test(
        algo: u32,
        precision: u32,
        hash_id: u32,
        non_null_rows: u64,
        total_rows: u64,
    ) -> Self {
        Self {
            field_id: 1,
            algo,
            precision,
            hash_id,
            type_tag: 5,
            non_null_rows,
            total_rows,
            zstd_uncompressed_len: 0,
        }
    }

    pub(crate) fn validate(
        &self,
        row_count: u64,
        segments: &[SegmentId],
    ) -> VortexResult<WyrdNdvLayoutState> {
        vortex_ensure_eq!(segments.len(), 1, "WyrdNdv requires 1 segment");
        let algo = u8::try_from(self.algo)?;
        let precision = u8::try_from(self.precision)?;
        let hash_id = u8::try_from(self.hash_id)?;
        let type_tag = u8::try_from(self.type_tag)?;
        vortex_ensure!(
            self.non_null_rows > 0 && self.non_null_rows <= self.total_rows,
            "Invalid WyrdNdv row counts"
        );
        vortex_ensure_eq!(self.total_rows, row_count, "WyrdNdv total_rows mismatch");
        if algo != HLL_ALGO_DENSE || precision != HLL_PRECISION || hash_id != HLL_HASH_XXH64_V1 {
            return Ok(WyrdNdvLayoutState::Incompatible);
        }
        Ok(WyrdNdvLayoutState::Valid(WyrdNdvData {
            identity: FieldHllIdentity {
                algo,
                precision,
                hash_id,
                type_tag,
                field_id: self.field_id,
            },
            non_null_rows: self.non_null_rows,
            total_rows: self.total_rows,
            zstd_uncompressed_len: self.zstd_uncompressed_len,
            segment: segments[0],
        }))
    }
}

impl VTable for WyrdNdv {
    type LayoutData = WyrdNdvLayoutState;
    type Metadata = NdvMetadata;

    fn id(&self) -> LayoutId {
        static ID: CachedId = CachedId::new("wyrd.ndv.v1");
        *ID
    }

    fn metadata(layout: &Layout<Self>) -> Self::Metadata {
        let WyrdNdvLayoutState::Valid(data) = &**layout else {
            return NdvMetadata(NdvLayoutMetadata::default());
        };
        NdvMetadata(NdvLayoutMetadata {
            field_id: data.identity.field_id,
            algo: u32::from(data.identity.algo),
            precision: u32::from(data.identity.precision),
            hash_id: u32::from(data.identity.hash_id),
            type_tag: u32::from(data.identity.type_tag),
            non_null_rows: data.non_null_rows,
            total_rows: data.total_rows,
            zstd_uncompressed_len: data.zstd_uncompressed_len,
        })
    }

    fn deserialize(
        &self,
        args: &LayoutDeserializeArgs<'_>,
        metadata: &VortexResult<NdvLayoutMetadata>,
    ) -> VortexResult<Self::LayoutData> {
        let state = match metadata
            .as_ref()
            .map_err(|e| vortex_err!("WyrdNdv metadata decode error: {e}"))
            .and_then(|m| m.validate(args.row_count, &args.segment_ids))
        {
            Ok(state) => state,
            Err(error) => {
                tracing::debug!(%error, "recording malformed optional wyrd.ndv.v1 metadata");
                WyrdNdvLayoutState::Malformed(error.to_string())
            }
        };
        vortex_ensure_eq!(args.children.nchildren(), 1, "WyrdNdv requires 1 child");
        let child = args.children.child(0, args.dtype)?;
        vortex_ensure_eq!(
            child.row_count(),
            args.row_count,
            "WyrdNdv child row count mismatch"
        );
        Ok(state)
    }

    fn child_dtype(layout: &Layout<Self>, _slot: usize) -> VortexResult<DType> {
        Ok(layout.dtype().clone())
    }

    fn child_type(_layout: &Layout<Self>, _slot: usize) -> LayoutChildType {
        LayoutChildType::Transparent("data".into())
    }

    fn new_reader(
        layout: &Layout<Self>,
        name: Arc<str>,
        segment_source: Arc<dyn SegmentSource>,
        session: &VortexSession,
        ctx: &LayoutReaderContext,
    ) -> VortexResult<LayoutReaderRef> {
        layout
            .children()
            .child(0, layout.dtype())?
            .new_reader(name, segment_source, session, ctx)
    }

    fn new_plan(layout: &Layout<Self>) -> VortexResult<PlanRef> {
        layout.children().child(0, layout.dtype())?.new_plan()
    }
}

/// Streaming parallel [`Hll10`] + inline fused [`ColumnSketchFeeder`]
/// accumulator used by [`WyrdNdvStrategy`] only for columns without a child
/// `WyrdAutoBloomStrategy` (declared DDL Blooms, floating-point, and decimal
/// columns).
struct StreamHllAccumulator {
    hll: Hll10,
    non_null_rows: u64,
    sketch_feeder: ColumnSketchFeeder,
    #[cfg(test)]
    row_visits: u64,
    #[cfg(test)]
    decimal_scalar_extractions: u64,
}

impl StreamHllAccumulator {
    fn new(column_name: &str) -> Self {
        Self {
            hll: Hll10::new(),
            non_null_rows: 0,
            sketch_feeder: ColumnSketchFeeder::new(column_name),
            #[cfg(test)]
            row_visits: 0,
            #[cfg(test)]
            decimal_scalar_extractions: 0,
        }
    }

    fn observe_slice<T: Copy + PartialEq>(
        &mut self,
        slice: &[T],
        valid: &Mask,
        all_valid: bool,
        to_hll_hash: impl Fn(T) -> u64,
        to_sketch_hash: impl Fn(T) -> u64,
    ) {
        let mut prev: Option<T> = None;
        let mut prev_sketch: Option<u64> = None;
        for (idx, &v) in slice.iter().enumerate() {
            #[cfg(test)]
            {
                self.row_visits = self.row_visits.saturating_add(1);
            }
            if !all_valid && !valid.value(idx) {
                self.sketch_feeder.record_null_if_sampled(idx);
                continue;
            }
            self.non_null_rows = self.non_null_rows.saturating_add(1);
            if prev == Some(v) {
                if let Some(slot) = self.sketch_feeder.next_slot_for(idx) {
                    let sh = *prev_sketch.get_or_insert_with(|| to_sketch_hash(v));
                    self.sketch_feeder.record_sample(slot, sh);
                }
                continue;
            }
            prev = Some(v);
            prev_sketch = None;
            self.hll.observe_hash(to_hll_hash(v));
            if let Some(slot) = self.sketch_feeder.next_slot_for(idx) {
                let sh = to_sketch_hash(v);
                prev_sketch = Some(sh);
                self.sketch_feeder.record_sample(slot, sh);
            }
        }
    }

    fn observe_float_slice<T: Copy, const N: usize>(
        &mut self,
        slice: &[T],
        valid: &Mask,
        all_valid: bool,
        to_bytes: impl Fn(T) -> [u8; N],
    ) {
        let mut prev_bytes: Option<[u8; N]> = None;
        let mut prev_sketch: Option<u64> = None;
        for (idx, &v) in slice.iter().enumerate() {
            #[cfg(test)]
            {
                self.row_visits = self.row_visits.saturating_add(1);
            }
            if !all_valid && !valid.value(idx) {
                self.sketch_feeder.record_null_if_sampled(idx);
                continue;
            }
            self.non_null_rows = self.non_null_rows.saturating_add(1);
            let bytes = to_bytes(v);
            if prev_bytes == Some(bytes) {
                if let Some(slot) = self.sketch_feeder.next_slot_for(idx) {
                    let sh = *prev_sketch.get_or_insert_with(|| hash_sketch_bytes(&bytes));
                    self.sketch_feeder.record_sample(slot, sh);
                }
                continue;
            }
            prev_bytes = Some(bytes);
            prev_sketch = None;
            self.hll.observe_hash(XxHash64::oneshot(0, &bytes));
            if let Some(slot) = self.sketch_feeder.next_slot_for(idx) {
                let sh = hash_sketch_bytes(&bytes);
                prev_sketch = Some(sh);
                self.sketch_feeder.record_sample(slot, sh);
            }
        }
    }

    fn observe_primitive(&mut self, prim: &PrimitiveArray, valid: &Mask, all_valid: bool) {
        match prim.ptype() {
            PType::I8 => self.observe_slice(
                prim.as_slice::<i8>(),
                valid,
                all_valid,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            PType::I16 => self.observe_slice(
                prim.as_slice::<i16>(),
                valid,
                all_valid,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            PType::I32 => self.observe_slice(
                prim.as_slice::<i32>(),
                valid,
                all_valid,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            PType::I64 => self.observe_slice(
                prim.as_slice::<i64>(),
                valid,
                all_valid,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            PType::U8 => self.observe_slice(
                prim.as_slice::<u8>(),
                valid,
                all_valid,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            PType::U16 => self.observe_slice(
                prim.as_slice::<u16>(),
                valid,
                all_valid,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            PType::U32 => self.observe_slice(
                prim.as_slice::<u32>(),
                valid,
                all_valid,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            PType::U64 => self.observe_slice(
                prim.as_slice::<u64>(),
                valid,
                all_valid,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            PType::F32 => {
                self.observe_float_slice(
                    prim.as_slice::<f32>(),
                    valid,
                    all_valid,
                    canonical_f32_bytes,
                );
            }
            PType::F64 => {
                self.observe_float_slice(
                    prim.as_slice::<f64>(),
                    valid,
                    all_valid,
                    canonical_f64_bytes,
                );
            }
            PType::F16 => {
                for idx in 0..prim.len() {
                    self.sketch_feeder.record_null_if_sampled(idx);
                }
            }
        }
    }

    fn observe_decimal_array(
        &mut self,
        dec: &DecimalArray,
        valid: &Mask,
        all_valid: bool,
        exec: &mut ExecutionCtx,
    ) -> VortexResult<()> {
        let mut prev: Option<i128> = None;
        let mut prev_sketch: Option<u64> = None;
        for idx in 0..dec.len() {
            #[cfg(test)]
            {
                self.row_visits = self.row_visits.saturating_add(1);
            }
            if !all_valid && !valid.value(idx) {
                self.sketch_feeder.record_null_if_sampled(idx);
                continue;
            }
            self.non_null_rows = self.non_null_rows.saturating_add(1);
            #[cfg(test)]
            {
                self.decimal_scalar_extractions = self.decimal_scalar_extractions.saturating_add(1);
            }
            if let Some(v) = dec
                .execute_scalar(idx, exec)?
                .as_decimal()
                .decimal_value()
                .and_then(|dv| dv.cast::<i128>())
            {
                if prev == Some(v) {
                    if let Some(slot) = self.sketch_feeder.next_slot_for(idx) {
                        let sh =
                            *prev_sketch.get_or_insert_with(|| hash_sketch_bytes(&v.to_le_bytes()));
                        self.sketch_feeder.record_sample(slot, sh);
                    }
                    continue;
                }
                prev = Some(v);
                prev_sketch = None;
                let le = v.to_le_bytes();
                self.hll.observe_hash(XxHash64::oneshot(0, &le));
                if let Some(slot) = self.sketch_feeder.next_slot_for(idx) {
                    let sh = hash_sketch_bytes(&le);
                    prev_sketch = Some(sh);
                    self.sketch_feeder.record_sample(slot, sh);
                }
            } else {
                self.sketch_feeder.record_null_if_sampled(idx);
            }
        }
        Ok(())
    }

    fn observe_bytes_inline<'a>(
        &mut self,
        len: usize,
        valid: &Mask,
        all_valid: bool,
        bytes_at: impl Fn(usize) -> &'a [u8],
    ) {
        let mut prev: Option<&'a [u8]> = None;
        let mut prev_sketch: Option<u64> = None;
        for idx in 0..len {
            #[cfg(test)]
            {
                self.row_visits = self.row_visits.saturating_add(1);
            }
            if !all_valid && !valid.value(idx) {
                self.sketch_feeder.record_null_if_sampled(idx);
                continue;
            }
            self.non_null_rows = self.non_null_rows.saturating_add(1);
            let bytes = bytes_at(idx);
            if prev == Some(bytes) {
                if let Some(slot) = self.sketch_feeder.next_slot_for(idx) {
                    let sh = *prev_sketch.get_or_insert_with(|| hash_sketch_bytes(bytes));
                    self.sketch_feeder.record_sample(slot, sh);
                }
                continue;
            }
            prev = Some(bytes);
            prev_sketch = None;
            self.hll.observe_hash(XxHash64::oneshot(0, bytes));
            if let Some(slot) = self.sketch_feeder.next_slot_for(idx) {
                let sh = hash_sketch_bytes(bytes);
                prev_sketch = Some(sh);
                self.sketch_feeder.record_sample(slot, sh);
            }
        }
    }

    fn observe_storage_array(
        &mut self,
        storage: ArrayRef,
        valid: &Mask,
        all_valid: bool,
        exec: &mut ExecutionCtx,
    ) -> VortexResult<()> {
        let len = valid.len();
        let non_null =
            u64::try_from(if all_valid { len } else { valid.true_count() }).unwrap_or(u64::MAX);
        self.sketch_feeder.begin_chunk(len, non_null);
        match storage.dtype() {
            DType::Bool(_) => {
                let arr = storage.execute::<BoolArray>(exec)?;
                let bits = arr.to_bit_buffer();
                let false_sh = hash_sketch_bytes(&[0_u8]);
                let true_sh = hash_sketch_bytes(&[1_u8]);
                let mut prev: Option<bool> = None;
                for idx in 0..arr.len() {
                    #[cfg(test)]
                    {
                        self.row_visits = self.row_visits.saturating_add(1);
                    }
                    if !all_valid && !valid.value(idx) {
                        self.sketch_feeder.record_null_if_sampled(idx);
                        continue;
                    }
                    self.non_null_rows = self.non_null_rows.saturating_add(1);
                    let v = bits.value(idx);
                    if let Some(slot) = self.sketch_feeder.next_slot_for(idx) {
                        self.sketch_feeder
                            .record_sample(slot, if v { true_sh } else { false_sh });
                    }
                    if prev == Some(v) {
                        continue;
                    }
                    prev = Some(v);
                    self.hll.observe_hash(XxHash64::oneshot(0, &[u8::from(v)]));
                }
            }
            DType::Primitive(_, _) => {
                let prim = storage.execute::<PrimitiveArray>(exec)?;
                self.observe_primitive(&prim, valid, all_valid);
            }
            DType::Decimal(_, _) => {
                let dec = storage.execute::<DecimalArray>(exec)?;
                self.observe_decimal_array(&dec, valid, all_valid, exec)?;
            }
            DType::Utf8(_) | DType::Binary(_) => {
                let arr = storage.execute::<VarBinViewArray>(exec)?;
                let views = arr.resolved_views();
                self.observe_bytes_inline(arr.len(), valid, all_valid, |idx| views.bytes(idx));
            }
            DType::FixedSizeList(elem, width, _)
                if **elem == DType::Primitive(PType::U8, Nullability::NonNullable) =>
            {
                let width = usize::try_from(*width)?;
                let elems = storage
                    .execute::<FixedSizeListArray>(exec)?
                    .elements()
                    .clone()
                    .execute::<PrimitiveArray>(exec)?;
                let raw = elems.as_slice::<u8>();
                self.observe_bytes_inline(len, valid, all_valid, |idx| {
                    &raw[idx * width..(idx + 1) * width]
                });
            }
            _ => {
                for idx in 0..len {
                    self.sketch_feeder.record_null_if_sampled(idx);
                }
            }
        }
        Ok(())
    }

    fn observe_constant_storage(
        &mut self,
        storage: ArrayRef,
        len: usize,
        exec: &mut ExecutionCtx,
    ) -> VortexResult<()> {
        match storage.dtype() {
            DType::Bool(_) => {
                let v = storage.execute::<BoolArray>(exec)?.to_bit_buffer().value(0);
                let b = [u8::from(v)];
                self.hll.observe_hash(XxHash64::oneshot(0, &b));
                self.sketch_feeder.observe_constant_bytes(len, Some(&b));
            }
            DType::Primitive(_, _) => {
                let prim = storage.execute::<PrimitiveArray>(exec)?;
                let mut observe = |bytes: &[u8]| {
                    self.hll.observe_hash(XxHash64::oneshot(0, bytes));
                    self.sketch_feeder.observe_constant_bytes(len, Some(bytes));
                };
                match prim.ptype() {
                    PType::I8 => observe(&prim.as_slice::<i8>()[0].to_le_bytes()),
                    PType::I16 => observe(&prim.as_slice::<i16>()[0].to_le_bytes()),
                    PType::I32 => observe(&prim.as_slice::<i32>()[0].to_le_bytes()),
                    PType::I64 => observe(&prim.as_slice::<i64>()[0].to_le_bytes()),
                    PType::U8 => observe(&prim.as_slice::<u8>()[0].to_le_bytes()),
                    PType::U16 => observe(&prim.as_slice::<u16>()[0].to_le_bytes()),
                    PType::U32 => observe(&prim.as_slice::<u32>()[0].to_le_bytes()),
                    PType::U64 => observe(&prim.as_slice::<u64>()[0].to_le_bytes()),
                    PType::F32 => observe(&canonical_f32_bytes(prim.as_slice::<f32>()[0])),
                    PType::F64 => observe(&canonical_f64_bytes(prim.as_slice::<f64>()[0])),
                    PType::F16 => self.sketch_feeder.observe_all_null(len),
                }
            }
            DType::Decimal(_, _) => {
                let dec = storage.execute::<DecimalArray>(exec)?;
                if let Some(v) = dec
                    .execute_scalar(0, exec)?
                    .as_decimal()
                    .decimal_value()
                    .and_then(|dv| dv.cast::<i128>())
                {
                    let b = v.to_le_bytes();
                    self.hll.observe_hash(XxHash64::oneshot(0, &b));
                    self.sketch_feeder.observe_constant_bytes(len, Some(&b));
                } else {
                    self.sketch_feeder.observe_all_null(len);
                }
            }
            DType::Utf8(_) | DType::Binary(_) => {
                let arr = storage.execute::<VarBinViewArray>(exec)?;
                let views = arr.resolved_views();
                let bytes = views.bytes(0);
                self.hll.observe_hash(XxHash64::oneshot(0, bytes));
                self.sketch_feeder.observe_constant_bytes(len, Some(bytes));
            }
            DType::FixedSizeList(elem, width, _)
                if **elem == DType::Primitive(PType::U8, Nullability::NonNullable) =>
            {
                let width = usize::try_from(*width)?;
                let elems = storage
                    .execute::<FixedSizeListArray>(exec)?
                    .elements()
                    .clone()
                    .execute::<PrimitiveArray>(exec)?;
                let bytes = &elems.as_slice::<u8>()[..width];
                self.hll.observe_hash(XxHash64::oneshot(0, bytes));
                self.sketch_feeder.observe_constant_bytes(len, Some(bytes));
            }
            _ => self.sketch_feeder.observe_all_null(len),
        }
        Ok(())
    }

    fn push_chunk(&mut self, chunk: &ArrayRef, exec: &mut ExecutionCtx) -> VortexResult<()> {
        let len = chunk.len();
        if len == 0 {
            return Ok(());
        }
        if let Some(constant) = chunk.as_opt::<Constant>() {
            if constant.scalar().is_null() {
                self.sketch_feeder.observe_all_null(len);
                return Ok(());
            }
            let single = chunk.slice(0..1)?;
            let storage = match single.dtype() {
                DType::Extension(_) => single
                    .execute::<ExtensionArray>(exec)?
                    .storage_array()
                    .clone(),
                _ => single,
            };
            self.non_null_rows = self.non_null_rows.saturating_add(len as u64);
            return self.observe_constant_storage(storage, len, exec);
        }
        let valid = chunk.validity()?.execute_mask(len, exec)?;
        if valid.true_count() == 0 {
            self.sketch_feeder.observe_all_null(len);
            return Ok(());
        }
        let all_valid = valid.all_true();
        let storage = match chunk.dtype() {
            DType::Extension(_) => chunk
                .clone()
                .execute::<ExtensionArray>(exec)?
                .storage_array()
                .clone(),
            _ => chunk.clone(),
        };
        self.observe_storage_array(storage, &valid, all_valid, exec)
    }
}

/// Column writer strategy that emits a transparent [`WyrdNdvLayout`]
/// (`wyrd.ndv.v1`) carrying an independently addressable Zstd-3-gated dense
/// HLL-10 (`WHL2`) register segment computed in parallel per column, and
/// publishes the column's fused [`super::col_stats::ColumnSketchSummary`] into
/// `col_stats_out`.
///
/// When `shared_hll` is supplied (paired with a child `WyrdAutoBloomStrategy`),
/// consumes the single-pass `Hll10` registers and fused `ColumnSketchSummary`
/// already collected during automatic Bloom accumulation with zero duplicate
/// hashing or batch re-traversal.
pub struct WyrdNdvStrategy {
    column_name: String,
    identity: FieldHllIdentity,
    shared_hll: Option<SharedColumnHll>,
    col_stats_out: Option<SharedColStatsCollector>,
    child: Arc<dyn LayoutStrategy>,
}

impl WyrdNdvStrategy {
    /// Creates an NDV writer wrapping `child` for `column_name` with `identity`.
    #[must_use]
    pub fn new(
        column_name: String,
        identity: FieldHllIdentity,
        shared_hll: Option<SharedColumnHll>,
        col_stats_out: Option<SharedColStatsCollector>,
        child: Arc<dyn LayoutStrategy>,
    ) -> Self {
        Self {
            column_name,
            identity,
            shared_hll,
            col_stats_out,
            child,
        }
    }
}

#[async_trait]
impl LayoutStrategy for WyrdNdvStrategy {
    async fn write_stream(
        &self,
        ctx: LayoutWriterContext,
        segment_sink: SegmentSinkRef,
        stream: SendableSequentialStream,
        mut eof: SequencePointer,
        session: &VortexSession,
    ) -> VortexResult<LayoutRef> {
        let dtype = stream.dtype().clone();
        if !ctx.allows_layout(&WyrdNdv.id()) {
            return self
                .child
                .write_stream(ctx, segment_sink, stream, eof, session)
                .await;
        }

        let (data, hll, non_null_rows, sketch_summary) = if let Some(ref shared) = self.shared_hll {
            let data = self
                .child
                .write_stream(
                    ctx,
                    Arc::clone(&segment_sink),
                    stream,
                    eof.split_off(),
                    session,
                )
                .await?;
            let maybe = shared
                .lock()
                .map_err(|_| vortex_err!("WyrdNdv shared HLL lock poisoned"))?
                .take();
            let Some((hll, non_null_rows, summary)) = maybe else {
                return Ok(data);
            };
            (data, hll, non_null_rows, summary)
        } else {
            let acc = Arc::new(Mutex::new(StreamHllAccumulator::new(&self.column_name)));
            let acc_stream = Arc::clone(&acc);
            let compute_session = session.clone();
            let tapped = SequentialStreamAdapter::new(
                dtype.clone(),
                stream.map(move |item| {
                    let (sequence_id, chunk) = item?;
                    let mut exec = compute_session.create_execution_ctx();
                    let mut guard = acc_stream
                        .lock()
                        .map_err(|_| vortex_err!("WyrdNdv stream HLL lock poisoned"))?;
                    guard.push_chunk(&chunk, &mut exec)?;
                    drop(guard);
                    Ok((sequence_id, chunk))
                }),
            )
            .sendable();
            let data = self
                .child
                .write_stream(
                    ctx,
                    Arc::clone(&segment_sink),
                    tapped,
                    eof.split_off(),
                    session,
                )
                .await?;
            let acc = Arc::try_unwrap(acc)
                .map_err(|_| vortex_err!("WyrdNdv accumulator still shared after stream ended"))?
                .into_inner()
                .map_err(|_| vortex_err!("WyrdNdv accumulator lock poisoned"))?;
            let summary = acc.sketch_feeder.finish();
            (data, acc.hll, acc.non_null_rows, Some(summary))
        };

        if let (Some(out), Some(summary)) = (self.col_stats_out.as_ref(), sketch_summary)
            && let Ok(mut guard) = out.lock()
        {
            guard.insert(self.column_name.clone(), summary);
        }

        let total_rows = data.row_count();
        if non_null_rows == 0 || non_null_rows > total_rows {
            return Ok(data);
        }
        let (bytes, zstd_uncompressed_len) =
            encode_field_hll_segment(&self.identity, non_null_rows, total_rows, &hll)
                .map_err(|err| vortex_err!("failed to encode WHL2 HLL segment: {err}"))?;
        let seg_id = segment_sink.write(eof.advance(), vec![bytes]).await?;
        Ok(LayoutParts::new(
            WyrdNdv,
            dtype,
            total_rows,
            vec![seg_id],
            layout_children(vec![data]),
            WyrdNdvLayoutState::Valid(WyrdNdvData {
                identity: self.identity.clone(),
                non_null_rows,
                total_rows,
                zstd_uncompressed_len,
                segment: seg_id,
            }),
        )
        .into_layout())
    }
}

/// Inspects `footer` for a top-level `column_name`'s `wyrd.ndv.v1` layout with
/// zero I/O, preserving [`WyrdNdvLayoutState::Incompatible`] and
/// [`WyrdNdvLayoutState::Malformed`] and propagating any layout-traversal error.
///
/// # Errors
///
/// Returns a Vortex error if traversing the column's layout tree fails.
pub fn try_find_column_ndv_data(
    footer: &Footer,
    column_name: &str,
) -> VortexResult<Option<WyrdNdvLayoutState>> {
    let Some(fields) = footer.dtype().as_struct_fields_opt() else {
        return Ok(None);
    };
    let Some(col_idx) = fields
        .names()
        .iter()
        .position(|n| n.as_ref() == column_name)
    else {
        return Ok(None);
    };
    let Some(col_layout) = footer.layout().children()?.into_iter().nth(col_idx) else {
        return Ok(None);
    };
    try_find_ndv_in_column(&col_layout)
}

fn try_find_ndv_in_column(layout: &LayoutRef) -> VortexResult<Option<WyrdNdvLayoutState>> {
    if let Some(ndv) = layout.as_opt::<WyrdNdv>() {
        return Ok(Some((**ndv).clone()));
    }
    let Some(child) = layout.slot(0)? else {
        return Ok(None);
    };
    if child.row_count() == layout.row_count() {
        try_find_ndv_in_column(&child)
    } else {
        Ok(None)
    }
}

/// Locates the validated [`WyrdNdvData`] for top-level `column_name` in
/// `footer` with zero I/O, returning `None` if the column has no valid
/// `wyrd.ndv.v1` layout.
#[must_use]
pub fn find_column_ndv_data(footer: &Footer, column_name: &str) -> Option<WyrdNdvData> {
    try_find_column_ndv_data(footer, column_name)
        .ok()
        .flatten()
        .and_then(WyrdNdvLayoutState::into_valid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vortex::array::IntoArray as _;
    use vortex::array::dtype::DecimalDType;
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::io::runtime::BlockingRuntime as _;

    /// P1.2a witness: `StreamHllAccumulator` extracts each non-null decimal
    /// scalar strictly ONCE across both HLL-10 and `ColumnSketchFeeder` even
    /// during the initial 32,768-row reservoir fill.
    #[test]
    fn stream_hll_single_loop_extracts_each_decimal_scalar_once() {
        let session = crate::vortex::bifrost_session(
            vortex::io::runtime::current::CurrentThreadRuntime::new().handle(),
        );
        let mut exec = session.create_execution_ctx();
        let n = 4_096_usize;
        let vals: Vec<i128> = (0..n)
            .map(|i| i128::try_from((i % 64) * 100).expect("i128"))
            .collect();
        let validity = Validity::from_iter((0..n).map(|i| !i.is_multiple_of(8)));
        let expected_non_null = (0..n).filter(|i| !i.is_multiple_of(8)).count() as u64;
        let dec = DecimalArray::new(
            Buffer::from(vals),
            DecimalDType::new(20, 2),
            validity,
            &mut exec,
        )
        .into_array();

        let mut acc = StreamHllAccumulator::new("dec_col");
        acc.push_chunk(&dec, &mut exec).expect("push decimal");
        assert_eq!(acc.row_visits, n as u64);
        assert_eq!(
            acc.decimal_scalar_extractions, expected_non_null,
            "decimal scalar extraction must execute once per non-null row, never twice"
        );
        let summary = acc.sketch_feeder.finish();
        assert_eq!(summary.total_rows, n as u64);
        assert_eq!(summary.non_null_rows, expected_non_null);
        assert!(summary.ndv > 0 && summary.ndv <= 64);
    }
}
