//! The node's one Bifrost storage owner.

#![deny(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    clippy::too_many_arguments
)]

pub mod dictionary;
mod error;
pub mod file_cache;
mod footer_cache;
mod policy;
mod range_cache;
pub mod single_flight;

use std::sync::Arc;

use datafusion::execution::cache::cache_manager::FileMetadataCache;
use object_store::ObjectStore;
use object_store::limit::LimitStore;
use object_store::local::LocalFileSystem;
#[cfg(feature = "cloud")]
use wyrd_storage::CloudStore;
use wyrd_storage::{BackendConfig, ObjectRecorder, ObjectScope, RecordedObjectStore};

use crate::resources::{BifrostResourceError, OracleMetadataResources};
pub use crate::storage::file_cache::ImmutableFileCache;
use crate::storage::footer_cache::FooterCache;
pub(crate) use crate::storage::range_cache::MAX_CACHED_RANGE_BYTES;
#[cfg(feature = "test-support")]
pub use crate::storage::range_cache::RangeCache as TestRangeCache;
pub use crate::storage::range_cache::{
    CachedDecodedVarBinView, DecodedOnPairCache, MAX_DECODED_ONPAIR_CACHE_BYTES, RangeCache,
    SegmentExternalOwner, SegmentIdentity, StorageOrigin, buffer_segment_identity,
    buffer_segment_path, buffer_storage_origin, origin_in_larger_read,
};

pub use crate::storage::error::BifrostStorageError;
pub use crate::storage::error::error_chain_contains_not_found;
pub use crate::storage::policy::{BifrostStorageConfig, BifrostStoragePolicy};
pub use crate::storage::single_flight::SingleFlightGate;

/// The node's one Bifrost object store and its Parquet footer and byte-range caches.
///
/// Every Bifrost role reads and writes through [`Self::objects`]: Scribe
/// uploads, Oracle's `DataFusion` scans, Forge rewrites and cleanup, and the
/// Iceberg catalog's `FileIO`. The store is `object_store`'s own client for the
/// configured backend behind one node-wide [`LimitStore`]; timeouts and
/// retries are the cloud clients' own. The client is built by
/// `wyrd_storage::CloudStore` constructors, the same ones its card and
/// artifact storage uses.
#[derive(Debug)]
pub struct BifrostStorage {
    /// The backend store every Bifrost operation runs against, rooted at the
    /// warehouse; it records every confirmed effect on a tenant's table file.
    objects: Arc<dyn ObjectStore>,
    /// The recorder [`Self::objects`] stages through.
    recorder: ObjectRecorder,
    /// The backend the store was built for; the Iceberg catalog derives its
    /// warehouse location from it.
    backend: BackendConfig,
    /// Validated policy the store was built with.
    policy: BifrostStoragePolicy,
    /// `DataFusion`'s node-wide Parquet footer cache, shared by every Oracle
    /// scan on this node; absent on a node that serves no Oracle or has a zero
    /// budget.
    metadata_cache: Option<Arc<FileMetadataCache>>,
    /// The same footer cache as `metadata_cache`, typed so a retiring Oracle
    /// can fence it; present exactly when `metadata_cache` is.
    footer_cache: Option<Arc<FooterCache>>,
    /// The node-wide cache of Parquet byte ranges Oracle scans read from
    /// warehouse objects; absent on a node that serves no Oracle or has a zero
    /// budget.
    data_cache: Option<Arc<RangeCache>>,
    /// The node-wide bounded LRU cache of immutable unpacked `OnPair` string
    /// dictionaries shared across Oracle queries; absent when `data_cache` is
    /// absent.
    decoded_onpair_cache: Option<Arc<DecodedOnPairCache>>,
    /// Unified tenant-isolated, `MemoryPool`-bounded cache owner for immutable
    /// warehouse files (Layer-1 unwrapped segments, prepared indexes, flat
    /// dictionaries, dict filters, and granule conditions).
    immutable_file_cache: Option<Arc<ImmutableFileCache>>,
    /// Shared Oracle metadata-memory issuer bound when Oracle caches are
    /// attached, reused by catalog snapshot caching.
    metadata_resources: Option<OracleMetadataResources>,
}

