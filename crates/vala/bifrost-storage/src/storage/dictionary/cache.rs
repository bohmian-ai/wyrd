//! Retained dictionary cache ownership: opened Vortex files, governed
//! front-coded fingerprint tables, fingerprint runs, derived dictionary
//! tables, and charged byte lengths.
//!
//! Every resident table here is immutable once published and charged to the
//! node's metadata reservation for as long as the store retains it. Execution
//! borrows a published table through an `Arc`; eviction only drops the
//! store's reference, so a live borrower keeps its bytes valid until it
//! finishes, and the charge settles to zero when the last owner drops.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, LazyLock, OnceLock, RwLock, Weak};

use arrow::datatypes::SchemaRef;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::cache::cache_manager::{FileMetadata, FileMetadataCache};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::object_store::ObjectStore;
use object_store::ObjectMeta;
use object_store::path::Path;
use tokio_util::sync::CancellationToken;
use vortex::buffer::ByteBuffer;
use vortex::error::VortexResult;
use vortex::file::VortexFile;
use vortex::session::VortexSession;
use wyrd_spec::DataTenantId;

use crate::resources::memory::RegionDepot;
use crate::resources::vortex_runtime::laned_vortex_runtime;
use crate::resources::{MetadataReservation, OracleMetadataResources};
use crate::storage::SingleFlightGate;
use crate::storage::file_cache::{
    ChargedEntry, DictFingerprintTable, DictSliceCoordEntry, FlatDictKey, ObjectIdentity,
    PreparedFileIndex,
};
use crate::storage::single_flight::SingleFlightCancelled;
use crate::vortex::bifrost_session;

#[cfg(test)]
use crate::storage::file_cache::ImmutableFileCache;
#[cfg(test)]
use std::time::Duration;

/// Process-wide Bifrost [`VortexSession`] the dictionary cache uses for
/// canonical decodes of the immutable dictionary arrays it retains.
static DICTIONARY_VORTEX_SESSION: LazyLock<VortexSession> =
    LazyLock::new(|| bifrost_session(laned_vortex_runtime()));

include!("cache/front_coded.rs");
include!("cache/fingerprints.rs");
include!("cache/fingerprint_runs.rs");
include!("cache/derived_dict.rs");
include!("cache/lengths.rs");
include!("cache/opened_files.rs");
