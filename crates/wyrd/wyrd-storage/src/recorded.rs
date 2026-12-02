//! The one storage boundary that records confirmed physical object effects.
//!
//! Every Wyrd-managed object store, standalone and Bifrost, is wrapped in a
//! [`RecordedObjectStore`]. Before a mutation it reserves inventory capacity
//! without waiting; after the backend confirms the effect it stages one
//! [`ObjectFact`] per created or deleted object. A failed or uncertain
//! operation stages nothing, and a full reservation refuses the mutation with
//! a retryable error instead of shedding the fact. The trusted path the
//! object lives at, never a caller, decides its origin.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::Utc;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use object_store::path::Path;
use object_store::{
    Attribute, CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
    ObjectStore, ObjectStoreExt as _, PutMultipartOptions, PutOptions, PutPayload, PutResult,
    RenameOptions, UploadPart,
};
use tokio::sync::oneshot;
use wyrd_runtime::objects::{ObjectSlots, ObjectStage};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_spec::storage::{ObjectDetail, ObjectFact, ObjectOrigin, ObjectState, StorageBackendKind};
use wyrd_spec::vala::BifrostError;

use crate::error::StorageError;

/// Reserved owner segment of every Gateway-captured payload object.
///
/// Captured objects belong to a tenant's capture stream rather than to any
/// Card, so they share one fixed owner segment inside the Card path grammar.
pub const CAPTURED_OBJECT_OWNER: uuid::Uuid =
    uuid::Uuid::from_u128(0x0191_f3a6_7c41_7c9d_9f2e_4b61_0a83_d5e7);

/// Fully qualified name of the inventory table the facts land in.
const OBJECTS: &str = "bifrost.storage.objects";

/// The late-bound handle to the process inventory stage.
///
/// Storage owners are built before the server's Scribe outbox exists, so
/// composition binds the stage afterwards, and rebinds it whenever it
/// reassembles its owners around another outbox. A never-bound recorder
/// records nothing, which is how fixtures and tools without an outbox run; a
/// released one refuses every mutation. Clones share one binding.
#[derive(Clone, Default)]
pub struct ObjectRecorder {
    /// The binding composition set last.
    stage: Arc<RwLock<Binding>>,
}

/// Where an [`ObjectRecorder`] stages its facts.
#[derive(Clone, Default)]
enum Binding {
    /// Never bound: mutations proceed unrecorded.
    #[default]
    Unbound,
    /// Bound to the process inventory stage.
    Bound(Arc<dyn ObjectStage>),
    /// Released by its owner's shutdown: mutations are refused, never left
    /// unrecorded.
    Released,
}

impl std::fmt::Debug for ObjectRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectRecorder")
            .field("bound", &matches!(self.binding(), Binding::Bound(_)))
            .finish()
    }
}

impl ObjectRecorder {
    /// Binds the process inventory stage, replacing any earlier binding.
    pub fn bind(&self, stage: Arc<dyn ObjectStage>) {
        *self
            .stage
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Binding::Bound(stage);
    }

    /// Drops the bound stage and refuses every later mutation.
    ///
    /// The stage's outbox reaches, through its sink, the storage that owns
    /// this recorder, so an owner shutting down releases it to break that
    /// cycle. A mutation after release fails with
    /// [`StorageError::InventoryFull`] rather than going unrecorded; a later
    /// [`Self::bind`] records again.
    pub fn release(&self) {
        *self
            .stage
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Binding::Released;
    }

