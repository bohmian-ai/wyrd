//! Audited Vortex subtree hashing, storage-origin keying, and flat dictionary extraction.

use std::fmt::Write as _;
use std::hash::Hash as _;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::arrays::bool::BoolArrayExt as _;
use vortex::array::arrays::dict::DictArrayExt as _;
use vortex::array::arrays::runend::RunEndArrayExt as _;
use vortex::array::arrays::{
    Bool, Constant, Dict, Masked, Primitive, RunEnd, Slice, VarBin, VarBinViewArray,
};
use vortex::array::buffer::BufferHandle;
use vortex::array::dtype::DType;
use vortex::array::validity::Validity;
use vortex::array::vtable::VTable;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::buffer::ByteBuffer;
use vortex::encodings::bytebool::ByteBool;
use vortex::encodings::elias_fano::{EliasFano, EliasFanoArrayExt as _};
use vortex::encodings::fastlanes::{
    BitPacked, BitPackedArrayExt as _, Delta, DeltaArrayExt as _, FoR, FoRArrayExt as _, RLE,
};
use vortex::encodings::fsst::FSST;
use vortex::encodings::sequence::Sequence;
use vortex::encodings::sparse::{Sparse, SparseExt as _};
use vortex::encodings::zigzag::ZigZag;
use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

use super::decoded_onpair::{DecodedDictRepr, DecodedOnPairKey};
use super::provenance::{SegmentIdentity, buffer_segment_identity, buffer_storage_origin};
use crate::storage::file_cache::{FlatDict, NullableFlatDict};

/// Maximum Vortex array tree nodes inspected when building a [`DecodedOnPairKey`].
const MAX_ONPAIR_KEY_NODES: usize = 64;

/// Maximum host buffer handles hashed by one [`DecodedOnPairKey`].
const MAX_ONPAIR_KEY_BUFFERS: usize = 32;

/// Zero-allocation adapter streaming `fmt::Write` and `hash::Hasher` bytes
/// directly into a stack-allocated [`blake3::Hasher`] while tracking the exact
/// byte count for unambiguous length-prefixed framing.
struct Blake3WriteHasher<'a> {
    /// Target BLAKE3 hasher receiving streamed bytes.
    hasher: &'a mut blake3::Hasher,
    /// Cumulative byte count written through this adapter.
    bytes_written: usize,
}

impl<'a> Blake3WriteHasher<'a> {
    /// Creates a new zero-allocation framing adapter over `hasher`.
    #[inline]
    fn new(hasher: &'a mut blake3::Hasher) -> Self {
        Self {
            hasher,
            bytes_written: 0,
        }
    }

    /// Finalizes the current framed section by hashing its exact byte count
    /// followed by `trailing_tag`.
    #[inline]
    fn finish_frame(self, trailing_tag: &[u8]) {
        self.hasher
            .update(&(self.bytes_written as u64).to_le_bytes());
        self.hasher.update(trailing_tag);
    }
}

impl std::fmt::Write for Blake3WriteHasher<'_> {
    /// Streams formatted UTF-8 bytes directly into the underlying BLAKE3 hasher.
    #[inline]
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        self.hasher.update(bytes);
        self.bytes_written = self.bytes_written.saturating_add(bytes.len());
        Ok(())
    }
}

impl std::hash::Hasher for Blake3WriteHasher<'_> {
    /// Unused by BLAKE3 streaming; final digest is read directly from `blake3::Hasher`.
    #[inline]
    fn finish(&self) -> u64 {
        0
    }

    /// Streams raw hashed bytes directly into the underlying BLAKE3 hasher.
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
        self.bytes_written = self.bytes_written.saturating_add(bytes.len());
    }
}

/// Display adapter forwarding [`VortexArrayRef::metadata_fmt`] into `write!`.
struct NodeMetaDisplay<'a>(&'a VortexArrayRef);

impl std::fmt::Display for NodeMetaDisplay<'_> {
    /// Formats the wrapped Vortex array's encoding metadata into `f`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.metadata_fmt(f)
    }
}

