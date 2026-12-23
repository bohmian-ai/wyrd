//! The [`WriterPool`]: one [`Producer`] per destination table, keyed by
//! `(ClientScope, SinkKind, table)` and owned by [`crate::bifrost::Bifrost`].

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};

use arrow::record_batch::RecordBatch;
use arrow_schema::SchemaRef;
#[cfg(any(test, feature = "internal"))]
use wyrd_queue::ClientByteMetrics;
use wyrd_queue::{
    BatchSink, ClientByteBudget, ClientByteGuard, DurableBatchAck, Producer, QueueConfig,
    SealedBatchSender, WyrdQueueError,
};
use wyrd_spec::ids::CardUid;
#[cfg(any(test, feature = "internal"))]
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::ids::{RunId, TableVersion};

use crate::bifrost::scope::{ClientScope, SinkKind};
use crate::bifrost::table::WriterTable;

/// Pool key: the full `(ClientScope, SinkKind, table)` producer identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ProducerKey {
    scope: ClientScope,
    kind: SinkKind,
    table: String,
    table_version: TableVersion,
}

/// The client-tier producer pool behind [`crate::bifrost::Bifrost`].
///
/// One [`Producer`] is lazily constructed per distinct [`ProducerKey`] and
/// shared across calls; all producers drain into the one [`BatchSink`] the pool
/// owns (the sink routes by `SealedBatch.table`). Pooling by table is what lets
/// [`crate::bifrost::Bifrost::use_table`] swap the active write target without losing
/// the previous table's buffered rows: the swapped-away producer stays in the
/// pool and still drains on the next flush.
///
/// This type is crate-private. `Bifrost` is the public write door, and
/// `Bifrost::insert` propagates queue-full to its caller.
pub(crate) struct WriterPool {
    scope: ClientScope,
    sink: Arc<dyn BatchSink<ClientByteGuard>>,
    config: QueueConfig,
    budget: ClientByteBudget,
    producers: Mutex<HashMap<ProducerKey, Arc<Producer>>>,
    /// Rejects inserts once shutdown begins its terminal drain.
    closed: AtomicBool,
    /// Direct Arrow sends admitted under the producer-map lock and not yet settled.
    direct_sends: Mutex<usize>,
    /// Wakes shutdown whenever an admitted direct send settles.
    direct_settled: Condvar,
}

/// Point-in-time settlement accounting for one [`crate::bifrost::Bifrost`] client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BifrostMetrics {
    /// Producers currently registered under the handle pool.
    pub producers: usize,
    /// Bytes held by queued rows, sealed frames, and retained batches.
    pub owned_bytes: usize,
    /// Sealed batches not yet terminally acknowledged, cancelled, or poisoned.
    pub live_batches: usize,
    /// Ambiguous batches retained for a retry rather than released.
    pub retry_entries: usize,
    /// Flush or shutdown controls currently occupying producer command slots.
    pub pending_controls: usize,
    /// Lifetime rows every pooled producer refused at admission or discarded
    /// after terminal publication failure, including exhausted retries.
    pub dropped_rows: u64,
}

impl WriterPool {
    /// Build a pool over a resolved [`ClientScope`], a shared sink, and the
    /// producer tuning [`QueueConfig`].
    ///
    /// Production wraps a [`crate::bifrost::BifrostIngestSink`]; tests inject a
    /// `wyrd-queue` mock or a stall sink through the same seam.
    #[must_use]
    pub(crate) fn new(
        scope: ClientScope,
        sink: Arc<dyn BatchSink<ClientByteGuard>>,
        config: QueueConfig,
    ) -> Self {
        Self {
            scope,
            sink,
            config,
            budget: ClientByteBudget::for_config(&config),
            producers: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            direct_sends: Mutex::new(0),
            direct_settled: Condvar::new(),
        }
    }

    /// The scope every producer in this handle is keyed under.
    #[must_use]
    #[cfg(any(test, feature = "internal"))]
    pub(crate) fn scope(&self) -> &ClientScope {
        &self.scope
    }

    /// Number of distinct producers currently pooled.
    #[must_use]
    pub(crate) fn producer_count(&self) -> usize {
        self.producers.lock().expect("producer pool poisoned").len()
    }