    /// The current binding; the lock guards a plain swap, so a poisoned one
    /// still holds a whole value.
    fn binding(&self) -> Binding {
        self.stage
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Reserves `slots` facts without waiting; a never-bound recorder
    /// reserves nothing and stages nothing.
    ///
    /// # Errors
    /// Returns [`StorageError::InventoryFull`] when the reserved share is
    /// full or the recorder was released.
    fn reserve(&self, slots: usize) -> Result<Slots, StorageError> {
        let stage = match self.binding() {
            Binding::Unbound => return Ok(Slots(None)),
            Binding::Released => {
                tracing::warn!("an object mutation arrived after its recorder was released");
                return Err(StorageError::InventoryFull);
            }
            Binding::Bound(stage) => stage,
        };
        stage
            .reserve(slots)
            .map(|slots| Slots(Some(slots)))
            .map_err(|full| {
                tracing::warn!(
                    admitted = full.admitted,
                    limit = full.limit,
                    unit = full.unit,
                    "an object mutation got no inventory slot"
                );
                StorageError::InventoryFull
            })
    }
}

/// Reserved inventory capacity; dropping it releases unspent slots.
struct Slots(Option<Box<dyn ObjectSlots>>);

/// Where a path lives: the owning tenant, its origin, and its Card binding.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Located {
    /// The tenant the object belongs to.
    tenant: DataTenantId,
    /// The trusted origin the path implies.
    origin: ObjectOrigin,
    /// The owning Card of a Card file or envelope.
    card_uid: Option<CardUid>,
    /// The Card-relative path of a Card file.
    relative_path: Option<String>,
}

/// Which path grammar a recorded store's objects follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectScope {
    /// The standalone tenant grammar `<tenant>/<area>/...` of Card files,
    /// envelopes, verification Files, RUM sources, and Gateway captures.
    Standalone,
    /// The Bifrost warehouse grammar
    /// `tenants/<tenant>/<namespace>/<table>/{data|metadata}/...`.
    Bifrost,
}

impl ObjectScope {
    /// Locates `path`, or `None` for an object that is not recorded: a path
    /// outside the grammar, the review cache, the system tenant's tables,
    /// and the inventory table's own files, which never record themselves.
    fn locate(self, path: &str) -> Option<Located> {
        let segments: Vec<&str> = path.split('/').collect();
        match self {
            Self::Standalone => {
                let tenant = segments.first()?.parse().ok()?;
                let (origin, card_uid, relative_path) = match segments.get(1..)? {
                    ["evidence", "sha256", _, _] => (ObjectOrigin::FileUpload, None, None),
                    ["rum", _, _] => (ObjectOrigin::RumSource, None, None),
                    ["cards", owner, "gateway", "payload-objects", _]
                        if *owner == CAPTURED_OBJECT_OWNER.to_string() =>
                    {
                        (ObjectOrigin::GatewayCapture, None, None)
                    }
                    ["cards", card, "blob", name]
                        if std::path::Path::new(name).extension() == Some("json".as_ref()) =>
                    {
                        (
                            ObjectOrigin::CardEnvelope,
                            Some(CardUid::new(*card).ok()?),
                            None,
                        )
                    }
                    ["cards", card, relative @ ..] if !relative.is_empty() => (
                        ObjectOrigin::CardFile,
                        Some(CardUid::new(*card).ok()?),
                        Some(relative.join("/")),
                    ),
                    _ => return None,
                };
                Some(Located {
                    tenant,
                    origin,
                    card_uid,
                    relative_path,
                })
            }
            Self::Bifrost => {
                let ["tenants", tenant, namespace, table, kind, _, ..] = segments.as_slice() else {
                    return None;
                };
                let tenant: DataTenantId = tenant.parse().ok()?;
                if tenant == DataTenantId::SYSTEM_OWNER
                    || (*namespace == "storage" && *table == "objects")
                {
                    return None;
                }
                let origin = match *kind {
                    "data" => ObjectOrigin::BifrostData,
                    "metadata" => ObjectOrigin::BifrostMetadata,
                    _ => return None,
                };
                Some(Located {
                    tenant,
                    origin,
                    card_uid: None,
                    relative_path: None,
                })
            }
        }
    }
}

/// One object mutation that reserved its fact and awaits its confirmation.
pub struct PendingObject {
    /// The object path.
    path: Path,
    /// Where the path lives.
    located: Located,
    /// The backend that holds it.
    backend: StorageBackendKind,
    /// The reserved slot.
    slots: Slots,
}

impl std::fmt::Debug for PendingObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingObject")
            .field("path", &self.path)
            .field("located", &self.located)
            .finish_non_exhaustive()
    }
}