/// Hashes one host [`ByteBuffer`] into `hasher` and increments `buf_count`.
///
/// When `buf` is non-empty and carries warehouse [`StorageOrigin`] provenance,
/// hashes only its 48-byte `(path_hash, file_offset, len)` identity in O(1)
/// without scanning raw buffer bytes. When `require_origin` is `true`, any
/// non-empty buffer lacking [`StorageOrigin`] returns `false` so origin-free
/// dictionaries bypass caching and preserve structural tenant isolation.
/// Otherwise falls back to length-framed BLAKE3 content hashing over
/// `buf.as_slice()`.
///
/// Returns `false` if `buf_count` has reached [`MAX_ONPAIR_KEY_BUFFERS`].
#[inline]
fn hash_host_buffer(
    buf: &ByteBuffer,
    hasher: &mut blake3::Hasher,
    buf_count: &mut usize,
    require_origin: bool,
) -> bool {
    if *buf_count >= MAX_ONPAIR_KEY_BUFFERS {
        return false;
    }
    *buf_count += 1;
    if !buf.is_empty()
        && let Some((path_hash, file_offset)) = buffer_storage_origin(buf)
    {
        hasher.update(b"\x1dori:");
        hasher.update(&path_hash);
        hasher.update(&file_offset.to_le_bytes());
        hasher.update(&(buf.len() as u64).to_le_bytes());
    } else if require_origin && !buf.is_empty() {
        return false;
    } else {
        hasher.update(b"\x1dbuf:");
        hasher.update(&(buf.len() as u64).to_le_bytes());
        hasher.update(buf.as_slice());
    }
    true
}

/// Hashes one host-resident [`BufferHandle`] without allocating, returning
/// `false` if the buffer is non-host, lacks required [`StorageOrigin`], or
/// `buf_count` exceeds the cap.
#[inline]
fn hash_buffer_handle(
    handle: &BufferHandle,
    hasher: &mut blake3::Hasher,
    buf_count: &mut usize,
    require_origin: bool,
) -> bool {
    let Some(host) = handle.as_host_opt() else {
        return false;
    };
    hash_host_buffer(host, hasher, buf_count, require_origin)
}

/// Streams a single length-delimited metadata frame into `hasher` via
/// [`Blake3WriteHasher`].
fn write_meta_frame(hasher: &mut blake3::Hasher, args: std::fmt::Arguments<'_>) {
    let mut w = Blake3WriteHasher::new(hasher);
    let _ = w.write_fmt(args);
    w.finish_frame(b"\x1cmeta");
}

/// Hashes a [`BitPacked`] node's offset, patch metadata, and packed buffer.
fn hash_bitpacked_node(
    node: &VortexArrayRef,
    bp: &vortex::array::ArrayView<'_, BitPacked>,
    hasher: &mut blake3::Hasher,
    buf_count: &mut usize,
    require_origin: bool,
) -> bool {
    let mut w = Blake3WriteHasher::new(hasher);
    let _ = write!(
        w,
        "\x1fbp:off={},meta={}",
        bp.offset(),
        NodeMetaDisplay(node)
    );
    if let Some(patches) = bp.patches() {
        let _ = write!(
            w,
            ",patches=(off={},len={},chunk_off={:?})",
            patches.offset(),
            patches.array_len(),
            patches.offset_within_chunk(),
        );
    }
    w.finish_frame(b"\x1cmeta");
    hash_buffer_handle(bp.packed(), hasher, buf_count, require_origin)
}

/// Hashes an [`FSST`] node's symbol table, symbol lengths, and codes buffer.
fn hash_fsst_node(
    node: &VortexArrayRef,
    fsst: &vortex::array::ArrayView<'_, FSST>,
    hasher: &mut blake3::Hasher,
    buf_count: &mut usize,
    require_origin: bool,
) -> bool {
    write_meta_frame(
        hasher,
        format_args!(
            "\x1ffsst:nsym={},meta={}",
            fsst.n_symbols(),
            NodeMetaDisplay(node)
        ),
    );
    hasher.update(b"\x1dsym:");
    for sym in fsst.symbols() {
        hasher.update(&sym.to_u64().to_le_bytes());
    }
    hasher.update(b"\x1dsymlen:");
    hasher.update(fsst.symbol_lengths());
    hash_buffer_handle(fsst.codes_bytes_handle(), hasher, buf_count, require_origin)
}