    /// Returns the bounded ownership and control state for this client handle.
    ///
    /// This is a point-in-time telemetry view: concurrent inserts or background
    /// drains can change individual counters immediately after it is returned.
    /// A durable batch ACK reports zero bytes, batches, retry entries, and
    /// pending controls; an idle producer holds no bytes.
    ///
    /// # Panics
    ///
    /// Panics if the producer pool mutex is poisoned, which indicates an
    /// invariant-breaking panic in another handle operation.
    #[must_use]
    #[cfg(any(test, feature = "internal"))]
    pub(crate) fn metrics(&self) -> BifrostMetrics {
        let ClientByteMetrics {
            owned_bytes,
            live_batches,
            retry_entries,
        } = self.budget.metrics();
        let producers = self.producers.lock().expect("producer pool poisoned");
        BifrostMetrics {
            producers: producers.len(),
            owned_bytes,
            live_batches,
            retry_entries,
            pending_controls: producers
                .values()
                .filter(|producer| producer.has_pending_control())
                .count(),
            dropped_rows: producers
                .values()
                .map(|producer| producer.metrics().dropped)
                .sum(),
        }
    }

    /// Registers the observer told the row count of every loss this handle's
    /// producers settle; see [`ClientByteBudget::observe_losses`].
    #[cfg(any(test, feature = "internal"))]
    pub(crate) fn observe_losses(&self, observer: impl Fn(u64) + Send + Sync + 'static) {
        self.budget.observe_losses(observer);
    }

    /// Enqueue one row, **propagating** queue-full.
    ///
    /// On the first call for a `table` the producer is built from `schema`;
    /// later calls reuse the pooled producer, so the schema a table was first
    /// registered under is the one its batches are sealed with.
    ///
    /// Both correlation fields are optional. An omitted `subject_card_uid` becomes a
    /// null in the sealed batch, which the server stores against the
    /// authenticated principal with a null `subject_card_uid`.
    ///
    /// The queue-domain [`WyrdQueueError`] is propagated verbatim (rather than
    /// projected onto the shared catalog) so the client-tier code —
    /// `WYRD_CLIENT_429_QUEUE_FULL`, which has no dedicated catalog variant —
    /// survives to the caller. [`crate::bifrost::Bifrost`] wraps it in
    /// [`crate::bifrost::BifrostClientError::Queue`] at the public boundary.
    ///
    /// # Errors
    /// Returns any [`wyrd_queue::RowPreflight::prepare`] refusal before
    /// admission (reserved or undeclared key, type mismatch, unstorable
    /// Variant), and [`WyrdQueueError::QueueFull`] (code
    /// `WYRD_CLIENT_429_QUEUE_FULL`) when the producer's bounded channel is
    /// saturated or the pool has closed.
    pub(crate) fn insert(
        &self,
        table: &WriterTable,
        json: Vec<u8>,
        subject_card_uid: Option<CardUid>,
        run_id: Option<RunId>,
    ) -> Result<(), WyrdQueueError> {
        self.insert_rows(table, vec![json], subject_card_uid, run_id)
    }

    /// Enqueue every row of one logical record, or none of them, propagating
    /// queue-full.
    ///
    /// The multi-row counterpart to [`Self::insert`], for a record that
    /// projects to several rows sharing one correlation, such as a Drift
    /// observation's tall feature rows. A refusal admits no row, so the caller
    /// may resubmit the whole record without duplicating a prefix. The record
    /// is admitted under one PRODUCER span in the caller's trace, which the
    /// server's ingest span links to.
    ///
    /// # Errors
    /// Returns any [`wyrd_queue::RowPreflight::prepare`] refusal of any row
    /// before admission, [`WyrdQueueError::QueueFull`] when the pool has
    /// closed or the producer channel cannot take every row now,
    /// [`WyrdQueueError::Backpressure`] when the producer ceiling or byte
    /// budget cannot admit them, and [`WyrdQueueError::PayloadTooLarge`] when
    /// the record has more rows than the channel can ever hold.
    pub(crate) fn insert_rows(
        &self,
        table: &WriterTable,
        rows: Vec<Vec<u8>>,
        subject_card_uid: Option<CardUid>,
        run_id: Option<RunId>,
    ) -> Result<(), WyrdQueueError> {
        self.producer_for(table, table.user_schema())?.enqueue_rows(
            rows,
            subject_card_uid,
            run_id,
            crate::transport::trace::producer(table.fqn()),
        )
    }

