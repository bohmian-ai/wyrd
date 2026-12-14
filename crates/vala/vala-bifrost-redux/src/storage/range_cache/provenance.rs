//! Warehouse storage provenance and tenant-scoped segment identity attached to host [`ByteBuffer`]s.

use std::sync::Arc;

use bytes::Bytes;
use vortex::buffer::ByteBuffer;
use wyrd_spec::DataTenantId;

use super::{ChargedSegmentBacking, SharedChargedSegment};
use crate::storage::file_cache::{ChargedEntry, ObjectIdentity, UnwrappedSegment};

/// Immutable warehouse storage provenance for a host [`ByteBuffer`] backing
/// allocation.
///
/// Captures the BLAKE3 hash of the warehouse object path, the byte offset of
/// the backing allocation's start within that object, and the backing
/// allocation's base address and byte length so zero-copy sub-slices can derive
/// their exact `(path_hash, file_offset)` in O(1) via [`buffer_storage_origin`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StorageOrigin {
    /// BLAKE3 digest of the immutable warehouse object path.
    pub(crate) path_hash: [u8; 32],
    /// Byte offset of `base_ptr` within the warehouse object.
    pub(crate) file_offset: u64,
    /// Starting memory address of the underlying backing slice.
    pub(crate) base_ptr: usize,
    /// Byte length of the underlying backing slice.
    pub(crate) base_len: usize,
}

/// Stable tenant-scoped identity of one immutable warehouse Vortex segment.
///
/// Keying decoded dictionaries and segments by `(tenant_id, object, segment_id)`
/// avoids recursive array-tree hashing and enables caching of any Layer-1
/// unwrapped encoding (including `Pco`, `Zstd`, `FSST`, and `OnPair`) with
/// strict tenant isolation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SegmentIdentity {
    /// Owning tenant isolating every cache lookup.
    pub(crate) tenant_id: DataTenantId,
    /// Immutable warehouse object identity (32-byte BLAKE3 digest).
    pub(crate) object: ObjectIdentity,
    /// Vortex segment identifier within `object`.
    pub(crate) segment_id: u32,
}

/// Underlying byte storage held by a [`SegmentExternalOwner`].
enum SegmentExternalBacking {
    /// Shared bytes served from [`RangeCache`].
    Bytes(Bytes),
    /// Host buffer returned by an uncached, coalesced, or bulk Vortex read.
    ByteBuffer(ByteBuffer),
    /// Borrower-pinned Layer-1 post-Zstd-unwrap segment entry from
    /// [`ImmutableFileCache`], keeping its [`MetadataReservation`] alive until
    /// the last borrower drops even after LRU eviction.
    ChargedUnwrapped(Arc<ChargedEntry<UnwrappedSegment>>),
}

/// External [`ByteBuffer`] owner pairing immutable segment bytes with their
/// warehouse [`StorageOrigin`] and optional stable [`SegmentIdentity`].
///
/// Attached via [`ByteBuffer::from_external_owner`] so zero-copy clones,
/// slices, and typed Vortex buffer conversions preserve exact storage
/// provenance without copying or pinning extra metadata tables.
pub(crate) struct SegmentExternalOwner {
    /// Backing byte storage kept alive for the lifetime of the [`ByteBuffer`].
    backing: SegmentExternalBacking,
    /// Immutable warehouse provenance of `backing`.
    pub(super) origin: StorageOrigin,
    /// Optional stable `(DataTenantId, ObjectIdentity, SegmentId)` identity
    /// for O(1) cache keying without recursive array-tree hashing.
    identity: Option<SegmentIdentity>,
}

/// Walks through nested [`SegmentExternalOwner`] wrappers on `buf` to locate an
/// underlying [`SharedChargedSegment`] staged by [`RangeCache::prepare_segment_read`].
pub(super) fn find_charged_segment_backing(
    mut buf: &ByteBuffer,
) -> Option<&Arc<ChargedSegmentBacking>> {
    for _ in 0..16 {
        if let Some(shared) = buf.external_owner::<SharedChargedSegment>() {
            return Some(&shared.0);
        }
        let seg_owner = buf.external_owner::<SegmentExternalOwner>()?;
        match &seg_owner.backing {
            SegmentExternalBacking::ByteBuffer(inner) => buf = inner,
            SegmentExternalBacking::Bytes(_) | SegmentExternalBacking::ChargedUnwrapped(_) => {
                return None;
            }
        }
    }
    None
}

impl SegmentExternalOwner {
    /// Wraps a cached [`Bytes`] segment with its warehouse [`StorageOrigin`].
    #[must_use]
    pub(crate) const fn from_bytes(bytes: Bytes, origin: StorageOrigin) -> Self {
        Self {
            backing: SegmentExternalBacking::Bytes(bytes),
            origin,
            identity: None,
        }
    }

    /// Wraps a cached [`Bytes`] segment with its warehouse [`StorageOrigin`]
    /// and stable [`SegmentIdentity`].
    #[must_use]
    pub(crate) const fn from_bytes_with_identity(
        bytes: Bytes,
        origin: StorageOrigin,
        identity: SegmentIdentity,
    ) -> Self {
        Self {
            backing: SegmentExternalBacking::Bytes(bytes),
            origin,
            identity: Some(identity),
        }
    }