impl PendingObject {
    /// Stages the confirmed effect on the reserved slot and returns the
    /// receiver its acknowledgement fires, `None` when no stage is bound.
    ///
    /// The fact is stamped `detail.recorded_at`, else now, and stamped
    /// unresolved when `detail` names no attribution.
    pub fn confirm(
        self,
        state: ObjectState,
        size_bytes: u64,
        detail: ObjectDetail,
    ) -> Option<oneshot::Receiver<()>> {
        let slots = self.slots.0?;
        let fact = ObjectFact {
            storage_path: self.path.to_string(),
            backend: self.backend,
            size_bytes,
            origin: self.located.origin,
            state,
            recorded_at: detail.recorded_at.unwrap_or_else(Utc::now),
            card_uid: self.located.card_uid,
            relative_path: self.located.relative_path,
            detail: ObjectDetail {
                attribution: Some(detail.attribution.unwrap_or_else(Attribution::unresolved)),
                ..detail
            },
        };
        Some(slots.stage(self.located.tenant, fact))
    }
}

/// The acknowledgements of facts an owner promised its caller to wait for.
#[derive(Debug, Default)]
#[must_use = "an inventory acknowledgement the caller promised to wait for"]
pub struct ObjectAcks(Vec<oneshot::Receiver<()>>);

impl ObjectAcks {
    /// Adds the receiver of one staged fact.
    pub fn push(&mut self, ack: Option<oneshot::Receiver<()>>) {
        self.0.extend(ack);
    }

    /// Adds every acknowledgement of `other`.
    pub fn extend(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    /// Waits up to `budget` for every acknowledgement.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE` when a fact is
    /// rejected, dropped, or unacknowledged in time; the outcome is unknown
    /// and the caller retries.
    pub async fn wait(self, budget: Duration) -> Result<(), WyrdError> {
        let acked = tokio::time::timeout(budget, futures_util::future::try_join_all(self.0));
        match acked.await {
            Ok(Ok(_)) => Ok(()),
            outcome => {
                tracing::warn!(
                    timed_out = outcome.is_err(),
                    "an object inventory fact was not acknowledged"
                );
                Err(BifrostError::WriterUnavailable {
                    table: OBJECTS.to_owned(),
                }
                .into())
            }
        }
    }
}

/// An object store that records each confirmed physical effect of a
/// managed object as one inventory fact.
///
/// Reads, listing, and every unmanaged path pass through unchanged. A put,
/// conditional create, multipart completion, copy, or rename records the
/// written object once the backend confirms it; a put refused because the
/// object already exists records nothing. A bulk delete records exactly the
/// members the backend confirms. A backend that confirms deleting an absent
/// key, as S3 does, records that path deleted: the backend's answer is the
/// path's confirmed state, a retry thereby records a deletion whose first
/// fact was lost, and latest-state accounting frees nothing twice. A rename
/// also records its source deleted. A writer attaches an [`ObjectDetail`] through the options' `extensions`.
#[derive(Debug)]
pub struct RecordedObjectStore {
    /// The wrapped backend store.
    inner: Arc<dyn ObjectStore>,
    /// The shared recorder.
    recorder: ObjectRecorder,
    /// The path grammar of this store.
    scope: ObjectScope,
    /// The backend the store writes to.
    backend: StorageBackendKind,
}

impl std::fmt::Display for RecordedObjectStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Recorded({})", self.inner)
    }
}

impl RecordedObjectStore {
    /// Wraps `inner`, whose objects follow `scope` on `backend`.
    #[must_use]
    pub fn new(
        inner: Arc<dyn ObjectStore>,
        recorder: ObjectRecorder,
        scope: ObjectScope,
        backend: StorageBackendKind,
    ) -> Self {
        Self {
            inner,
            recorder,
            scope,
            backend,
        }
    }

    /// The recorder this store stages through.
    #[must_use]
    pub fn recorder(&self) -> &ObjectRecorder {
        &self.recorder
    }

    /// Reserves the fact of one mutation of `path` before the caller
    /// performs it; `None` for a path that is never recorded.
    ///
    /// # Errors
    /// Returns [`StorageError::InventoryFull`] when no slot is free; the
    /// caller refuses its mutation.
    pub fn reserve(&self, path: &Path) -> Result<Option<PendingObject>, StorageError> {
        let Some(located) = self.scope.locate(path.as_ref()) else {
            return Ok(None);
        };
        Ok(Some(PendingObject {
            path: path.clone(),
            located,
            backend: self.backend,
            slots: self.recorder.reserve(1)?,
        }))
    }