    /// Enqueue one owned Arrow batch for `table` without awaiting publication.
    ///
    /// The batch shares the table's pooled producer, byte budget, and sink with
    /// JSON rows, but the producer seals it alone under its own stable batch
    /// identity and the originating `request_id`, if any. Durability follows the producer lifecycle: the batch is
    /// durable only after the background owner, [`Self::flush`], or
    /// [`Self::shutdown`] settles it.
    ///
    /// # Errors
    ///
    /// Returns [`WyrdQueueError::QueueFull`] when the pool has closed or the
    /// producer channel is full, and [`WyrdQueueError::Backpressure`] when the
    /// producer ceiling or handle byte budget cannot admit the batch.
    #[cfg(any(test, feature = "internal"))]
    pub(crate) fn enqueue_batch(
        &self,
        table: &WriterTable,
        batch: RecordBatch,
        request_id: Option<RequestId>,
    ) -> Result<(), WyrdQueueError> {
        self.producer_for(table, batch.schema_ref())?
            .enqueue_batch(batch, request_id)
    }

    /// Send one caller-built Arrow batch as its own durable batch.
    ///
    /// This deliberately bypasses the producer pool. A producer exists to
    /// accumulate and seal JSON rows; an Arrow batch arrives already sealed, so
    /// routing it through a producer would only delay it and risk coalescing it
    /// with buffered rows under a different identity. It is still charged
    /// against this handle's one byte budget and settles through this handle's
    /// one sink, so the accounting and transport contract are unchanged.
    ///
    /// Durability is complete when this resolves; unlike [`Self::insert`] there
    /// is nothing left for a later flush to do.
    ///
    /// Admission is decided under the producer-map lock [`Self::shutdown`]
    /// closes under, and an admitted send is counted until its future
    /// completes or is dropped, so shutdown either refuses this send or waits
    /// for it to release its batch and byte ownership.
    ///
    /// # Errors
    ///
    /// Returns [`WyrdQueueError::QueueFull`] once the pool has closed, and
    /// otherwise the encode, byte-envelope, or stable server refusal reported
    /// by [`SealedBatchSender::send`].
    ///
    /// # Cancellation
    ///
    /// Dropping the future releases its admission and any reserved ownership;
    /// a batch already handed to the sink may still have been committed, and a
    /// retry with a new call is a new batch identity.
    ///
    /// # Panics
    ///
    /// Panics if the producer pool or direct-send mutex is poisoned.
    pub(crate) async fn write_batch(
        &self,
        table: &WriterTable,
        batch: &RecordBatch,
    ) -> Result<(), WyrdQueueError> {
        let _admitted = DirectSendPermit::admit(self)?;
        SealedBatchSender::new(Arc::clone(&self.sink), self.budget.clone(), self.config)
            .send(table.fqn(), table.table_version(), batch)
            .await
            .map(|_| ())
    }

    /// Send the longest leading slice of `batch` that fits one frame as its
    /// own durable batch, returning its acknowledgement.
    ///
    /// The bounded counterpart of [`Self::write_batch`], admitted, charged
    /// and settled the same way; the acknowledged `rows` tell the caller how
    /// far through `batch` it has advanced.
    ///
    /// # Errors
    ///
    /// As [`Self::write_batch`], with the errors of
    /// [`SealedBatchSender::send_leading`].
    ///
    /// # Cancellation
    ///
    /// As [`Self::write_batch`].
    ///
    /// # Panics
    ///
    /// Panics if the producer pool or direct-send mutex is poisoned.
    pub(crate) async fn write_leading(
        &self,
        table: &WriterTable,
        batch: &RecordBatch,
    ) -> Result<DurableBatchAck, WyrdQueueError> {
        let _admitted = DirectSendPermit::admit(self)?;
        SealedBatchSender::new(Arc::clone(&self.sink), self.budget.clone(), self.config)
            .send_leading(table.fqn(), table.table_version(), batch)
            .await
    }