/// Hashes audited encodings that own one or more host payload buffers,
/// returning `Some(ok)` when `node` matches a buffered encoding or `None`
/// otherwise.
fn hash_buffered_audited_node(
    node: &VortexArrayRef,
    hasher: &mut blake3::Hasher,
    buf_count: &mut usize,
    require_origin: bool,
) -> Option<bool> {
    if let Some(onpair) = node.as_opt::<OnPair>() {
        write_meta_frame(hasher, format_args!("\x1fonpair:{}", NodeMetaDisplay(node)));
        return Some(hash_host_buffer(
            onpair.dict_bytes(),
            hasher,
            buf_count,
            require_origin,
        ));
    }
    if let Some(prim) = node.as_opt::<Primitive>() {
        write_meta_frame(hasher, format_args!("\x1fprim:{:?}", prim.ptype()));
        return Some(hash_buffer_handle(
            prim.buffer_handle(),
            hasher,
            buf_count,
            require_origin,
        ));
    }
    if let Some(bp) = node.as_opt::<BitPacked>() {
        return Some(hash_bitpacked_node(
            node,
            &bp,
            hasher,
            buf_count,
            require_origin,
        ));
    }
    if let Some(bool_arr) = node.as_opt::<Bool>() {
        let handle = <Bool as VTable>::buffer(bool_arr, 0);
        let Some(host) = handle.as_host_opt() else {
            return Some(false);
        };
        let bit_view = bool_arr.bit_buffer_view();
        write_meta_frame(
            hasher,
            format_args!(
                "\x1fbool:off={},meta={}",
                bit_view.offset(),
                NodeMetaDisplay(node),
            ),
        );
        return Some(hash_host_buffer(host, hasher, buf_count, require_origin));
    }
    if let Some(bytebool) = node.as_opt::<ByteBool>() {
        write_meta_frame(
            hasher,
            format_args!("\x1fbytebool:meta={}", NodeMetaDisplay(node)),
        );
        return Some(hash_buffer_handle(
            bytebool.buffer(),
            hasher,
            buf_count,
            require_origin,
        ));
    }
    if let Some(fsst) = node.as_opt::<FSST>() {
        return Some(hash_fsst_node(
            node,
            &fsst,
            hasher,
            buf_count,
            require_origin,
        ));
    }
    if let Some(varbin) = node.as_opt::<VarBin>() {
        write_meta_frame(
            hasher,
            format_args!("\x1fvarbin:meta={}", NodeMetaDisplay(node)),
        );
        return Some(hash_buffer_handle(
            varbin.bytes_handle(),
            hasher,
            buf_count,
            require_origin,
        ));
    }
    if matches!(node.encoding_id().as_ref(), "vortex.zstd" | "vortex.pco") {
        write_meta_frame(
            hasher,
            format_args!(
                "\x1f{}:nbuf={},meta={}",
                node.encoding_id().as_ref(),
                node.nbuffers(),
                NodeMetaDisplay(node),
            ),
        );
        for handle in node.buffer_handles() {
            if !hash_buffer_handle(&handle, hasher, buf_count, require_origin) {
                return Some(false);
            }
        }
        return Some(true);
    }
    None
}

