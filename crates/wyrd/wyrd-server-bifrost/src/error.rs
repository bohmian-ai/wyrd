//! Boot and lifecycle errors owned by [`crate`].

use bifrost_oracle::forge::ForgeError;

use crate::data_root::BifrostDataRootError;

/// Errors raised while composing or starting server-side Bifrost roles.
#[derive(Debug, thiserror::Error)]
pub enum BifrostBootError {
    /// The one local Bifrost data root could not be prepared or is owned elsewhere.
    #[error(transparent)]
    DataRoot(#[from] BifrostDataRootError),
    /// The supervised Forge worker could not be assembled from the shared
    /// production catalog, storage operator, and operator pool.
    #[error("Forge scheduler context is unavailable: {detail}")]
    ForgeSchedulerRequired {
        /// Missing or invalid Forge dependency detail.
        detail: String,
    },
    /// Forge configuration validation failed during boot.
    #[error(transparent)]
    Forge(#[from] ForgeError),
    /// Scribe WAL/runtime construction failed during boot.
    #[error("Scribe runtime construction failed: {0}")]
    Scribe(String),
    /// Oracle peer authority, audit, role, or worker construction failed.
    #[error("Oracle peer runtime construction failed: {0}")]
    OraclePeer(String),
    /// Peer mode was configured over process-local `file://` object storage.
    #[error("peer mode requires shared object storage; file:// storage is local to one process")]
    PeerLocalStorage,
}