impl BifrostStorage {
    /// Builds the node's store for `backend` under one validated policy.
    ///
    /// A local root is created when absent and served by
    /// [`LocalFileSystem`], which has no timeout or retry. A cloud backend
    /// uses `wyrd-storage`'s `object_store` client for it, configured from
    /// the environment for credentials, with the policy's request timeout and
    /// retry bounds and `wyrd-storage`'s idle-connection lifetime for that
    /// backend. An endpoint selects an S3-compatible service, or a GCS or
    /// Azure emulator in builds with `wyrd-storage`'s `emulator` feature.
    ///
    /// # Errors
    /// Returns [`BifrostStorageError::InvalidConfiguration`] when the local
    /// root cannot be created, a cloud backend is selected in a build without
    /// the `cloud` feature, or `wyrd-storage` rejects the backend settings.
    pub fn new(
        backend: &BackendConfig,
        policy: BifrostStoragePolicy,
    ) -> Result<Self, BifrostStorageError> {
        let store = Self::backend_store(backend, policy)?;
        let recorder = ObjectRecorder::default();
        Ok(Self {
            objects: Arc::new(RecordedObjectStore::new(
                Arc::new(LimitStore::new(store, policy.max_concurrent_requests())),
                recorder.clone(),
                ObjectScope::Bifrost,
                backend.kind(),
            )),
            recorder,
            backend: backend.clone(),
            policy,
            metadata_cache: None,
            footer_cache: None,
            data_cache: None,
            decoded_onpair_cache: None,
            immutable_file_cache: None,
            metadata_resources: None,
        })
    }

    /// Builds the unlimited backend store for `backend`.
    ///
    /// # Errors
    /// Same conditions as [`Self::new`].
    fn backend_store(
        backend: &BackendConfig,
        policy: BifrostStoragePolicy,
    ) -> Result<Arc<dyn ObjectStore>, BifrostStorageError> {
        let invalid = |error: &dyn std::fmt::Display| BifrostStorageError::InvalidConfiguration {
            detail: format!("the Bifrost object store cannot be built: {error}"),
        };
        #[cfg(feature = "cloud")]
        let built = |store: Result<CloudStore, wyrd_storage::StorageError>| {
            store
                .map(|store| store.objects())
                .map_err(|error| invalid(&error))
        };
        match backend {
            BackendConfig::Local { root } => {
                std::fs::create_dir_all(root).map_err(|error| invalid(&error))?;
                Ok(Arc::new(
                    LocalFileSystem::new_with_prefix(root).map_err(|error| invalid(&error))?,
                ))
            }
            #[cfg(feature = "cloud")]
            BackendConfig::S3(config) => {
                let (options, retry) = cloud_transport(backend, policy);
                built(CloudStore::s3(config, options, retry))
            }
            #[cfg(feature = "cloud")]
            BackendConfig::Gcs(config) => {
                let (options, retry) = cloud_transport(backend, policy);
                built(CloudStore::gcs(config, options, retry))
            }
            #[cfg(feature = "cloud")]
            BackendConfig::Azure(config) => {
                let (options, retry) = cloud_transport(backend, policy);
                built(CloudStore::azure(config, options, retry))
            }
            #[cfg(not(feature = "cloud"))]
            BackendConfig::S3(_) | BackendConfig::Gcs(_) | BackendConfig::Azure(_) => {
                let _ = policy;
                Err(invalid(
                    &"cloud storage backends are not compiled in this build; rebuild with the `cloud` feature",
                ))
            }
        }
    }