/// Hashes audited encodings that carry zero owned payload buffers (`nbuffers() == 0`),
/// returning `true` when `node` matches an audited bufferless encoding.
fn hash_bufferless_audited_node(node: &VortexArrayRef, hasher: &mut blake3::Hasher) -> bool {
    if node.nbuffers() != 0 {
        return false;
    }
    if let Some(for_arr) = node.as_opt::<FoR>() {
        write_meta_frame(
            hasher,
            format_args!(
                "\x1ffor:off={},refs={:?},meta={}",
                for_arr.offset(),
                for_arr.references(),
                NodeMetaDisplay(node),
            ),
        );
    } else if let Some(delta) = node.as_opt::<Delta>() {
        write_meta_frame(
            hasher,
            format_args!(
                "\x1fdelta:off={},meta={}",
                delta.offset(),
                NodeMetaDisplay(node)
            ),
        );
    } else if node.as_opt::<RLE>().is_some() {
        write_meta_frame(
            hasher,
            format_args!("\x1frle:meta={}", NodeMetaDisplay(node)),
        );
    } else if let Some(runend) = node.as_opt::<RunEnd>() {
        write_meta_frame(
            hasher,
            format_args!(
                "\x1frunend:off={},meta={}",
                runend.offset(),
                NodeMetaDisplay(node)
            ),
        );
    } else if let Some(dict) = node.as_opt::<Dict>() {
        write_meta_frame(
            hasher,
            format_args!(
                "\x1fdict:all_ref={},meta={}",
                dict.has_all_values_referenced(),
                NodeMetaDisplay(node),
            ),
        );
    } else if let Some(sparse) = node.as_opt::<Sparse>() {
        let patches = sparse.patches();
        write_meta_frame(
            hasher,
            format_args!(
                "\x1fsparse:fill={:?},off={},len={},chunk_off={:?},meta={}",
                sparse.fill_scalar(),
                patches.offset(),
                patches.array_len(),
                patches.offset_within_chunk(),
                NodeMetaDisplay(node),
            ),
        );
    } else if node.as_opt::<Sequence>().is_some() {
        write_meta_frame(
            hasher,
            format_args!("\x1fseq:meta={}", NodeMetaDisplay(node)),
        );
    } else if node.as_opt::<ZigZag>().is_some() {
        write_meta_frame(
            hasher,
            format_args!("\x1fzigzag:meta={}", NodeMetaDisplay(node)),
        );
    } else if let Some(ef) = node.as_opt::<EliasFano>() {
        write_meta_frame(
            hasher,
            format_args!(
                "\x1fef:low={},meta={}",
                ef.lower_bits(),
                NodeMetaDisplay(node)
            ),
        );
    } else if let Some(constant) = node.as_opt::<Constant>() {
        write_meta_frame(hasher, format_args!("\x1fconst:{:?}", constant.scalar()));
    } else if node.as_opt::<Masked>().is_some() {
        write_meta_frame(
            hasher,
            format_args!("\x1fmasked:meta={}", NodeMetaDisplay(node)),
        );
    } else if node.encoding_id().as_ref() == "vortex.shared" {
        write_meta_frame(hasher, format_args!("\x1fshared"));
    } else if let Some(slice) = node.as_opt::<Slice>() {
        write_meta_frame(hasher, format_args!("\x1fslice:{:?}", slice.slice_range()));
    } else {
        return false;
    }
    true
}

/// Hashes explicit semantic metadata and host buffer bytes (zero-allocation)
/// for every audited Vortex encoding allowed inside a cached dictionary
/// subtree (including `vortex.pco` and `vortex.zstd`), returning `false`
/// (fail-closed) for any unknown, non-host, or origin-free (when
/// `require_origin` is `true`) encoding.
fn hash_audited_node_metadata_and_buffers(
    node: &VortexArrayRef,
    hasher: &mut blake3::Hasher,
    buf_count: &mut usize,
    require_origin: bool,
) -> bool {
    if let Some(ok) = hash_buffered_audited_node(node, hasher, buf_count, require_origin) {
        return ok;
    }
    hash_bufferless_audited_node(node, hasher)
}

/// Recursively hashes a Vortex child subtree's canonical structure, complete
/// [`vortex::dtype::DType`], audited encoding metadata, and exact host buffer
/// bytes (or O(1) [`StorageOrigin`] provenance) into `hasher` with zero heap
/// allocations.
///
/// Returns `false` if any node is unaudited, any buffer is non-host, any
/// non-empty payload buffer lacks [`StorageOrigin`] when `require_origin` is
/// `true`, or the bounded node/buffer cap is exceeded.
fn hash_audited_subtree(
    node: &VortexArrayRef,
    hasher: &mut blake3::Hasher,
    node_count: &mut usize,
    buf_count: &mut usize,
    require_origin: bool,
) -> bool {
    if *node_count >= MAX_ONPAIR_KEY_NODES {
        return false;
    }
    *node_count += 1;

    let id = node.encoding_id();
    let id_bytes = id.as_ref().as_bytes();
    let mut slot_mask = 0u32;
    let slots = node.slots();
    for (i, slot) in slots.iter().enumerate() {
        if i < 32 && slot.is_some() {
            slot_mask |= 1u32 << i;
        }
    }
    hasher.update(b"\x1enode:");
    hasher.update(&(id_bytes.len() as u64).to_le_bytes());
    hasher.update(id_bytes);
    hasher.update(&(node.len() as u64).to_le_bytes());
    hasher.update(b"\x1ddtype:");
    {
        let mut w = Blake3WriteHasher::new(hasher);
        node.dtype().hash(&mut w);
        w.finish_frame(b"\x1cdtype");
    }
    hasher.update(&(slots.len() as u64).to_le_bytes());
    hasher.update(&slot_mask.to_le_bytes());
    hasher.update(&(node.nbuffers() as u64).to_le_bytes());

    if !hash_audited_node_metadata_and_buffers(node, hasher, buf_count, require_origin) {
        return false;
    }

    for child in slots.iter().flatten() {
        if !hash_audited_subtree(child, hasher, node_count, buf_count, require_origin) {
            return false;
        }
    }
    true
}

