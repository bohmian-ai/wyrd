//! Derived dictionary key semantics shared by cached derived tables and the
//! execution kernels that evaluate the same expressions row by row.
//!
//! A governed derived dictionary table and a per-row evaluation must agree
//! byte for byte on what an expression derives from an entry, so the
//! extraction rule and the length semantics have one owner.

/// Length measurement semantics enforced for derived string expressions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DerivedLengthMetric {
    /// Length lane not requested by the plan.
    None,
    /// UTF-8 byte length (`octet_length`).
    ByteLength,
    /// Unicode scalar value count (`char_length`).
    CharLength,
}

/// Anchored URL-host `regexp_replace` pattern evaluated directly over
/// compressed `OnPair` dictionaries via prefix-only token expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrefixDelimPattern {
    /// When `true`, strips an optional leading `"www."` prefix from the host
    /// (`^https?://(?:www\.)?([^/]+)/.*$`), backtracking to keep `"www."` when
    /// it is the entire host (`http://www./...`).
    pub strip_www: bool,
}

/// Extracts an anchored URL host matching `^https?://(?:www\.)?([^/]+)/.*$`
/// (or without `(?:www\.)?` when `!pattern.strip_www`) from a raw UTF-8 byte
/// slice.
///
/// Returns `(output_slice, matched_span)`:
/// - On match: `output_slice` is the captured host and `matched_span` is
///   `Some((cap_start, slash_pos))`, where `&bytes[..=slash_pos]` is the full
///   matched `scheme://[www.]host/` prefix.
/// - On mismatch: `output_slice` is `bytes` unchanged and `matched_span` is
///   `None`.
///
/// When `check_tail_newline` is `false`, the caller guarantees `bytes`
/// contains no `b'\n'`, skipping any scan of the trailing path bytes.
#[inline]
pub fn extract_prefix_delim_bytes(
    bytes: &[u8],
    pattern: PrefixDelimPattern,
    check_tail_newline: bool,
) -> (&[u8], Option<(usize, usize)>) {
    if bytes.len() < 9 || &bytes[..4] != b"http" {
        return (bytes, None);
    }
    let host_start = if bytes[4..7] == *b"://" {
        7
    } else if bytes[4..8] == *b"s://" {
        8
    } else {
        return (bytes, None);
    };
    let Some(rel) = bytes[host_start..].iter().position(|&b| b == b'/') else {
        return (bytes, None);
    };
    let slash_pos = host_start + rel;
    if slash_pos == host_start {
        return (bytes, None);
    }
    if check_tail_newline && bytes[slash_pos + 1..].contains(&b'\n') {
        return (bytes, None);
    }
    let cap_start = if pattern.strip_www
        && slash_pos - host_start > 4
        && bytes[host_start..host_start + 4] == *b"www."
    {
        host_start + 4
    } else {
        host_start
    };
    (&bytes[cap_start..slash_pos], Some((cap_start, slash_pos)))
}

/// Returns the exact Unicode character count of a UTF-8 byte slice, using an
/// `O(1)` byte-length fast path when the slice is pure ASCII.
#[inline]
pub fn utf8_char_len(bytes: &[u8]) -> usize {
    if bytes.is_ascii() {
        bytes.len()
    } else {
        std::str::from_utf8(bytes).map_or_else(
            |_| bytes.iter().filter(|&&b| (b & 0xC0) != 0x80).count(),
            |s| s.chars().count(),
        )
    }
}