    /// Gives this owner its node-wide Parquet footer cache (`FooterCache`),
    /// byte-range cache (`RangeCache`), and unified [`ImmutableFileCache`].
    ///
    /// Called once at composition on an Oracle-serving node.
    /// `metadata_cache_bytes` and `data_cache_bytes` are ceilings, not
    /// reservations: each cached entry is charged to the Oracle memory root
    /// at its retained size while anyone holds it, so empty caches withhold
    /// nothing. A zero budget leaves the owner without that cache.
    ///
    /// # Errors
    /// Returns [`BifrostResourceError::Unavailable`] when a budget does not
    /// fit this platform's `usize`.
    pub fn with_oracle_caches(
        mut self,
        resources: &OracleMetadataResources,
    ) -> Result<Self, BifrostResourceError> {
        let budget = |bytes: u64| {
            usize::try_from(bytes).map_err(|_| BifrostResourceError::Unavailable {
                detail: "an Oracle cache budget does not fit this platform".to_owned(),
            })
        };
        let footers = budget(self.policy.metadata_cache_bytes())?;
        let ranges = budget(self.policy.data_cache_bytes())?;
        if footers > 0 {
            let footer_cache = Arc::new(FooterCache::new(footers, resources.clone()));
            self.metadata_cache = Some(Arc::clone(&footer_cache) as Arc<FileMetadataCache>);
            self.footer_cache = Some(footer_cache);
        }
        if ranges > 0 {
            self.data_cache = Some(Arc::new(RangeCache::new(ranges, resources.clone())));
            let immutable_limit = budget(self.policy.managed_memory_bytes() / 2)?.max(ranges);
            let immutable_file_cache = Arc::new(ImmutableFileCache::new(
                immutable_limit,
                Some(resources.clone()),
            ));
            let decoded_limit =
                budget(self.policy.managed_memory_bytes() / 6)?.min(MAX_DECODED_ONPAIR_CACHE_BYTES);
            self.decoded_onpair_cache = Some(Arc::new(
                DecodedOnPairCache::new(decoded_limit, Some(resources.clone()))
                    .with_immutable_file_cache(Arc::clone(&immutable_file_cache)),
            ));
            self.immutable_file_cache = Some(immutable_file_cache);
        }
        self.metadata_resources = Some(resources.clone());
        Ok(self)
    }

    /// Returns the shared Oracle metadata-memory issuer when Oracle caches are
    /// enabled on this storage owner.
    #[must_use]
    pub const fn metadata_resources(&self) -> Option<&OracleMetadataResources> {
        self.metadata_resources.as_ref()
    }

    /// Returns the store every Bifrost read and write goes through.
    #[must_use]
    pub fn objects(&self) -> &Arc<dyn ObjectStore> {
        &self.objects
    }

    /// Returns the recorder every Bifrost object effect stages through;
    /// composition binds it to the process inventory stage.
    #[must_use]
    pub fn recorder(&self) -> &ObjectRecorder {
        &self.recorder
    }

    /// Returns the backend this store was built for.
    #[must_use]
    pub const fn backend(&self) -> &BackendConfig {
        &self.backend
    }

    /// Returns the node-wide Parquet footer cache, when this node has one.
    #[must_use]
    pub fn metadata_cache(&self) -> Option<&Arc<FileMetadataCache>> {
        self.metadata_cache.as_ref()
    }

    /// Returns the node-wide Parquet byte-range cache, when this node has one.
    #[must_use]
    pub fn data_cache(&self) -> Option<&Arc<RangeCache>> {
        self.data_cache.as_ref()
    }

    /// Returns the node-wide LRU cache of immutable unpacked `OnPair`
    /// dictionaries, when this node has one.
    #[must_use]
    pub fn decoded_onpair_cache(&self) -> Option<&Arc<DecodedOnPairCache>> {
        self.decoded_onpair_cache.as_ref()
    }

    /// Returns the unified tenant-isolated cache owner for immutable warehouse
    /// files, when this node has one.
    #[must_use]
    pub fn immutable_file_cache(&self) -> Option<&Arc<ImmutableFileCache>> {
        self.immutable_file_cache.as_ref()
    }

    /// Captures cumulative v2 profile snapshots for every cache owner attached
    /// to this storage node (all 12 [`crate::profile_v2::CacheOwner`] owners).
    ///
    /// Absent node caches are omitted from the returned map so callers leave
    /// missing owners explicitly unavailable rather than coercing them to `0`.
    #[must_use]
    pub fn cache_profile_snapshots(
        &self,
    ) -> std::collections::BTreeMap<
        crate::profile_v2::CacheOwner,
        crate::profile_v2::CacheOwnerCounterSnapshot,
    > {
        use crate::profile_v2::CacheOwner;
        let mut out = std::collections::BTreeMap::new();
        if let Some(range) = &self.data_cache {
            out.insert(CacheOwner::Range, range.profile_snapshot());
        }
        if let Some(footer) = &self.footer_cache {
            out.insert(CacheOwner::Footer, footer.profile_snapshot());
        }
        out.insert(
            CacheOwner::OpenedFile,
            crate::storage::dictionary::cache::opened_vortex_file_cache().profile_snapshot(),
        );
        if let Some(decoded) = &self.decoded_onpair_cache {
            out.insert(CacheOwner::DecodedOnPair, decoded.onpair_profile_snapshot());
            out.insert(CacheOwner::DecodedView, decoded.view_profile_snapshot());
        }
        if let Some(file_cache) = &self.immutable_file_cache {
            for owner in [
                CacheOwner::UnwrappedSegment,
                CacheOwner::PreparedIndex,
                CacheOwner::FlatDictionary,
            ] {
                if let Some(snap) = file_cache.owner_profile_snapshot(owner) {
                    out.insert(owner, snap);
                }
            }
            let (front_coded, fingerprint) = file_cache.front_coded_profile_snapshots();
            out.insert(CacheOwner::FrontCoded, front_coded);
            out.insert(CacheOwner::Fingerprint, fingerprint);
        }
        out
    }