/// Computes a zero-allocation 32-byte BLAKE3 digest from an [`OnPair`] array.
///
/// When `include_decoded_fields` is `false` (for [`DecodedDictRepr::Compressed`]),
/// traverses only the children read by [`CompressedOnPairDict::try_new`]
/// (`dict_bytes`, `dict_offsets`, `codes`, `codes_offsets`, and optional
/// `validity`), skipping unused `uncompressed_lengths` (slot 3).
///
/// When `include_decoded_fields` is `true` (for [`DecodedDictRepr::Decoded`]),
/// additionally hashes the source [`vortex::dtype::DType`] (`Utf8` vs `Binary`
/// and nullability) and `uncompressed_lengths` (slot 3), and enforces
/// `require_origin = true` on every non-empty payload buffer for strict
/// structural tenant isolation.
fn extract_onpair_digest(
    source: &VortexArrayRef,
    include_decoded_fields: bool,
    require_origin: bool,
) -> Option<[u8; 32]> {
    let onpair = source.as_opt::<OnPair>()?;
    let (validity_tag, validity_child) = match onpair.array().validity().ok()? {
        Validity::NonNullable => (0u8, None),
        Validity::AllValid => (1u8, None),
        Validity::AllInvalid => (2u8, None),
        Validity::Array(arr) => (3u8, Some(arr)),
    };

    let mut hasher = blake3::Hasher::new();
    if include_decoded_fields {
        hasher.update(b"wyrd.decoded_dict_onpair.v1\0");
        hasher.update(b"\x1ddtype:");
        {
            let mut w = Blake3WriteHasher::new(&mut hasher);
            onpair.dtype().hash(&mut w);
            w.finish_frame(b"\x1cdtype");
        }
    } else {
        hasher.update(b"wyrd.decoded_onpair.v2\0");
    }
    hasher.update(&(onpair.len() as u64).to_le_bytes());
    hasher.update(&[validity_tag]);

    let mut node_count = 1usize;
    let mut buf_count = 0usize;

    if !hash_host_buffer(
        onpair.dict_bytes(),
        &mut hasher,
        &mut buf_count,
        require_origin,
    ) {
        return None;
    }

    hasher.update(b"\x1ddict_offsets\0");
    if !hash_audited_subtree(
        onpair.dict_offsets(),
        &mut hasher,
        &mut node_count,
        &mut buf_count,
        require_origin,
    ) {
        return None;
    }
    hasher.update(b"\x1dcodes\0");
    if !hash_audited_subtree(
        onpair.codes(),
        &mut hasher,
        &mut node_count,
        &mut buf_count,
        require_origin,
    ) {
        return None;
    }
    hasher.update(b"\x1dcodes_offsets\0");
    if !hash_audited_subtree(
        onpair.codes_offsets(),
        &mut hasher,
        &mut node_count,
        &mut buf_count,
        require_origin,
    ) {
        return None;
    }
    if include_decoded_fields {
        hasher.update(b"\x1duncompressed_lengths\0");
        if !hash_audited_subtree(
            onpair.uncompressed_lengths(),
            &mut hasher,
            &mut node_count,
            &mut buf_count,
            require_origin,
        ) {
            return None;
        }
    }
    if let Some(validity_arr) = &validity_child {
        hasher.update(b"\x1dvalidity\0");
        if !hash_audited_subtree(
            validity_arr,
            &mut hasher,
            &mut node_count,
            &mut buf_count,
            require_origin,
        ) {
            return None;
        }
    }

    Some(*hasher.finalize().as_bytes())
}

/// Built flat dictionary classification from a decoded [`VarBinViewArray`].
pub(super) enum BuiltVarBinFlatDict {
    /// All dictionary entries are non-null.
    AllValid(FlatDict),
    /// At least one dictionary entry is NULL; carries compact validity bitmask.
    Nullable(NullableFlatDict),
}