    /// Whether `error` is this store's refusal of a mutation for want of
    /// inventory capacity.
    #[must_use]
    pub fn is_inventory_full(error: &object_store::Error) -> bool {
        matches!(
            error,
            object_store::Error::Generic { source, .. }
                if matches!(source.downcast_ref(), Some(StorageError::InventoryFull))
        )
    }

    /// Puts `payload` at `location` and returns the acknowledgement of its
    /// recorded fact, `None` for an unrecorded path or an unbound recorder,
    /// so a writer that promised its caller the fact can wait for it.
    ///
    /// # Errors
    /// Returns the capacity refusal before writing, and the backend's
    /// failure, which records nothing.
    pub async fn put_recorded(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<(PutResult, Option<oneshot::Receiver<()>>)> {
        let pending = self.reserve_store(location)?;
        let detail = Self::detail(&opts.extensions, &opts.attributes);
        let size = payload.content_length() as u64;
        let result = self.inner.put_opts(location, payload, opts).await?;
        let acked =
            pending.and_then(|pending| pending.confirm(ObjectState::Completed, size, detail));
        Ok((result, acked))
    }

    /// [`Self::reserve`] for a trait method.
    fn reserve_store(&self, path: &Path) -> object_store::Result<Option<PendingObject>> {
        self.reserve(path)
            .map_err(|error| object_store::Error::Generic {
                store: "inventory",
                source: Box::new(error),
            })
    }

    /// The writer's detail in `extensions`, its content type defaulted from
    /// `attributes`.
    fn detail(
        extensions: &object_store::Extensions,
        attributes: &object_store::Attributes,
    ) -> ObjectDetail {
        let mut detail = extensions
            .get::<ObjectDetail>()
            .cloned()
            .unwrap_or_default();
        if detail.content_type.is_none() {
            detail.content_type = attributes
                .get(&Attribute::ContentType)
                .map(|value| value.to_string());
        }
        detail
    }

    /// Records `to` written by a copy or rename, sized by one head.
    ///
    /// A head that fails leaves the effect unconfirmed and records nothing.
    async fn record_copied(&self, to: &Path, pending: Option<PendingObject>, detail: ObjectDetail) {
        let Some(pending) = pending else {
            return;
        };
        match self.inner.head(to).await {
            Ok(meta) => drop(pending.confirm(ObjectState::Completed, meta.size, detail)),
            Err(error) => {
                tracing::warn!(%error, path = %to, "a copied object could not be sized; it is not recorded");
            }
        }
    }
}

#[async_trait]
impl ObjectStore for RecordedObjectStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.put_recorded(location, payload, opts)
            .await
            .map(|(result, _)| result)
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        let pending = self.reserve_store(location)?;
        let detail = Self::detail(&opts.extensions, &opts.attributes);
        let inner = self.inner.put_multipart_opts(location, opts).await?;
        Ok(Box::new(RecordedUpload {
            inner,
            size: 0,
            pending: pending.map(|pending| (pending, detail)),
        }))
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.inner.get_opts(location, options).await
    }

    async fn get_ranges(
        &self,
        location: &Path,
        ranges: &[std::ops::Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        self.inner.get_ranges(location, ranges).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        let pending: Arc<Mutex<HashMap<Path, Vec<PendingObject>>>> = Arc::default();
        let refused: Arc<Mutex<Vec<object_store::Error>>> = Arc::default();
        let refusing = Arc::clone(&refused);
        let (scope, recorder, backend) = (self.scope, self.recorder.clone(), self.backend);
        let recorded = Self::new(Arc::clone(&self.inner), recorder, scope, backend);
        let reserving = Arc::clone(&pending);
        let admitted = locations.filter_map(move |location| {
            let admitted = match location {
                Ok(path) => match recorded.reserve_store(&path) {
                    Ok(Some(slot)) => {
                        lock(&reserving).entry(path.clone()).or_default().push(slot);
                        Some(Ok(path))
                    }
                    Ok(None) => Some(Ok(path)),
                    Err(error) => {
                        lock(&refusing).push(error);
                        None
                    }
                },
                Err(error) => Some(Err(error)),
            };
            std::future::ready(admitted)
        });
        let deleted = self
            .inner
            .delete_stream(admitted.boxed())
            .map(move |result| {
                if let Ok(path) = &result {
                    let slot = lock(&pending).get_mut(path).and_then(Vec::pop);
                    if let Some(slot) = slot {
                        drop(slot.confirm(ObjectState::Deleted, 0, ObjectDetail::default()));
                    }
                }
                result
            });
        // The inner store drains every admitted location before it ends, so
        // every refusal is known once its stream is exhausted.
        let refused =
            futures_util::stream::once(async move { std::mem::take(&mut *lock(&refused)) })
                .flat_map(|errors| futures_util::stream::iter(errors.into_iter().map(Err)));
        deleted.chain(refused).boxed()
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        let pending = self.reserve_store(to)?;
        let detail = options
            .extensions
            .get::<ObjectDetail>()
            .cloned()
            .unwrap_or_default();
        self.inner.copy_opts(from, to, options).await?;
        self.record_copied(to, pending, detail).await;
        Ok(())
    }

    async fn rename_opts(
        &self,
        from: &Path,
        to: &Path,
        options: RenameOptions,
    ) -> object_store::Result<()> {
        let pending = self.reserve_store(to)?;
        let source = self.reserve_store(from)?;
        let detail = options
            .extensions
            .get::<ObjectDetail>()
            .cloned()
            .unwrap_or_default();
        self.inner.rename_opts(from, to, options).await?;
        if let Some(source) = source {
            drop(source.confirm(ObjectState::Deleted, 0, ObjectDetail::default()));
        }
        self.record_copied(to, pending, detail).await;
        Ok(())
    }
}

