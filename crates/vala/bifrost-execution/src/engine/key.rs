//! String key images and packed dictionary code representatives over the shared
//! dictionary identity primitives.

use datafusion::error::{DataFusionError, Result as DataFusionResult};

/// Writes a single-string key image (`[fp_lo, fp_hi]` or `[fp_lo, fp_hi, flag]`)
/// into `out`, distinguishing SQL `NULL` (`[0, 0, 1]`) from `""` (`[fp(""), 0]`).
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] if `out.len()` is smaller than the
/// encoded image width.
#[inline]
pub(crate) fn write_str_image(
    fp: [u64; 2],
    is_null: bool,
    nullable: bool,
    out: &mut [u64],
) -> DataFusionResult<()> {
    let need = if nullable { 3 } else { 2 };
    if out.len() < need {
        return Err(DataFusionError::Plan(format!(
            "string image output slice too small: {} < {need}",
            out.len()
        )));
    }
    if is_null {
        out[0] = 0;
        out[1] = 0;
    } else {
        out[0] = fp[0];
        out[1] = fp[1];
    }
    if nullable {
        out[2] = u64::from(is_null);
    }
    Ok(())
}

/// Separate output dictionary representative `(part << 32) | code`.
///
/// Retained independently from the 128-bit fingerprint identity so hash probes
/// never compare or resolve representatives while output emission decodes the
/// retained representative directly.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(crate) struct CodeRepresentative(u64);

impl CodeRepresentative {
    /// Packs a stable retained source ordinal `part` and dictionary `code`.
    #[inline]
    #[must_use]
    pub(crate) const fn new(part: u32, code: u32) -> Self {
        Self(((part as u64) << 32) | (code as u64))
    }

    /// Reconstructs a [`CodeRepresentative`] from a raw packed `u64` word.
    #[inline]
    #[must_use]
    pub(crate) const fn from_word(word: u64) -> Self {
        Self(word)
    }

    /// Returns the packed 64-bit `(part << 32) | code` word.
    #[inline]
    #[must_use]
    pub(crate) const fn word(self) -> u64 {
        self.0
    }

    /// Extracts the retained dictionary source ordinal `part`.
    #[inline]
    #[must_use]
    pub(crate) const fn part(self) -> u32 {
        let bs = (self.word() >> 32).to_le_bytes();
        u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])
    }

    /// Extracts the dictionary entry `code` within [`Self::part`].
    #[inline]
    #[must_use]
    pub(crate) const fn code(self) -> u32 {
        let bs = self.word().to_le_bytes();
        u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])
    }
}

#[cfg(test)]
#[path = "key_tests.rs"]
mod tests;