    /// Flush every pooled producer and wait for each sink acknowledgement.
    ///
    /// The producer set is snapshotted before blocking so concurrent inserts
    /// can continue to resolve their existing handles without holding the pool
    /// mutex across network IO. Every producer is attempted in deterministic
    /// table order even after an earlier producer reports an error.
    ///
    /// # Errors
    /// Returns the first [`WyrdQueueError`] reported by a producer flush after
    /// all producers have been attempted, including transport failures returned
    /// by the configured sink.
    ///
    /// # Panics
    /// Panics if the producer pool mutex is poisoned, which indicates an
    /// invariant-breaking panic in another handle operation.
    pub(crate) fn flush(&self) -> Result<(), WyrdQueueError> {
        let mut producers = self
            .producers
            .lock()
            .expect("producer pool poisoned")
            .iter()
            .map(|(key, producer)| (key.table.clone(), Arc::clone(producer)))
            .collect::<Vec<_>>();
        producers.sort_by(|left, right| left.0.cmp(&right.0));
        let mut first_error = None;
        for (_, producer) in producers {
            if let Err(error) = producer.flush()
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Drain every pooled producer and stop its background task.
    ///
    /// The handle closes and snapshots the producer registry under the one
    /// producer-map lock that admission also holds, so no producer can be
    /// created or returned after the snapshot. Once each producer enters its
    /// draining state, new rows are rejected and buffered rows are sent before
    /// this method returns. Direct Arrow sends admitted before closure are
    /// awaited until each settles. Terminally drained producers are removed;
    /// a producer still holding an ambiguous batch stays for a later shutdown
    /// retry.
    ///
    /// # Errors
    /// Returns the first [`WyrdQueueError`] reported by a producer shutdown
    /// after every producer has been stopped, including a failed terminal sink
    /// acknowledgement.
    ///
    /// # Panics
    /// Panics if the producer pool mutex is poisoned, which indicates an
    /// invariant-breaking panic in another handle operation.
    pub(crate) fn shutdown(&self) -> Result<(), WyrdQueueError> {
        let mut producers = {
            let pool = self.producers.lock().expect("producer pool poisoned");
            self.closed.store(true, Ordering::Release);
            pool.iter()
                .map(|(key, producer)| (key.table.clone(), Arc::clone(producer)))
                .collect::<Vec<_>>()
        };
        let mut direct_sends = self.direct_sends.lock().expect("direct sends poisoned");
        while *direct_sends > 0 {
            direct_sends = self
                .direct_settled
                .wait(direct_sends)
                .expect("direct sends poisoned");
        }
        drop(direct_sends);
        producers.sort_by(|left, right| left.0.cmp(&right.0));
        let mut first_error = None;
        for (_, producer) in producers {
            if let Err(error) = producer.shutdown()
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        self.producers
            .lock()
            .expect("producer pool poisoned")
            .retain(|_, producer| !producer.is_drained());
        first_error.map_or(Ok(()), Err)
    }

    /// Get-or-create the pooled producer for `(scope, Record, table,
    /// table_version)`.
    ///
    /// A newly described version gets its own producer, so rows already
    /// queued under an older version keep that version on every attempt.
    ///
    /// Closure is observed while holding the producer-map lock, the same lock
    /// [`Self::shutdown`] closes and snapshots under, so an admitted producer is
    /// always in the shutdown snapshot and a lookup after it is refused.
    ///
    /// # Errors
    ///
    /// Returns [`WyrdQueueError::QueueFull`] once the pool has closed, and the
    /// producer construction error otherwise.
    ///
    /// # Panics
    ///
    /// Panics if the producer pool mutex is poisoned.
    fn producer_for(
        &self,
        table: &WriterTable,
        schema: &SchemaRef,
    ) -> Result<Arc<Producer>, WyrdQueueError> {
        let kind = SinkKind::Record;
        let mut pool = self.producers.lock().expect("producer pool poisoned");
        if self.closed.load(Ordering::Acquire) {
            return Err(WyrdQueueError::QueueFull);
        }
        if let Some(producer) = pool.iter().find_map(|(key, producer)| {
            (key.scope == self.scope
                && key.kind == kind
                && key.table == table.fqn()
                && key.table_version == table.table_version())
            .then(|| Arc::clone(producer))
        }) {
            return Ok(producer);
        }
        let producer = Arc::new(Producer::with_budget(
            table.fqn(),
            table.table_version(),
            schema.clone(),
            Arc::clone(&self.sink),
            self.config,
            self.budget.clone(),
        )?);
        let key = ProducerKey {
            scope: self.scope.clone(),
            kind,
            table: table.fqn().to_owned(),
            table_version: table.table_version(),
        };
        pool.insert(key, Arc::clone(&producer));
        Ok(producer)
    }
}

/// One admitted direct Arrow send that [`WriterPool::shutdown`] must await.
///
/// Created only while the pool is open under the producer-map lock; dropping it,
/// on completion or cancellation, settles the admission and wakes shutdown.
struct DirectSendPermit<'pool> {
    /// The pool whose direct-send count this permit holds one unit of.
    pool: &'pool WriterPool,
}

impl<'pool> DirectSendPermit<'pool> {
    /// Admits one direct send unless shutdown has already closed the pool.
    ///
    /// # Errors
    ///
    /// Returns [`WyrdQueueError::QueueFull`] once the pool has closed.
    ///
    /// # Panics
    ///
    /// Panics if the producer pool or direct-send mutex is poisoned.
    fn admit(pool: &'pool WriterPool) -> Result<Self, WyrdQueueError> {
        let _producers = pool.producers.lock().expect("producer pool poisoned");
        if pool.closed.load(Ordering::Acquire) {
            return Err(WyrdQueueError::QueueFull);
        }
        *pool.direct_sends.lock().expect("direct sends poisoned") += 1;
        Ok(Self { pool })
    }
}

impl Drop for DirectSendPermit<'_> {
    /// Settles this admission and wakes a shutdown waiting for direct sends.
    fn drop(&mut self) {
        let mut direct_sends = self
            .pool
            .direct_sends
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *direct_sends -= 1;
        self.pool.direct_settled.notify_all();
    }
}

/// Admission and shutdown ordering over the shared producer-map lock.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ClientConfig;
    use crate::transport::HttpConfig;
    use arrow::array::Int64Array;
    use arrow_schema::{DataType, Field, Schema};
    use async_trait::async_trait;
    use std::sync::atomic::AtomicU64;
    use std::time::Duration;
    use tokio::sync::Notify;
    use wyrd_queue::{DurableBatchAck, MockSink, SealedBatch, SinkError};