    /// Drops every cached range/segment entry so a test read barrier observes
    /// a real object-store ranged read instead of a warm-cache hit.
    #[cfg(feature = "test-support")]
    pub fn clear_data_cache_for_test(&self) {
        if let Some(cache) = &self.data_cache {
            cache.clear();
        }
        if let Some(cache) = &self.decoded_onpair_cache {
            cache.clear();
        }
        if let Some(cache) = &self.immutable_file_cache {
            cache.clear();
        }
        if let Some(cache) = &self.metadata_cache {
            crate::storage::dictionary::cache::invalidate_opened_files_for_owner(cache);
        }
        if let Some(resources) = &self.metadata_resources {
            resources.decode_depot().clear();
        }
        vortex_onpair::clear_contains_scan_cache();
    }

    /// Retires this owner's Oracle caches for a retiring Oracle.
    ///
    /// The range and decoded `OnPair` caches are fenced and emptied first, so
    /// a scan still running cannot refill them; then the immutable file
    /// cache (fingerprint tables and runs included), this owner's opened
    /// files, and the decode depot are fenced against late publication or
    /// reactivation and emptied; the footer cache is fenced and swept
    /// last so footers the dropped entries held return their charge, and
    /// `vortex-onpair`'s process-global substring-scan cache is cleared so
    /// detached dictionary copies do not remain resident in process RSS.
    /// Borrowers keep their own bytes until they drop; a later
    /// [`Self::sweep_released_footers`] returns footers released since.
    /// Never retires another owner's per-owner caches, and is never undone:
    /// the storage owner retires with its Oracle.
    pub fn release_oracle_caches(&self) {
        if let Some(cache) = &self.data_cache {
            cache.retire();
        }
        if let Some(cache) = &self.decoded_onpair_cache {
            cache.retire();
        }
        if let Some(cache) = &self.immutable_file_cache {
            cache.retire();
        }
        if let Some(cache) = &self.metadata_cache {
            crate::storage::dictionary::cache::retire_opened_files_for_owner(cache);
        }
        if let Some(resources) = &self.metadata_resources {
            resources.decode_depot().retire();
        }
        if let Some(cache) = &self.footer_cache {
            cache.retire();
        }
        vortex_onpair::clear_contains_scan_cache();
    }

    /// Returns the charge of every footer whose last borrower dropped since
    /// the footer cache was cleared or retired.
    pub fn sweep_released_footers(&self) {
        if let Some(cache) = &self.metadata_cache {
            cache.clear();
        }
    }

    /// Returns each still-charged footer's bytes and handle strong count,
    /// empty when this owner has no footer cache; used to attribute a
    /// shutdown settlement residual.
    pub(crate) fn charged_footers(&self) -> Vec<(usize, usize)> {
        self.footer_cache
            .as_ref()
            .map_or_else(Vec::new, |cache| cache.charged_footers())
    }

    /// Returns the footer-cache bytes not yet charged by a resident footer;
    /// zero when this owner has no footer cache.
    #[must_use]
    pub fn available_metadata_bytes(&self) -> usize {
        self.footer_cache.as_ref().map_or(0, |cache| {
            let charged: usize = cache.charged_footers().iter().map(|(bytes, _)| bytes).sum();
            usize::try_from(self.policy.metadata_cache_bytes())
                .unwrap_or(usize::MAX)
                .saturating_sub(charged)
        })
    }