/// Internal outcome for building a [`FlatDict`] from a decoded
/// [`VarBinViewArray`], distinguishing nullable dictionaries and `u32::MAX`
/// overflow fallbacks from fatal decode errors.
pub(super) enum FlatDictBuildErr {
    /// Dictionary contains NULL entries and was built as a [`NullableFlatDict`].
    Nullable(NullableFlatDict),
    /// Dictionary exceeds `u32::MAX` byte offsets; caller falls back cleanly to
    /// `DecodedDictBacking::VarBinView`.
    Fallback(VarBinViewArray),
    /// Fatal decoding error.
    Error(DataFusionError),
}

/// Builds a contiguous [`FlatDict`] (or [`NullableFlatDict`] when NULLs are
/// present) from a decoded [`VarBinViewArray`] when total byte length fits in
/// `u32`.
///
/// Returns `Ok(None)` if total byte length exceeds `u32::MAX` so callers fall
/// back cleanly to `DecodedDictBacking::VarBinView`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading validity fails.
pub(super) fn build_flat_dict_from_varbinview(
    array: &VarBinViewArray,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<BuiltVarBinFlatDict>> {
    let n = array.len();
    let mask = array
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(n, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let all_valid = mask.all_true();
    let mut offsets = Vec::with_capacity(n.saturating_add(1));
    offsets.push(0_u32);
    let mut bytes = Vec::new();
    let mut is_sorted = all_valid;
    let mut empty_code = None;
    let mut prev_start = 0_usize;
    let mut prev_end = 0_usize;
    for idx in 0..n {
        if !all_valid && !mask.value(idx) {
            let cur_end = bytes.len();
            let Ok(offset) = u32::try_from(cur_end) else {
                return Ok(None);
            };
            offsets.push(offset);
            prev_start = cur_end;
            prev_end = cur_end;
            continue;
        }
        let slice = array.bytes_at(idx);
        if idx > 0 && is_sorted && bytes[prev_start..prev_end] >= *slice.as_slice() {
            is_sorted = false;
        }
        if slice.is_empty() && empty_code.is_none() {
            empty_code = u32::try_from(idx).ok();
        }
        prev_start = bytes.len();
        bytes.extend_from_slice(slice.as_slice());
        prev_end = bytes.len();
        let Ok(offset) = u32::try_from(prev_end) else {
            return Ok(None);
        };
        offsets.push(offset);
    }
    let flat = FlatDict {
        offsets: vortex::buffer::Buffer::<u32>::from(offsets),
        bytes,
        is_sorted,
        empty_code,
        is_binary: matches!(array.dtype(), DType::Binary(_)),
    };
    if all_valid {
        Ok(Some(BuiltVarBinFlatDict::AllValid(flat)))
    } else {
        Ok(Some(BuiltVarBinFlatDict::Nullable(NullableFlatDict {
            flat,
            validity: Some(mask.to_bit_buffer()),
        })))
    }
}

/// Collects stable `(DataTenantId, ObjectIdentity, SegmentId, rel_offset, len)`
/// buffer identities across `node`'s host buffers without formatting encoding
/// metadata or excluding `Pco`/`Zstd` encodings.
///
/// Returns `None` if any non-empty host buffer lacks a [`SegmentIdentity`],
/// if any buffer is non-host, or if the bounded node/buffer cap is exceeded.
fn collect_stable_segment_identities(
    node: &VortexArrayRef,
    hasher: &mut blake3::Hasher,
    primary: &mut Option<SegmentIdentity>,
    node_count: &mut usize,
    buf_count: &mut usize,
) -> bool {
    if *node_count >= MAX_ONPAIR_KEY_NODES {
        return false;
    }
    *node_count += 1;
    for handle in node.buffer_handles() {
        let Some(host) = handle.as_host_opt() else {
            return false;
        };
        if *buf_count >= MAX_ONPAIR_KEY_BUFFERS {
            return false;
        }
        *buf_count += 1;
        if host.is_empty() {
            continue;
        }
        let Some((identity, rel_offset)) = buffer_segment_identity(host) else {
            return false;
        };
        if let Some(first) = *primary {
            if first.tenant_id != identity.tenant_id {
                return false;
            }
        } else {
            *primary = Some(identity);
        }
        hasher.update(b"\x1dseg:");
        hasher.update(identity.tenant_id.as_uuid().as_bytes());
        hasher.update(&identity.object.to_bytes());
        hasher.update(&identity.segment_id.to_le_bytes());
        hasher.update(&rel_offset.to_le_bytes());
        hasher.update(&(host.len() as u64).to_le_bytes());
    }
    for child in node.slots().iter().flatten() {
        if !collect_stable_segment_identities(child, hasher, primary, node_count, buf_count) {
            return false;
        }
    }
    true
}

/// Derives a [`DecodedOnPairKey`] directly from stable warehouse
/// `(DataTenantId, ObjectIdentity, SegmentId)` provenance without recursive
/// array-tree metadata formatting or encoding allow-list rejections.
///
/// Works uniformly for `OnPair`, `FSST`, `Zstd`, `Pco`, and any Layer-1
/// unwrapped dictionary encoding carrying [`SegmentIdentity`].
pub(super) fn extract_stable_segment_dict_key(
    source: &VortexArrayRef,
    repr: DecodedDictRepr,
) -> Option<(DecodedOnPairKey, SegmentIdentity)> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"wyrd.stable_seg_dict.v1\0");
    hasher.update(&[repr as u8]);
    let enc_id = source.encoding_id();
    hasher.update(&(enc_id.as_ref().len() as u64).to_le_bytes());
    hasher.update(enc_id.as_ref().as_bytes());
    hasher.update(&(source.len() as u64).to_le_bytes());
    hasher.update(b"\x1ddtype:");
    {
        let mut w = Blake3WriteHasher::new(&mut hasher);
        source.dtype().hash(&mut w);
        w.finish_frame(b"\x1cdtype");
    }
    let mut primary = None;
    let mut node_count = 0_usize;
    let mut buf_count = 0_usize;
    if !collect_stable_segment_identities(
        source,
        &mut hasher,
        &mut primary,
        &mut node_count,
        &mut buf_count,
    ) {
        return None;
    }
    let identity = primary?;
    Some((
        DecodedOnPairKey {
            digest: *hasher.finalize().as_bytes(),
            repr,
        },
        identity,
    ))
}