/// Locks the pending deletions, which hold no invariant a panic could break.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A multipart upload that records its object once completion is confirmed.
///
/// Parts are never completed objects; only a confirmed `complete` records,
/// sized by the parts it carried.
struct RecordedUpload {
    /// The wrapped upload.
    inner: Box<dyn MultipartUpload>,
    /// Bytes of every part submitted.
    size: u64,
    /// The reserved fact and its writer detail; `None` for an unrecorded
    /// path or once recorded.
    pending: Option<(PendingObject, ObjectDetail)>,
}

impl std::fmt::Debug for RecordedUpload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordedUpload")
            .field("inner", &self.inner)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl MultipartUpload for RecordedUpload {
    fn put_part(&mut self, data: PutPayload) -> UploadPart {
        self.size += data.content_length() as u64;
        self.inner.put_part(data)
    }

    async fn complete(&mut self) -> object_store::Result<PutResult> {
        let result = self.inner.complete().await?;
        if let Some((pending, detail)) = self.pending.take() {
            drop(pending.confirm(ObjectState::Completed, self.size, detail));
        }
        Ok(result)
    }

    async fn abort(&mut self) -> object_store::Result<()> {
        self.pending = None;
        self.inner.abort().await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use object_store::memory::InMemory;
    use object_store::{PutMode, WriteMultipart};
    use wyrd_runtime::outbox::OutboxFull;

    use super::*;

    /// A stage holding `capacity` slots that captures every staged fact and
    /// acknowledges it at once.
    #[derive(Clone)]
    pub(crate) struct Captured {
        /// Slots still reservable.
        pub(crate) capacity: Arc<AtomicUsize>,
        /// Every staged fact, in staging order.
        facts: Arc<Mutex<Vec<(DataTenantId, ObjectFact)>>>,
    }

    impl ObjectStage for Captured {
        fn reserve(&self, slots: usize) -> Result<Box<dyn ObjectSlots>, OutboxFull> {
            self.capacity
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(slots)
                })
                .map_err(|left| OutboxFull {
                    outbox: "test",
                    admitted: 0,
                    limit: left,
                    unit: "items",
                })?;
            Ok(Box::new(self.clone()))
        }
    }

    impl ObjectSlots for Captured {
        fn stage(&self, tenant: DataTenantId, fact: ObjectFact) -> oneshot::Receiver<()> {
            lock(&self.facts).push((tenant, fact));
            let (acked, receiver) = oneshot::channel();
            let _ = acked.send(());
            receiver
        }
    }

    impl Captured {
        /// A stage of `capacity` slots that has captured nothing.
        pub(crate) fn new(capacity: usize) -> Self {
            Self {
                capacity: Arc::new(AtomicUsize::new(capacity)),
                facts: Arc::default(),
            }
        }

        /// The facts staged so far.
        pub(crate) fn facts(&self) -> Vec<ObjectFact> {
            lock(&self.facts)
                .iter()
                .map(|(_, fact)| fact.clone())
                .collect()
        }
    }

    /// A standalone in-memory store recording into a stage of `capacity`
    /// slots.
    fn recorded(capacity: usize) -> (RecordedObjectStore, Captured) {
        let captured = Captured::new(capacity);
        let recorder = ObjectRecorder::default();
        recorder.bind(Arc::new(captured.clone()));
        let store = RecordedObjectStore::new(
            Arc::new(InMemory::new()),
            recorder,
            ObjectScope::Standalone,
            StorageBackendKind::Local,
        );
        (store, captured)
    }

    /// A File object path of the given tenant.
    fn file_path(tenant: DataTenantId, upload: &str) -> Path {
        Path::from(format!(
            "{tenant}/evidence/sha256/{}/{upload}",
            "ab".repeat(32)
        ))
    }

    /// A confirmed put records one fact with the writer's detail and the
    /// durable instant it carries; a create that finds the object already
    /// there records nothing; an unmanaged path records nothing.
    ///
    /// # Panics
    /// Panics when a put misbehaves or the recorded facts differ.
    #[tokio::test]
    async fn put_records_only_confirmed_creations() {
        let (store, captured) = recorded(10);
        let tenant = DataTenantId::new_v7();
        let path = file_path(tenant, "u1");
        let at = Utc::now() - chrono::TimeDelta::days(3);
        let detail = ObjectDetail {
            upload_id: Some("u1".to_owned()),
            recorded_at: Some(at),
            ..ObjectDetail::default()
        };
        let mut opts = PutOptions::default();
        opts.extensions.insert(detail);
        store
            .put_opts(&path, PutPayload::from_static(b"hello"), opts)
            .await
            .expect("put succeeds");
        let refused = store
            .put_opts(
                &path,
                PutPayload::from_static(b"other"),
                PutOptions::from(PutMode::Create),
            )
            .await
            .expect_err("the object already exists");
        assert!(matches!(refused, object_store::Error::AlreadyExists { .. }));
        store
            .put(
                &Path::from(format!("{tenant}/code-review/cache.json")),
                PutPayload::from_static(b"{}"),
            )
            .await
            .expect("unmanaged put succeeds");

        let facts = captured.facts();
        assert_eq!(facts.len(), 1, "{facts:?}");
        let fact = &facts[0];
        assert_eq!(
            (fact.origin, fact.state, fact.size_bytes, fact.recorded_at),
            (ObjectOrigin::FileUpload, ObjectState::Completed, 5, at)
        );
        assert_eq!(fact.detail.upload_id.as_deref(), Some("u1"));
        assert_eq!(fact.detail.attribution, Some(Attribution::unresolved()));
    }

    /// Multipart parts are never objects: only a confirmed completion
    /// records, sized by every part.
    ///
    /// # Panics
    /// Panics when the upload fails or the recorded facts differ.
    #[tokio::test]
    async fn multipart_records_once_at_completion() {
        let (store, captured) = recorded(10);
        let path = file_path(DataTenantId::new_v7(), "u2");
        let upload = store.put_multipart(&path).await.expect("upload starts");
        let mut writer = WriteMultipart::new_with_chunk_size(upload, 4);
        writer.write(b"0123456789");
        assert!(captured.facts().is_empty(), "parts are not objects");
        writer.finish().await.expect("upload completes");
        let facts = captured.facts();
        assert_eq!(facts.len(), 1, "{facts:?}");
        assert_eq!(facts[0].size_bytes, 10);
    }

    /// A full inventory refuses a put before it writes, and a bulk delete
    /// records exactly the members it confirmed, leaving a refused member's
    /// object in place.
    ///
    /// # Panics
    /// Panics when a refused mutation runs or a fact is recorded for an
    /// effect that did not happen.
    #[tokio::test]
    async fn a_full_inventory_refuses_before_mutating() {
        let (store, captured) = recorded(2);
        let tenant = DataTenantId::new_v7();
        let (a, b) = (file_path(tenant, "a"), file_path(tenant, "b"));
        for path in [&a, &b] {
            store
                .put(path, PutPayload::from_static(b"x"))
                .await
                .expect("put succeeds");
        }
        let refused = store
            .put(&file_path(tenant, "c"), PutPayload::from_static(b"x"))
            .await
            .expect_err("no slot is free");
        assert!(RecordedObjectStore::is_inventory_full(&refused));
        assert!(store.head(&file_path(tenant, "c")).await.is_err());

        captured.capacity.store(1, Ordering::SeqCst);
        let outcomes: Vec<_> = store
            .delete_stream(futures_util::stream::iter([Ok(a.clone()), Ok(b.clone())]).boxed())
            .collect()
            .await;
        assert_eq!(outcomes.iter().filter(|outcome| outcome.is_ok()).count(), 1);
        assert!(
            store.head(&a).await.is_err(),
            "the confirmed member is gone"
        );
        store.head(&b).await.expect("the refused member remains");
        let deleted: Vec<_> = captured
            .facts()
            .into_iter()
            .filter(|fact| fact.state == ObjectState::Deleted)
            .map(|fact| fact.storage_path)
            .collect();
        assert_eq!(deleted, [a.to_string()]);
    }

    /// A released recorder refuses a put before it writes rather than
    /// letting it through unrecorded, and records again once rebound.
    ///
    /// # Panics
    /// Panics when a put after release runs or one after rebinding fails.
    #[tokio::test]
    async fn a_released_recorder_refuses_until_rebound() {
        let captured = Captured::new(4);
        let recorder = ObjectRecorder::default();
        recorder.bind(Arc::new(captured.clone()));
        let store = RecordedObjectStore::new(
            Arc::new(InMemory::new()),
            recorder.clone(),
            ObjectScope::Standalone,
            StorageBackendKind::Local,
        );
        let path = file_path(DataTenantId::new_v7(), "a");
        recorder.release();
        let refused = store
            .put(&path, PutPayload::from_static(b"x"))
            .await
            .expect_err("a released recorder refuses");
        assert!(RecordedObjectStore::is_inventory_full(&refused));
        assert!(store.head(&path).await.is_err(), "nothing was written");

        recorder.bind(Arc::new(captured.clone()));
        store
            .put(&path, PutPayload::from_static(b"x"))
            .await
            .expect("a rebound recorder records");
        assert_eq!(captured.facts().len(), 1);
    }

    /// A rename records its destination written, at its size, and its
    /// source deleted.
    ///
    /// # Panics
    /// Panics when the rename fails or the recorded facts differ.
    #[tokio::test]
    async fn rename_records_both_ends() {
        let (store, captured) = recorded(10);
        let tenant = DataTenantId::new_v7();
        let (from, to) = (file_path(tenant, "from"), file_path(tenant, "to"));
        store
            .put(&from, PutPayload::from_static(b"abc"))
            .await
            .expect("put succeeds");
        store.rename(&from, &to).await.expect("rename succeeds");
        let facts: Vec<_> = captured
            .facts()
            .into_iter()
            .skip(1)
            .map(|fact| (fact.storage_path, fact.state, fact.size_bytes))
            .collect();
        assert_eq!(
            facts,
            [
                (from.to_string(), ObjectState::Deleted, 0),
                (to.to_string(), ObjectState::Completed, 3),
            ]
        );
    }

    /// Each grammar derives origin and Card binding from the trusted path,
    /// and leaves unmanaged, system, and inventory paths unrecorded.
    ///
    /// # Panics
    /// Panics when a path classifies differently.
    #[test]
    fn paths_classify_by_scope() {
        let tenant = DataTenantId::new_v7();
        let card = CardUid::from_uuid(uuid::Uuid::now_v7()).expect("a valid uid");
        let standalone = |path: String| {
            ObjectScope::Standalone
                .locate(&path)
                .map(|located| (located.origin, located.card_uid, located.relative_path))
        };
        assert_eq!(
            standalone(format!("{tenant}/evidence/sha256/{}/u", "ab".repeat(32))),
            Some((ObjectOrigin::FileUpload, None, None))
        );
        assert_eq!(
            standalone(format!("{tenant}/rum/app/artifact")),
            Some((ObjectOrigin::RumSource, None, None))
        );
        assert_eq!(
            standalone(format!(
                "{tenant}/cards/{CAPTURED_OBJECT_OWNER}/gateway/payload-objects/d"
            )),
            Some((ObjectOrigin::GatewayCapture, None, None))
        );
        assert_eq!(
            standalone(format!("{tenant}/cards/{card}/blob/v1.json")),
            Some((ObjectOrigin::CardEnvelope, Some(card.clone()), None))
        );
        assert_eq!(
            standalone(format!("{tenant}/cards/{card}/data/a.csv")),
            Some((
                ObjectOrigin::CardFile,
                Some(card.clone()),
                Some("data/a.csv".to_owned())
            ))
        );
        assert_eq!(standalone(format!("{tenant}/code-review/x")), None);
        assert_eq!(standalone("not-a-tenant/rum/a/b".to_owned()), None);

        let bifrost = |path: String| {
            ObjectScope::Bifrost
                .locate(&path)
                .map(|located| (located.tenant, located.origin))
        };
        assert_eq!(
            bifrost(format!("tenants/{tenant}/vala/spans/data/p.parquet")),
            Some((tenant, ObjectOrigin::BifrostData))
        );
        assert_eq!(
            bifrost(format!("tenants/{tenant}/vala/spans/metadata/v1.json")),
            Some((tenant, ObjectOrigin::BifrostMetadata))
        );
        assert_eq!(
            bifrost(format!("tenants/{tenant}/storage/objects/data/p.parquet")),
            None
        );
        assert_eq!(
            bifrost(format!(
                "tenants/{}/vala/spans/data/p.parquet",
                DataTenantId::SYSTEM_OWNER
            )),
            None
        );
    }

    /// A Scribe sink that fails its first write and keeps every attempt's
    /// facts.
    #[derive(Default)]
    struct FailsOnce(Mutex<Vec<Vec<ObjectFact>>>);

    impl wyrd_runtime::outbox::OutboxSink for FailsOnce {
        type Item = wyrd_runtime::objects::StagedObject;
        type Error = &'static str;
        const NAME: &'static str = "fails_once";

        fn write(
            &self,
            _: DataTenantId,
            _: uuid::Uuid,
            items: &[Self::Item],
        ) -> impl Future<Output = Result<(), Self::Error>> + Send {
            let mut attempts = lock(&self.0);
            attempts.push(items.iter().map(|item| item.fact.clone()).collect());
            std::future::ready(if attempts.len() == 1 {
                Err("the first write fails")
            } else {
                Ok(())
            })
        }
    }

    /// A Bifrost fact is stamped once, when its effect is confirmed: the
    /// outbox's retry of a failed write re-sends the identical fact, so the
    /// stored row keeps the first attempt's `recorded_at`.
    ///
    /// # Panics
    /// Panics when the put fails, the outbox does not settle, or the retried
    /// fact differs from the first attempt.
    #[tokio::test]
    async fn a_retried_bifrost_fact_keeps_its_recorded_at() {
        let outbox = wyrd_runtime::outbox::Outbox::new(
            FailsOnce::default(),
            1,
            wyrd_runtime::outbox::OutboxLimits {
                items: 8,
                bytes: usize::MAX,
            },
        );
        let recorder = ObjectRecorder::default();
        recorder.bind(Arc::new(Arc::clone(&outbox)));
        let store = RecordedObjectStore::new(
            Arc::new(InMemory::new()),
            recorder,
            ObjectScope::Bifrost,
            StorageBackendKind::Local,
        );
        let tenant = DataTenantId::new_v7();
        store
            .put(
                &Path::from(format!("tenants/{tenant}/vala/spans/data/p.parquet")),
                PutPayload::from_static(b"rows"),
            )
            .await
            .expect("put succeeds");

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        assert_eq!(outbox.settle(deadline).await, 0, "the retry lands");
        let attempts = lock(&outbox.sink().0).clone();
        let [first, retried] = attempts.as_slice() else {
            panic!("one failed write and one retry: {attempts:?}");
        };
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(retried, first, "the retry re-sends the stamped fact");
    }
}
