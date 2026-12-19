//! Borrowed zero-copy view of scattered partition rows consumed by [`super::MergeTable`].

use super::super::agg_state::TypedScatterCol;
use super::super::key_layout::GroupKey;
use super::super::partitions::PartitionScatter;

/// Borrowed zero-copy view of one chunk's scattered rows.
#[derive(Clone, Copy)]
pub(crate) struct ScatteredSlice<'a, K: GroupKey> {
    /// Scattered group keys for this chunk.
    pub(crate) keys: &'a [K],
    /// Optional precomputed canonical 64-bit hashes aligned with [`Self::keys`]
    /// (`empty` when hashes are not carried).
    pub(crate) hashes: &'a [u64],
    /// Optional RLE run lengths aligned with [`Self::keys`].
    pub(crate) run_lens: &'a [u16],
    /// Optional SoA scatter columns (`empty` for zero-column / inline-payload plans).
    pub(crate) cols: &'a [TypedScatterCol],
}

impl<'a, K: GroupKey> ScatteredSlice<'a, K> {
    /// Borrows a [`PartitionScatter`] as a zero-copy [`ScatteredSlice`] without
    /// precomputed hashes.
    #[inline]
    pub(crate) fn from_scatter(sp: &'a PartitionScatter<K>) -> Self {
        Self {
            keys: &sp.keys,
            hashes: &[],
            run_lens: &sp.run_lens,
            cols: &sp.cols,
        }
    }
}