    /// Returns the validated policy this owner applies.
    #[must_use]
    pub const fn policy(&self) -> BifrostStoragePolicy {
        self.policy
    }

    /// Replaces this owner's store with `wrap` applied to it, for a fixture.
    ///
    /// A test harness wraps the production store to observe or hold the calls
    /// every Bifrost role makes through [`Self::objects`].
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_objects_for_test(
        mut self,
        wrap: impl FnOnce(Arc<dyn ObjectStore>) -> Arc<dyn ObjectStore>,
    ) -> Self {
        self.objects = wrap(Arc::clone(&self.objects));
        self
    }

    /// Builds an owner over one local root for a fixture.
    ///
    /// Composed the way production composes: a local store, the default
    /// policy resolved for the fixture's Oracle-serving decision, and, on an
    /// Oracle-serving fixture, the footer and byte-range caches charging a
    /// 1 GiB test Oracle composition.
    ///
    /// # Panics
    /// Panics when the root, the default storage policy, or the test
    /// composition's cache charges are invalid, which would mean the
    /// fixture itself is unusable.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn for_test(root: &std::path::Path, serves_oracle: bool) -> Arc<Self> {
        let owner = Self::new(
            &BackendConfig::Local {
                root: root.to_path_buf(),
            },
            BifrostStoragePolicy::resolve(
                BifrostStorageConfig::default(),
                2 * 1024 * 1024 * 1024,
                serves_oracle,
            )
            .expect("the fixture storage policy is valid"),
        )
        .expect("the fixture local store is valid");
        if !serves_oracle {
            return Arc::new(owner);
        }
        let oracle = crate::resources::BifrostRuntimeResources::composed_for_test(
            1 << 30,
            1 << 30,
            [crate::resources::BifrostRole::Oracle],
        )
        .oracle()
        .expect("the composed test roles include Oracle");
        Arc::new(
            owner
                .with_oracle_caches(&oracle.metadata())
                .expect("the test Oracle composition covers the Oracle caches"),
        )
    }
}

impl Drop for BifrostStorage {
    fn drop(&mut self) {
        if let Some(cache) = &self.metadata_cache
            && Arc::strong_count(cache) == 1
        {
            crate::storage::dictionary::cache::invalidate_opened_files_for_owner(cache);
        }
    }
}

/// Returns the HTTP options and retry bounds every Bifrost cloud client uses.
///
/// The request timeout and retry bounds are the policy's; the idle-pool
/// lifetime and plain-HTTP allowance are `wyrd-storage`'s for this backend.
#[cfg(feature = "cloud")]
fn cloud_transport(
    backend: &BackendConfig,
    policy: BifrostStoragePolicy,
) -> (object_store::ClientOptions, object_store::RetryConfig) {
    let options =
        wyrd_storage::factory::client_options(backend).with_timeout(policy.request_timeout());
    let retry = object_store::RetryConfig {
        max_retries: usize::try_from(policy.max_retries()).unwrap_or(usize::MAX),
        retry_timeout: policy.max_retry_elapsed(),
        ..object_store::RetryConfig::default()
    };
    (options, retry)
}

#[cfg(test)]
mod tests {
    use object_store::ObjectStoreExt as _;
    use object_store::path::Path as ObjectPath;

    use super::*;

    /// A local owner reads and writes beneath its root, and a missing object
    /// is `object_store`'s `NotFound`, which the stale-object rule recognizes.
    ///
    /// # Panics
    /// Panics when the round trip or the not-found classification fails.
    #[tokio::test]
    async fn local_store_round_trips_and_reports_missing_objects() {
        let root = tempfile::tempdir().expect("warehouse root");
        let storage = BifrostStorage::for_test(&root.path().join("warehouse"), false);
        let path = ObjectPath::from("data/one.parquet");
        storage
            .objects()
            .put(&path, bytes::Bytes::from_static(b"abc").into())
            .await
            .expect("put");
        let read = storage
            .objects()
            .get(&path)
            .await
            .expect("get")
            .bytes()
            .await
            .expect("bytes");
        assert_eq!(read.as_ref(), b"abc");
        assert!(root.path().join("warehouse/data/one.parquet").exists());
        let missing = storage
            .objects()
            .head(&ObjectPath::from("data/absent.parquet"))
            .await
            .expect_err("absent");
        assert!(error_chain_contains_not_found(&missing));
    }

