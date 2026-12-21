//! Pass-1 code-count summary view consumed by [`super::DictGroupAccumulator`].

/// Borrowed Pass-1 dictionary code-frequency summary consumed by
/// [`super::DictGroupAccumulator`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct CodeCountsView<'a> {
    /// Per-code frequency array indexed by dictionary code.
    pub(crate) counts: &'a [u32],
    /// Non-zero touched dictionary codes (sorted/sparse order).
    pub(crate) touched: &'a [u32],
    /// Number of distinct live dictionary codes (`count > 0`).
    pub(crate) live_code_count: usize,
    /// Number of SQL `NULL` rows observed in the window.
    pub(crate) null_count: u64,
    /// Whether dense full-dictionary scanning should be used instead of `touched`.
    pub(crate) is_dense: bool,
}

#[cfg(test)]
impl<'a> CodeCountsView<'a> {
    /// Constructs a borrowed [`CodeCountsView`].
    #[inline]
    #[must_use]
    pub(crate) const fn new(
        counts: &'a [u32],
        touched: &'a [u32],
        live_code_count: usize,
        null_count: u64,
        is_dense: bool,
    ) -> Self {
        Self {
            counts,
            touched,
            live_code_count,
            null_count,
            is_dense,
        }
    }
}

impl CodeCountsView<'_> {
    /// Returns the per-code frequency slice.
    #[inline]
    #[must_use]
    pub(crate) const fn counts(&self) -> &[u32] {
        self.counts
    }

    /// Returns the touched code slice.
    #[inline]
    #[must_use]
    pub(crate) const fn touched(&self) -> &[u32] {
        self.touched
    }

    /// Returns the count of distinct live codes.
    #[inline]
    #[must_use]
    pub(crate) const fn live_code_count(&self) -> usize {
        self.live_code_count
    }

    /// Returns the SQL `NULL` row count.
    #[inline]
    #[must_use]
    pub(crate) const fn null_count(&self) -> u64 {
        self.null_count
    }

    /// Returns whether dense code iteration should be used.
    #[inline]
    #[must_use]
    pub(crate) const fn is_dense(&self) -> bool {
        self.is_dense
    }

    /// Returns the multiplicity recorded for dictionary `code`.
    #[inline]
    #[must_use]
    pub(crate) fn count_of(&self, code: u32) -> u64 {
        u64::from(self.counts.get(code as usize).copied().unwrap_or(0))
    }
}
