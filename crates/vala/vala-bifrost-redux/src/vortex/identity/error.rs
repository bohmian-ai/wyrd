//! Typed failures of file-local exact identifier encoding, reopening, and lookup.

/// Why an identifier index encode, reopen, lookup, or trace selection stopped.
///
/// Every variant is terminal for its operation. No partial selection or empty
/// success accompanies it, and every reservation the operation held is released
/// before the error reaches the caller.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdentityError {
    /// The binding, batch, key, or visibility input cannot be evaluated as requested.
    #[error("invalid identity index request: {detail}")]
    Invalid {
        /// What was refused.
        detail: String,
    },
    /// The caller's grant or the shared memory pool refused a reservation.
    #[error("identity index memory refused: {detail}")]
    Resource {
        /// Which reservation was refused.
        detail: String,
    },
    /// Stored index metadata, directory, Bloom filter, or row coordinates failed validation.
    #[error("identity index is corrupt: {detail}")]
    Corrupt {
        /// Which stored value failed validation.
        detail: String,
    },
    /// The caller cancelled the operation; observed before growth or at a work-limit check.
    #[error("identity index operation cancelled: {detail}")]
    Cancelled {
        /// Where the cancellation was observed.
        detail: String,
    },
    /// The operation's deadline passed; observed before growth or at a work-limit check.
    #[error("identity index deadline exceeded: {detail}")]
    Deadline {
        /// Where the expiry was observed.
        detail: String,
    },
}

impl IdentityError {
    /// Builds [`IdentityError::Invalid`].
    pub(super) fn invalid(detail: impl Into<String>) -> Self {
        Self::Invalid {
            detail: detail.into(),
        }
    }

    /// Builds [`IdentityError::Corrupt`].
    pub(super) fn corrupt(detail: impl Into<String>) -> Self {
        Self::Corrupt {
            detail: detail.into(),
        }
    }
}

/// Converts a count or offset into the `u32` file-local coordinate space of this module.
///
/// # Errors
///
/// Returns [`IdentityError::Invalid`] naming `what` when `value` exceeds `u32::MAX`.
pub(super) fn coordinate(value: usize, what: &str) -> Result<u32, IdentityError> {
    u32::try_from(value)
        .map_err(|_| IdentityError::invalid(format!("{what} exceeds u32 coordinates")))
}