    /// Verifies [`DecodedOnPairCache`] derives its ceiling from
    /// `managed_memory_bytes / 6` capped at [`MAX_DECODED_ONPAIR_CACHE_BYTES`]
    /// (`4.5 GiB`) rather than clamping to `data_cache_bytes`: a 32 GiB pod
    /// (`managed = 31 GiB`) reaches the full `4.5 GiB` ceiling, smaller pods
    /// scale proportionally, and disabling `data_cache_bytes` disables it.
    ///
    /// # Panics
    /// Panics if the storage owner, Oracle resources, or cache ceiling
    /// assertions fail.
    #[test]
    fn decoded_onpair_cache_limit_scales_from_managed_memory_and_caps_at_4_5_gib() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let root = tempfile::tempdir().expect("warehouse root");
        let backend = BackendConfig::Local {
            root: root.path().join("warehouse"),
        };
        let oracle = crate::resources::BifrostRuntimeResources::composed_for_test(
            1 << 30,
            1 << 30,
            [crate::resources::BifrostRole::Oracle],
        )
        .oracle()
        .expect("Oracle role");

        // 32 GiB pod (managed = 31 GiB): data_cache_bytes is 3.875 GiB, while
        // DecodedOnPairCache reaches the full 4.5 GiB ceiling.
        let policy_32g =
            BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), 31 * GIB, true)
                .expect("32 GiB policy");
        let storage_32g = BifrostStorage::new(&backend, policy_32g)
            .expect("32 GiB storage")
            .with_oracle_caches(&oracle.metadata())
            .expect("32 GiB oracle caches");
        assert_eq!(
            storage_32g
                .decoded_onpair_cache()
                .expect("decoded cache enabled")
                .limit_bytes(),
            MAX_DECODED_ONPAIR_CACHE_BYTES,
            "32 GiB pod must reach full 4.5 GiB DecodedOnPairCache ceiling"
        );
        assert_eq!(
            storage_32g
                .immutable_file_cache()
                .expect("immutable file cache enabled")
                .limit_bytes(),
            usize::try_from((31 * GIB) / 2).expect("fits in usize"),
            "32 GiB pod must size unified ImmutableFileCache to managed_memory / 2 (15.5 GiB)"
        );
        assert!(
            storage_32g.policy().data_cache_bytes() < MAX_DECODED_ONPAIR_CACHE_BYTES as u64,
            "32 GiB default data_cache_bytes stays at 3.875 GiB"
        );

        // Smaller pod (managed = 8 GiB): scales proportionally to 8 GiB / 6.
        let policy_8g =
            BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), 8 * GIB, true)
                .expect("8 GiB policy");
        let storage_8g = BifrostStorage::new(&backend, policy_8g)
            .expect("8 GiB storage")
            .with_oracle_caches(&oracle.metadata())
            .expect("8 GiB oracle caches");
        assert_eq!(
            storage_8g
                .decoded_onpair_cache()
                .expect("decoded cache enabled")
                .limit_bytes(),
            usize::try_from((8 * GIB) / 6).expect("fits in usize"),
            "smaller pods must scale DecodedOnPairCache proportionally to managed_memory / 6"
        );
        assert_eq!(
            storage_8g
                .immutable_file_cache()
                .expect("immutable file cache enabled")
                .limit_bytes(),
            usize::try_from((8 * GIB) / 2).expect("fits in usize"),
            "smaller pods must scale unified ImmutableFileCache proportionally to managed_memory / 2"
        );

        // Explicitly disabled data_cache_bytes disables DecodedOnPairCache too.
        let policy_disabled = BifrostStoragePolicy::resolve(
            BifrostStorageConfig {
                data_cache_bytes: Some(0),
                ..BifrostStorageConfig::default()
            },
            31 * GIB,
            true,
        )
        .expect("disabled data cache policy");
        let storage_disabled = BifrostStorage::new(&backend, policy_disabled)
            .expect("disabled storage")
            .with_oracle_caches(&oracle.metadata())
            .expect("disabled oracle caches");
        assert!(storage_disabled.decoded_onpair_cache().is_none());
        assert!(storage_disabled.immutable_file_cache().is_none());
    }
}