    /// Sink that parks each send until the test releases it, counting acks.
    #[derive(Default)]
    struct ReleaseSink {
        /// Signalled once a send has reached the sink.
        started: Notify,
        /// Released by the test to let the parked send acknowledge.
        release: Notify,
        /// Sends acknowledged so far.
        acked: AtomicU64,
    }

    #[async_trait]
    impl BatchSink<ClientByteGuard> for ReleaseSink {
        /// Parks until released, then acknowledges `batch` durably.
        async fn send(
            &self,
            batch: &SealedBatch<ClientByteGuard>,
        ) -> Result<DurableBatchAck, SinkError> {
            self.started.notify_one();
            self.release.notified().await;
            self.acked.fetch_add(1, Ordering::SeqCst);
            Ok(DurableBatchAck {
                batch_id: batch.batch_id,
                rows: batch.rows,
            })
        }
    }

    /// Builds a pool over `sink` with a valid scope and default tuning.
    fn pool_over(sink: Arc<dyn BatchSink<ClientByteGuard>>) -> WriterPool {
        let config = ClientConfig {
            http: HttpConfig {
                base_url: "http://x".to_owned(),
                ..HttpConfig::default()
            },
            credential: Some("secret".to_owned().into()),
            ..ClientConfig::default()
        };
        WriterPool::new(
            ClientScope::from_config(&config).expect("scope"),
            sink,
            QueueConfig::default(),
        )
    }

