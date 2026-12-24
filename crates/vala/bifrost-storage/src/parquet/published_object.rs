//! Read-back verification of the objects a committed publication names.

use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt as _};
use sha2::{Digest, Sha256};

/// Deterministic object-store identity selected by the publishing owner.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParquetObjectIdentity(String);

impl ParquetObjectIdentity {
    /// Validates an object key before it reaches the storage boundary.
    ///
    /// # Errors
    ///
    /// Returns [`PublishedObjectError::InvalidIdentity`] for empty, absolute, or
    /// traversal-bearing keys.
    pub fn new(key: impl Into<String>) -> Result<Self, PublishedObjectError> {
        let key = key.into();
        if key.is_empty()
            || key.starts_with('/')
            || key.ends_with('/')
            || key.contains('\\')
            || key.chars().any(char::is_control)
            || key
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..")
        {
            return Err(PublishedObjectError::InvalidIdentity);
        }
        Ok(Self(key))
    }

    /// Returns the validated backend-relative object key.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One published object: its key and the content identity its upload confirmed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedParquetObject {
    /// Deterministic remote identity.
    pub identity: ParquetObjectIdentity,
    /// SHA-256 digest of its bytes.
    pub sha256: [u8; 32],
    /// Exact remote length.
    pub length: u64,
}

/// Why a published object could not be named or verified.
#[derive(Debug, thiserror::Error)]
pub enum PublishedObjectError {
    /// The owner supplied an unsafe or ambiguous key.
    #[error("invalid Parquet object identity")]
    InvalidIdentity,
    /// The caller did not provide governed transfer storage.
    #[error("read-back chunk must not be empty")]
    EmptyChunk,
    /// Object storage could not serve a read.
    #[error("published object read failed: {0}")]
    ObjectStore(#[from] object_store::Error),
    /// Remote bytes contradict the manifest-fixed identity.
    #[error("published object content contradicts expected SHA-256 or length")]
    ContentContradiction,
}

/// Verifies an object a committed publication already names, never writing it.
///
/// A published key is never uploaded again, so recovery of a committed
/// publication only reads the object back against its manifest-fixed identity.
/// There is no repair path. `object_store` returns an owned buffer for each
/// range read, so `chunk`, which the caller charges, bounds the one buffer
/// held at a time.
///
/// # Errors
///
/// Returns [`PublishedObjectError::EmptyChunk`] for an empty chunk,
/// [`PublishedObjectError::ContentContradiction`] when the object is missing
/// or its length or content differs, and the object-store error when a read
/// fails otherwise.
///
/// # Cancellation
///
/// Cancellation has no remote side effect; a later verification restarts from
/// offset zero with the same expected identity.
pub async fn verify_published(
    objects: &dyn ObjectStore,
    identity: &ParquetObjectIdentity,
    expected_sha256: [u8; 32],
    expected_len: u64,
    chunk: &[u8],
) -> Result<(), PublishedObjectError> {
    if chunk.is_empty() {
        return Err(PublishedObjectError::EmptyChunk);
    }
    let location = ObjectPath::from(identity.as_str());
    let metadata = match objects.head(&location).await {
        Err(object_store::Error::NotFound { .. }) => {
            return Err(PublishedObjectError::ContentContradiction);
        }
        head => head?,
    };
    if metadata.size != expected_len {
        return Err(PublishedObjectError::ContentContradiction);
    }
    let mut digest = Sha256::new();
    let mut offset = 0_u64;
    while offset < expected_len {
        let end = offset.saturating_add(chunk.len() as u64).min(expected_len);
        let remote = match objects.get_range(&location, offset..end).await {
            Err(object_store::Error::NotFound { .. }) => {
                return Err(PublishedObjectError::ContentContradiction);
            }
            range => range?,
        };
        if remote.is_empty() || remote.len() > chunk.len() {
            return Err(PublishedObjectError::ContentContradiction);
        }
        digest.update(&remote);
        offset += remote.len() as u64;
    }
    if offset != expected_len || <[u8; 32]>::from(digest.finalize()) != expected_sha256 {
        return Err(PublishedObjectError::ContentContradiction);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use object_store::memory::InMemory;

    use super::*;

    /// Proves unsafe or normalization-dependent keys never reach the object store.
    #[test]
    fn deterministic_identity_validation_rejects_ambiguous_keys() {
        for key in ["", "/a", "a/", "a//b", "a/./b", "a/../b", "a\\b"] {
            assert!(matches!(
                ParquetObjectIdentity::new(key),
                Err(PublishedObjectError::InvalidIdentity)
            ));
        }
        assert!(ParquetObjectIdentity::new("tenant/table/file.parquet").is_ok());
    }

    /// A committed publication's object is only read back, over several bounded
    /// ranges: a matching one is accepted, a missing or contradicting one fails
    /// closed, and a chunk that could hold nothing is refused.
    ///
    /// # Panics
    ///
    /// Panics when any remote state classifies otherwise.
    #[tokio::test]
    async fn published_objects_are_verified_by_bounded_read_back() {
        let content = b"published object bytes";
        let sha256 = Sha256::digest(content).into();
        let length = content.len() as u64;
        let identity =
            ParquetObjectIdentity::new("scribe/tenant/published.vortex").expect("identity");
        for (remote, accepted) in [
            (Some(&content[..]), true),
            (None, false),
            (Some(&b"other"[..]), false),
            (Some(&b"PUBLISHED OBJECT BYTES"[..]), false),
        ] {
            let store = InMemory::new();
            if let Some(remote) = remote {
                store
                    .put(&ObjectPath::from(identity.as_str()), remote.to_vec().into())
                    .await
                    .expect("seed remote object");
            }
            let verified = verify_published(&store, &identity, sha256, length, &[0; 6]).await;
            if accepted {
                verified.expect("matching object");
            } else {
                assert!(matches!(
                    verified,
                    Err(PublishedObjectError::ContentContradiction)
                ));
            }
            assert!(matches!(
                verify_published(&store, &identity, sha256, length, &[]).await,
                Err(PublishedObjectError::EmptyChunk)
            ));
        }
    }
}
