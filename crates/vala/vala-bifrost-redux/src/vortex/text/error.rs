//! Typed failures of in-memory text binding, indexing and evaluation.

/// Why a text bind, build or evaluation stopped.
///
/// Every variant is terminal for its operation. No partial answer accompanies
/// it, and every reservation the operation took is released before the error
/// reaches the caller.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SearchError {
    /// The field, operands or supplied statistics cannot be evaluated as
    /// requested. Raised before any value is scanned when the request itself
    /// is malformed.
    #[error("invalid text search request: {detail}")]
    Invalid {
        /// What was refused.
        detail: String,
    },
    /// The caller's grant or the shared memory pool refused a reservation.
    #[error("text search memory refused: {detail}")]
    Resource {
        /// Which reservation was refused.
        detail: String,
    },
    /// Stored postings, positions or source ranges failed validation.
    #[error("text search postings are corrupt: {detail}")]
    Corrupt {
        /// Which stored value failed validation.
        detail: String,
    },
    /// The caller cancelled the operation; observed at a work-limit check.
    #[error("text search cancelled: {detail}")]
    Cancelled {
        /// Where the cancellation was observed.
        detail: String,
    },
    /// The operation's deadline passed; observed at a work-limit check.
    #[error("text search deadline exceeded: {detail}")]
    Deadline {
        /// Where the expiry was observed.
        detail: String,
    },
    /// The linked Unicode data differs from the pinned analyzer profile.
    #[error("text analyzer profile mismatch: {detail}")]
    Profile {
        /// Which pinned property differs.
        detail: String,
    },
}

impl SearchError {
    /// Builds [`SearchError::Invalid`].
    pub(super) fn invalid(detail: impl Into<String>) -> Self {
        Self::Invalid {
            detail: detail.into(),
        }
    }

    /// Builds [`SearchError::Resource`].
    pub(super) fn resource(detail: impl Into<String>) -> Self {
        Self::Resource {
            detail: detail.into(),
        }
    }

    /// Builds [`SearchError::Corrupt`].
    pub(super) fn corrupt(detail: impl Into<String>) -> Self {
        Self::Corrupt {
            detail: detail.into(),
        }
    }
}

/// Converts a count or offset into the `u32` coordinate space of this module.
///
/// # Errors
///
/// Returns [`SearchError::Invalid`] naming `what` when `value` exceeds
/// `u32::MAX`.
pub(super) fn coordinate(value: usize, what: &str) -> Result<u32, SearchError> {
    u32::try_from(value)
        .map_err(|_| SearchError::invalid(format!("{what} exceeds u32 coordinates")))
}