    /// Shutdown waits for a direct Arrow send admitted before closure.
    ///
    /// The send is parked inside the sink while shutdown closes the pool; the
    /// sink is released only after closure is published and shutdown is shown
    /// still pending on the parked send. Shutdown must observe
    /// the acknowledgement and zero live ownership at the moment it returns, and
    /// a later direct send is refused before admission.
    ///
    /// # Panics
    ///
    /// Panics if shutdown returns before the admitted send settles, ownership
    /// outlives shutdown, or a post-closure send is admitted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_waits_for_admitted_direct_write() {
        let sink = Arc::new(ReleaseSink::default());
        let pool = Arc::new(pool_over(
            Arc::clone(&sink) as Arc<dyn BatchSink<ClientByteGuard>>
        ));
        let schema: SchemaRef =
            Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![1_i64]))],
        )
        .expect("batch");

        let writer = tokio::spawn({
            let pool = Arc::clone(&pool);
            let batch = batch.clone();
            let schema = Arc::clone(&schema);
            async move {
                pool.write_batch(
                    &WriterTable::new("direct", Arc::clone(&schema), TableVersion::INITIAL),
                    &batch,
                )
                .await
            }
        });
        sink.started.notified().await;

        let mut shutdown = tokio::task::spawn_blocking({
            let pool = Arc::clone(&pool);
            let sink = Arc::clone(&sink);
            move || {
                let result = pool.shutdown();
                (result, sink.acked.load(Ordering::SeqCst), pool.metrics())
            }
        });
        while !pool.closed.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut shutdown)
                .await
                .is_err(),
            "shutdown must not return while an admitted send is parked"
        );
        sink.release.notify_one();

        let (result, acked_at_return, metrics) = shutdown.await.expect("shutdown task");
        result.expect("shutdown succeeds");
        assert_eq!(acked_at_return, 1, "shutdown awaited the admitted send");
        assert_eq!(metrics.live_batches, 0);
        assert_eq!(metrics.owned_bytes, 0);
        assert_eq!(metrics.owned_bytes, 0);
        writer
            .await
            .expect("writer task")
            .expect("admitted send acknowledged");
        assert!(matches!(
            pool.write_batch(
                &WriterTable::new("late", Arc::clone(&schema), TableVersion::INITIAL),
                &batch
            )
            .await,
            Err(WyrdQueueError::QueueFull)
        ));
        assert!(matches!(
            pool.write_leading(
                &WriterTable::new("late", Arc::clone(&schema), TableVersion::INITIAL),
                &batch
            )
            .await,
            Err(WyrdQueueError::QueueFull)
        ));
        assert_eq!(sink.acked.load(Ordering::SeqCst), 1);
    }

    /// A producer lookup that crosses shutdown is either in the drained
    /// snapshot or refused, never created behind it.
    ///
    /// The test holds the producer-map lock while shutdown starts, proving
    /// closure is not observable until the lock is released; then a lookup
    /// arriving after shutdown's snapshot — the interleaving where an insert
    /// passed admission before shutdown — is refused without creating a
    /// producer. The row admitted before shutdown is durably acknowledged and
    /// no producer or dynamic ownership remains.
    ///
    /// # Panics
    ///
    /// Panics if shutdown misses the admitted row, a late lookup creates a
    /// producer, or ownership outlives shutdown.
    #[test]
    fn shutdown_and_producer_admission_share_the_pool_lock() {
        let sink = Arc::new(MockSink::new());
        let config = ClientConfig {
            http: HttpConfig {
                base_url: "http://x".to_owned(),
                ..HttpConfig::default()
            },
            credential: Some("secret".to_owned().into()),
            ..ClientConfig::default()
        };
        let pool = WriterPool::new(
            ClientScope::from_config(&config).expect("scope"),
            Arc::clone(&sink) as Arc<dyn BatchSink<ClientByteGuard>>,
            QueueConfig::default(),
        );
        let schema: SchemaRef =
            Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        pool.insert(
            &WriterTable::new("admitted", Arc::clone(&schema), TableVersion::INITIAL),
            br#"{"id": 1}"#.to_vec(),
            None,
            None,
        )
        .expect("row admitted before shutdown");

        std::thread::scope(|scope| {
            let guard = pool.producers.lock().expect("producer pool lock");
            let shutdown = scope.spawn(|| pool.shutdown());
            assert!(
                !pool.closed.load(Ordering::Acquire),
                "closure is only published under the producer-map lock"
            );
            drop(guard);
            shutdown
                .join()
                .expect("shutdown thread")
                .expect("shutdown drains the admitted row");
        });

        assert_eq!(
            sink.received().len(),
            1,
            "admitted row durably acknowledged"
        );
        assert!(matches!(
            pool.producer_for(
                &WriterTable::new("late", Arc::clone(&schema), TableVersion::INITIAL),
                &schema
            ),
            Err(WyrdQueueError::QueueFull)
        ));
        assert!(matches!(
            pool.insert(
                &WriterTable::new("late", Arc::clone(&schema), TableVersion::INITIAL),
                br#"{"id": 2}"#.to_vec(),
                None,
                None
            ),
            Err(WyrdQueueError::QueueFull)
        ));
        let metrics = pool.metrics();
        assert_eq!(metrics.producers, 0);
        assert_eq!(metrics.owned_bytes, 0);
        assert_eq!(metrics.live_batches, 0);
    }
}