/// Computes a [`DecodedOnPairKey`] for an [`OnPair`] array in
/// [`DecodedDictRepr::Compressed`] representation.
pub(super) fn extract_onpair_key(source: &VortexArrayRef) -> Option<DecodedOnPairKey> {
    if let Some((key, _)) = extract_stable_segment_dict_key(source, DecodedDictRepr::Compressed) {
        return Some(key);
    }
    let digest = extract_onpair_digest(source, false, false)?;
    Some(DecodedOnPairKey {
        digest,
        repr: DecodedDictRepr::Compressed,
    })
}

/// Computes a [`DecodedOnPairKey`] for a compressed string dictionary array
/// (`OnPair`, `FSST`, `Zstd`, `Pco`, or any segment-identified Layer-1
/// unwrapped encoding) in [`DecodedDictRepr::Decoded`] representation.
///
/// Prefers O(1) stable `(DataTenantId, ObjectIdentity, SegmentId)` keying when
/// present; falls back to [`StorageOrigin`] provenance for synthetic test
/// arrays (returning `None` for origin-free arrays so distinct tenants can
/// never alias a cache entry).
pub(super) fn extract_decoded_dict_key(source: &VortexArrayRef) -> Option<DecodedOnPairKey> {
    if let Some((key, _)) = extract_stable_segment_dict_key(source, DecodedDictRepr::Decoded) {
        return Some(key);
    }
    if source.as_opt::<OnPair>().is_some() {
        let digest = extract_onpair_digest(source, true, true)?;
        return Some(DecodedOnPairKey {
            digest,
            repr: DecodedDictRepr::Decoded,
        });
    }
    if source.as_opt::<FSST>().is_some()
        || matches!(source.encoding_id().as_ref(), "vortex.zstd" | "vortex.pco")
    {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"wyrd.decoded_dict_encoded.v1\0");
        let mut node_count = 0usize;
        let mut buf_count = 0usize;
        if !hash_audited_subtree(source, &mut hasher, &mut node_count, &mut buf_count, true) {
            return None;
        }
        return Some(DecodedOnPairKey {
            digest: *hasher.finalize().as_bytes(),
            repr: DecodedDictRepr::Decoded,
        });
    }
    None
}