    /// Wraps a host [`ByteBuffer`] read with its warehouse [`StorageOrigin`],
    /// preserving any nested [`SharedChargedSegment`] owner for zero-copy
    /// [`RangeCache`] adoption with full backing-allocation accounting.
    #[must_use]
    pub(crate) fn from_byte_buffer(buffer: ByteBuffer, origin: StorageOrigin) -> Self {
        Self {
            backing: SegmentExternalBacking::ByteBuffer(buffer),
            origin,
            identity: None,
        }
    }

    /// Wraps a host [`ByteBuffer`] with its warehouse [`StorageOrigin`] and
    /// stable [`SegmentIdentity`], preserving any nested [`SharedChargedSegment`]
    /// owner for zero-copy [`RangeCache`] adoption.
    #[must_use]
    pub(crate) fn from_byte_buffer_with_identity(
        buffer: ByteBuffer,
        origin: StorageOrigin,
        identity: SegmentIdentity,
    ) -> Self {
        Self {
            backing: SegmentExternalBacking::ByteBuffer(buffer),
            origin,
            identity: Some(identity),
        }
    }

    /// Wraps a borrower-pinned [`ChargedEntry<UnwrappedSegment>`] with its
    /// warehouse [`StorageOrigin`] and stable [`SegmentIdentity`], retaining
    /// the cache entry's [`MetadataReservation`] until the last `ByteBuffer`
    /// view drops even after LRU eviction.
    #[must_use]
    pub(crate) const fn from_charged_unwrapped(
        entry: Arc<ChargedEntry<UnwrappedSegment>>,
        origin: StorageOrigin,
        identity: SegmentIdentity,
    ) -> Self {
        Self {
            backing: SegmentExternalBacking::ChargedUnwrapped(entry),
            origin,
            identity: Some(identity),
        }
    }

    /// Attaches canonical warehouse [`SegmentIdentity`] to `buffer` in O(1)
    /// without copying bytes, preserving any existing [`StorageOrigin`] and any
    /// underlying reservation owner already attached to `buffer`.
    #[must_use]
    pub(crate) fn tag_buffer(
        buffer: ByteBuffer,
        identity: SegmentIdentity,
        fallback_path_hash: [u8; 32],
    ) -> ByteBuffer {
        if let Some((existing, _)) = buffer_segment_identity(&buffer)
            && existing == identity
        {
            return buffer;
        }
        let align = buffer.alignment();
        let origin = if let Some((path_hash, file_offset)) = buffer_storage_origin(&buffer) {
            StorageOrigin {
                path_hash,
                file_offset,
                base_ptr: buffer.as_ptr().addr(),
                base_len: buffer.len(),
            }
        } else {
            StorageOrigin {
                path_hash: fallback_path_hash,
                file_offset: 0,
                base_ptr: buffer.as_ptr().addr(),
                base_len: buffer.len(),
            }
        };
        ByteBuffer::from_external_owner(
            Self::from_byte_buffer_with_identity(buffer, origin, identity),
            align,
        )
    }
}

impl AsRef<[u8]> for SegmentExternalOwner {
    /// Borrows the immutable backing segment bytes without copying while
    /// preserving the owner allocation and storage provenance.
    fn as_ref(&self) -> &[u8] {
        match &self.backing {
            SegmentExternalBacking::Bytes(bytes) => bytes.as_ref(),
            SegmentExternalBacking::ByteBuffer(buffer) => buffer.as_slice(),
            SegmentExternalBacking::ChargedUnwrapped(entry) => entry.value().bytes.as_slice(),
        }
    }
}

/// Resolved warehouse provenance `(path_hash, file_offset)` for one host
/// buffer slice.
pub(crate) type SegmentOrigin = ([u8; 32], u64);

/// Derives the exact `(SegmentIdentity, relative_offset)` of `buf` in O(1)
/// when `buf` is backed by a [`SegmentExternalOwner`] carrying a
/// [`SegmentIdentity`].
#[must_use]
pub(crate) fn buffer_segment_identity(buf: &ByteBuffer) -> Option<(SegmentIdentity, u64)> {
    let owner = buf.external_owner::<SegmentExternalOwner>()?;
    let identity = owner.identity?;
    let rel = buf.as_ptr().addr().checked_sub(owner.origin.base_ptr)?;
    if rel.checked_add(buf.len())? > owner.origin.base_len {
        return None;
    }
    Some((identity, u64::try_from(rel).ok()?))
}

/// Derives the exact `(path_hash, file_offset)` of `buf` in O(1) when `buf` is
/// backed by a [`SegmentExternalOwner`].
///
/// Returns `None` when `buf` has no [`SegmentExternalOwner`] backing (for
/// example synthetic buffers or buffers copied for realignment) or when `buf`'s
/// address range falls outside the owner's recorded `[base_ptr, base_ptr + base_len]`
/// span.
#[must_use]
pub(crate) fn buffer_storage_origin(buf: &ByteBuffer) -> Option<SegmentOrigin> {
    let owner = buf.external_owner::<SegmentExternalOwner>()?;
    let rel = buf.as_ptr().addr().checked_sub(owner.origin.base_ptr)?;
    if rel.checked_add(buf.len())? > owner.origin.base_len {
        return None;
    }
    let file_offset = owner
        .origin
        .file_offset
        .checked_add(u64::try_from(rel).ok()?)?;
    Some((owner.origin.path_hash, file_offset))
}
