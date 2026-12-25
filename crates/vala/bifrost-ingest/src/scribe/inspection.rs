use super::{
    Arc, FetchLiveTailService, MemtableKey, Ordering, ScribeBucketMemorySnapshot, ScribeError,
    ScribeImpl, ScribeIngressCpuPool, ScribeInspectionSnapshot, admission, emit_memtable_gauges,
    memtable, persistence, stream_identity,
};
#[cfg(any(test, feature = "test-support"))]
use super::{HeldIngestStall, IngestStall, StagingBacklog};

impl ScribeImpl {
    /// Reports the staged backlog of one logical table, or of the whole pod
    /// when `table_name` is `None`, from the staging owner.
    ///
    /// Live members are every durable staged member not yet retired, ready
    /// or claimed; outstanding claims are taken and not yet settled. A pod
    /// without staging reports the empty backlog. Read-only.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the staging assembler lock is
    /// poisoned.
    #[cfg(any(test, feature = "test-support"))]
    pub fn staging_backlog_for_test(
        &self,
        table_name: Option<&str>,
    ) -> Result<StagingBacklog, ScribeError> {
        self.persistence
            .as_ref()
            .map_or(Ok(StagingBacklog::default()), |persistence| {
                persistence.staging_backlog_for_test(table_name)
            })
    }

    /// Install a one-shot test barrier at the public write seam.
    #[cfg(any(test, feature = "test-support"))]
    pub fn stall_next_ingest_for_test(&self) -> Arc<IngestStall> {
        self.stall_ingest_for_test(IngestStall::default())
    }

    /// Install a one-shot test barrier holding the next write into `table`,
    /// a fully qualified table name, and passing every other write.
    #[cfg(any(test, feature = "test-support"))]
    pub fn stall_next_ingest_into_for_test(&self, table: &str) -> Arc<IngestStall> {
        self.stall_ingest_for_test(IngestStall {
            table: Some(table.to_owned()),
            ..IngestStall::default()
        })
    }

    /// Install a test barrier pausing every write into `table`, a fully
    /// qualified table name, until the returned guard is released or dropped,
    /// and passing every other write.
    ///
    /// Use it where concurrent writers reach `table`: the one-shot
    /// [`Self::stall_next_ingest_into_for_test`] holds only the first.
    #[cfg(any(test, feature = "test-support"))]
    pub fn stall_ingest_into_until_released_for_test(&self, table: &str) -> HeldIngestStall {
        HeldIngestStall {
            stall: self.stall_ingest_for_test(IngestStall {
                table: Some(table.to_owned()),
                held: true,
                ..IngestStall::default()
            }),
            slot: Arc::clone(&self.ingest_stall),
        }
    }

    /// Arm `stall` as the barrier at the public write seam, replacing any
    /// barrier already armed.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn stall_ingest_for_test(&self, stall: IngestStall) -> Arc<IngestStall> {
        let stall = Arc::new(stall);
        if let Ok(mut current) = self.ingest_stall.lock() {
            *current = Some(Arc::clone(&stall));
        }
        stall
    }
    /// Aggregate per-shard memtable state into one pod-level snapshot.
    ///
    /// Pure read: it sums every shard's writable and immutable counters without
    /// touching admission or emitting telemetry, so both the admission-syncing
    /// [`Self::memtable_stats`] and the emission-only age scanner
    /// (`Scribe::check_age`) can share one aggregation without one path forcing
    /// the other's side effects.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a shard memtable snapshot cannot be read.
    pub(super) fn aggregate_memtable_stats(&self) -> Result<memtable::MemtableStats, ScribeError> {
        let mut stats = memtable::MemtableStats::default();
        for owner in self.shards.memtable_snapshots()? {
            stats.writable_rows += owner.stats.writable_rows;
            stats.writable_bytes += owner.stats.writable_bytes;
            stats.immutable_rows += owner.stats.immutable_rows;
            stats.immutable_bytes += owner.stats.immutable_bytes;
            stats.immutable_generations += owner.stats.immutable_generations;
            stats.pending_generations += owner.stats.pending_generations;
            stats.writable_buckets += owner.stats.writable_buckets;
            stats.immutable_buckets += owner.stats.immutable_buckets;
            if let Some(oldest) = owner.stats.oldest_unemitted_usage_at {
                stats.oldest_unemitted_usage_at = Some(
                    stats
                        .oldest_unemitted_usage_at
                        .map_or(oldest, |current| current.min(oldest)),
                );
            }
        }
        Ok(stats)
    }

    /// Return aggregate writable and immutable memtable state.
    ///
    /// This is a pure read. Admission's active counter also holds reservations
    /// for WAL-durable slices that are not yet in a memtable, so overwriting it
    /// from memtable totals here would erase those reservations and make their
    /// later release underflow. Only WAL recovery, before admission opens,
    /// reconciles the counters with memtable state.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a shard memtable snapshot cannot be read.
    pub fn memtable_stats(&self) -> Result<memtable::MemtableStats, ScribeError> {
        let stats = self.aggregate_memtable_stats()?;
        emit_memtable_gauges(&stats);
        Ok(stats)
    }

    /// Return the current pod-global admission counters.
    #[must_use]
    pub fn admission_snapshot(&self) -> admission::AdmissionSnapshot {
        self.admission.snapshot()
    }

    /// Return pod-global Bifrost memory accounting.
    #[must_use]
    pub fn memory_snapshot(&self) -> crate::resources::scribe_memory::MemorySnapshot {
        self.memory.memory_snapshot()
    }

    /// Return the bounded setup and ownership snapshot used by test harnesses.
    ///
    /// Governor totals are authoritative. Bucket and transient-shard
    /// attribution is retried for coherence, but under uninterrupted writes the
    /// method returns the latest independently sampled attribution rather than
    /// failing an otherwise valid operational inspection.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when memtable statistics or per-shard owner
    /// snapshots cannot be collected.
    pub fn inspection_snapshot(&self) -> Result<ScribeInspectionSnapshot, ScribeError> {
        let stats = self.memtable_stats()?;
        let mut coherent = None;
        let mut latest = None;
        for _ in 0..64 {
            let before = self.memory.memory_snapshot();
            let owner_snapshots = self.shards.memtable_snapshots()?;
            let transient_by_shard = self.memory.shard_snapshot(self.shards.shard_count());
            let encoder_memory = self.ingress_cpu.encoders().charged_bytes();
            let memory = self.memory.memory_snapshot().with_ingress_watermarks(
                self.pressure_config.ingress_high_water_percent,
                self.pressure_config.ingress_low_water_percent,
            );
            let bucket_total = owner_snapshots
                .iter()
                .flat_map(|snapshot| &snapshot.bucket_memory)
                .map(|bucket| bucket.writable_bytes.saturating_add(bucket.immutable_bytes))
                .sum::<usize>();
            let transient_total = transient_by_shard.iter().sum::<usize>();
            latest = Some((
                memory,
                owner_snapshots.clone(),
                transient_by_shard.clone(),
                encoder_memory,
            ));
            if before.total_bytes() == memory.total_bytes()
                && bucket_total
                    .saturating_add(transient_total)
                    .saturating_add(encoder_memory)
                    == memory.total_bytes()
            {
                coherent = Some((memory, owner_snapshots, transient_by_shard, encoder_memory));
                break;
            }
            std::hint::spin_loop();
        }
        let (memory, owner_snapshots, transient_by_shard, encoder_memory) =
            coherent.or(latest).ok_or_else(|| ScribeError::Internal {
                detail: "inspection could not read bucket and shard ownership".to_owned(),
            })?;
        let mut memory_by_shard = vec![0_usize; self.shards.shard_count()];
        let mut memory_by_bucket = Vec::new();
        for (shard, snapshot) in owner_snapshots.into_iter().enumerate() {
            for bucket in snapshot.bucket_memory {
                let bytes = bucket.writable_bytes.saturating_add(bucket.immutable_bytes);
                memory_by_shard[shard] = memory_by_shard[shard].saturating_add(bytes);
                memory_by_bucket.push(ScribeBucketMemorySnapshot {
                    seal_key: bucket.seal_key,
                    writable_bytes: bucket.writable_bytes,
                    immutable_bytes: bucket.immutable_bytes,
                });
            }
        }
        for (shard, bytes) in transient_by_shard.iter().enumerate() {
            memory_by_shard[shard] = memory_by_shard[shard].saturating_add(*bytes);
        }
        Ok(ScribeInspectionSnapshot {
            shard_task_count: self.shards.shard_count(),
            shard_channel_count: self.shards.shard_count(),
            open_wal_stream_count: self.wal.open_stream_count(),
            queued_items: self.shards.pending_items(),
            writable_bucket_count: stats.writable_buckets,
            immutable_bucket_count: stats.immutable_buckets,
            memory_by_category: memory.categories,
            memory_by_shard,
            transient_memory_by_shard: transient_by_shard,
            encoder_memory,
            memory_by_bucket,
            total_accounted_memory: memory.total_bytes(),
            parent_used_memory: memory.bifrost_total_bytes,
            parent_memory_limit: memory.bifrost_limit_bytes,
            scribe_used_memory: memory.scribe_total_bytes,
            scribe_memory_limit: memory.scribe_limit_bytes,
            ingress_used_memory: memory.ingress_occupancy_bytes,
            ingress_memory_limit: memory.ingress_limit_bytes,
            ingress_high_water_memory: memory.ingress_high_water_bytes,
            ingress_low_water_memory: memory.ingress_low_water_bytes,
        })
    }

    /// Makes the WAL's device report no physical free space for test probes.
    ///
    /// Every new WAL or stage growth is then refused by the volume governor's
    /// real admission check, before WAL mutation and without ACK, until
    /// [`Self::clear_wal_disk_full_injection_for_test`] returns the space.
    #[cfg(any(test, feature = "test-support"))]
    pub fn trip_wal_disk_full_for_test(&self) {
        self.wal.set_device_full_for_test(true);
    }

    /// Returns the injected device's free space so admission resumes.
    #[cfg(any(test, feature = "test-support"))]
    pub fn clear_wal_disk_full_injection_for_test(&self) {
        self.wal.set_device_full_for_test(false);
    }

    /// Fails the next WAL sync after its record bytes are written.
    ///
    /// Durability of those bytes is then unknown, so the WAL faults: the
    /// write gets no ACK and Scribe stays unready until restart replay.
    #[cfg(any(test, feature = "test-support"))]
    pub fn trip_wal_sync_fault_for_test(&self) {
        self.wal.trip_sync_failure_for_test();
    }

    /// Returns the bounded CPU pool used by Scribe's ingest materialization.
    #[must_use]
    pub fn ingress_cpu_pool(&self) -> ScribeIngressCpuPool {
        self.ingress_cpu.clone()
    }

    /// Row count in the writable bucket for `key` on this pod; 0 if no bucket.
    #[must_use]
    pub fn memtable_row_count(&self, key: &MemtableKey) -> usize {
        self.shards
            .memtable_snapshots()
            .ok()
            .into_iter()
            .flatten()
            .flat_map(|snapshot| snapshot.bucket_memory)
            .find(|bucket| bucket.seal_key == *key)
            .map_or(0, |bucket| bucket.row_count)
    }

    /// Freezes every active bucket and waits until each is a durable staged member.
    ///
    /// This is the freeze of [`Self::flush_staged`] taken on its own, under a
    /// staging hold ([`crate::scribe::staging_runtime::ScribeStagingRuntime::hold_staging`]):
    /// every generation it freezes stages as a member, even one at or above
    /// the direct-publication floor, so it publishes nothing and a caller can
    /// read rows served by staged runs before anything publishes them. Shards
    /// freeze one after another, so only rows acknowledged before the call are
    /// guaranteed to move. Returns the writable rows it froze.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a shard cannot freeze its writable
    /// generations; those rows stay appendable and WAL-authoritative.
    pub async fn stage_writable(&self) -> Result<usize, ScribeError> {
        let staging = self
            .persistence
            .as_ref()
            .and_then(|persistence| persistence.staging_runtime());
        let _held = staging.as_deref().map(|staging| staging.hold_staging());
        self.freeze_writable().await
    }

    /// Freezes every active bucket and waits until each is durable: a staged
    /// member, or a direct claim once it reaches the direct floor.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a shard cannot freeze its writable
    /// generations; those rows stay appendable and WAL-authoritative.
    pub(super) async fn freeze_writable(&self) -> Result<usize, ScribeError> {
        let rows = self.shards.flush_all().await?;
        self.shards.drain().await;
        if let Some(persistence) = &self.persistence {
            persistence.drain().await;
        }
        Ok(rows)
    }

    /// Flushes every active bucket through the staged and claim lifecycle.
    ///
    /// This is the one flush: it drives the same path a full pod does, so what
    /// it produces is what production produces. Every active bucket freezes
    /// into its shard's persistence queue, the accepted generations become
    /// durable staged members, and the ready members that target and dwell
    /// would still hold publish as residue claims.
    ///
    /// The flush finishes the lifecycle it started: once the claims are
    /// published it retires the committed generations, so ownership of their
    /// Arrow copies is released before it returns rather than on the next age
    /// tick.
    ///
    /// Returns the number of claims published, which is zero for a pod with
    /// nothing staged rather than an error.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a shard cannot flush, when a residue claim
    /// cannot be taken, merged, or published, or when a shard cannot run the
    /// retirement pass. Members that did not publish stay durable and staged
    /// and the WAL stays authoritative for their rows, so the caller may retry.
    pub async fn flush_staged(&self) -> Result<usize, ScribeError> {
        self.freeze_writable().await?;
        // Retire staged WAL segments before publication so side-effect writes
        // (e.g. `usage_hourly`) open a fresh segment instead of pinning this one.
        self.shards.drain().await;
        self.shards.retire_committed().await?;
        let Some(persistence) = &self.persistence else {
            return Ok(0);
        };
        let published = persistence
            .publish_residue(crate::scribe::assembly::ClaimCause::Drain)
            .await?;
        self.shards.drain().await;
        self.shards.retire_committed().await?;
        Ok(published)
    }

    /// Replays eligible WAL sequentially through the bounded filesystem lane.
    ///
    /// Readiness remains false until every restored shard result, manifest
    /// advance, and WAL retirement settles. Receipt cleanup does not gate it:
    /// the background cleaner's first completed sweep admits fresh writes, so
    /// a blocked sweep leaves writes busy while recovered rows are served.
    /// Shutdown requests cancellation
    /// between records; an already-started shard settlement completes first.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for bounded discovery or admission refusal,
    /// corrupt or contradictory WAL, cancellation, shard restoration failure,
    /// manifest advancement failure, or WAL retirement failure.
    pub async fn replay_wal_async(&self) -> Result<usize, ScribeError> {
        let started = std::time::Instant::now();
        self.recovery_ready.store(false, Ordering::Release);
        if self.recovery_cancelled.load(Ordering::Acquire) {
            return Err(ScribeError::Internal {
                detail: "WAL replay cancelled".to_owned(),
            });
        }
        if let Some(persistence) = &self.persistence {
            self.restore_staging_before_replay(persistence).await?;
        }
        let result = self
            .wal_io
            .submit(
                crate::scribe::execution_lanes::ScribeWalIoOp::ReplayDirectoryStream {
                    path: self.wal.base_dir().to_path_buf(),
                    wal: Arc::clone(&self.wal),
                    recovery_stream: self.stream,
                    shard_senders: self.shards.replay_senders(),
                    memory: self.memory.clone(),
                    cancelled: Arc::clone(&self.recovery_cancelled),
                    fences: self.fence_operator.as_ref().map(|operator| {
                        crate::scribe::replay::ReplayFences::new(
                            operator.clone(),
                            tokio::runtime::Handle::current(),
                        )
                    }),
                },
            )
            .await;
        let result = self.settle_replay(result);
        if result.is_ok() {
            self.recovery_ready.store(true, Ordering::Release);
            metrics::histogram!("bifrost_scribe_replay_seconds")
                .record(started.elapsed().as_secs_f64());
        }
        result
    }

    /// Settles persistence state WAL replay depends on: reconciles staged
    /// publications, restores staged members, restores publication
    /// revisions, and resumes durable staging claims, in that order.
    ///
    /// # Errors
    ///
    /// Returns the first reconciliation, restoration, or resumption failure.
    pub(super) async fn restore_staging_before_replay(
        &self,
        persistence: &persistence::PersistenceRuntime,
    ) -> Result<(), ScribeError> {
        let _reconciled = self.restore_staged_members(persistence).await?;
        persistence.restore_publication_revisions().await?;
        let emitter_ready = self
            .usage_emitter
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        if emitter_ready || !persistence.requires_usage_emitter() {
            let resumed = persistence.resume_staging_claims().await?;
            tracing::debug!(
                resumed,
                stream = %self.stream,
                "Scribe durable claims resumed before WAL replay"
            );
        }
        Ok(())
    }

    /// Reconciles staged publications, then restores the staged members the
    /// reconciliation leaves to WAL replay, returning the reconciled set so
    /// the caller preserves its drop lifetime across subsequent recovery steps.
    ///
    /// # Errors
    ///
    /// Returns the reconciliation or restoration failure.
    pub(super) async fn restore_staged_members(
        &self,
        persistence: &persistence::PersistenceRuntime,
    ) -> Result<std::collections::HashSet<String>, ScribeError> {
        // Publications reconcile first: a direct claim that crashed after
        // its manifest became durable is settled by whether that
        // publication committed, which staging recovery must know before
        // it decides the claim's WAL range.
        let reconciled = persistence.recover_staged_publications().await?;
        tracing::debug!(
            recovered = reconciled.len(),
            stream = %self.stream,
            "Scribe staged publications reconciled before WAL replay"
        );
        let restored = persistence.restore_staging(&reconciled).await?;
        persistence
            .cleanup_reconciled_publications(&reconciled)
            .await?;
        tracing::debug!(
            restored,
            stream = %self.stream,
            "Scribe staged members restored before WAL replay"
        );
        Ok(reconciled)
    }

    /// Projects the WAL I/O lane's replay result onto the rows restored,
    /// logging recovery completion or failure.
    ///
    /// # Errors
    ///
    /// Returns the lane's replay error, an internal error for a result of the
    /// wrong kind, and a memtable statistics failure.
    pub(super) fn settle_replay(
        &self,
        result: Result<crate::scribe::execution_lanes::ScribeWalIoResult, ScribeError>,
    ) -> Result<usize, ScribeError> {
        match result {
            Ok(crate::scribe::execution_lanes::ScribeWalIoResult::ReplayStreamCompleted {
                restored,
                retirement_high_water,
            }) => {
                self.memtable_stats()?;
                tracing::info!(
                    restored,
                    retirement_high_water,
                    stream = %self.stream,
                    "Scribe WAL recovery completed"
                );
                Ok(restored)
            }
            Ok(_) => Err(ScribeError::Internal {
                detail: "WAL IO lane returned the wrong replay result".to_owned(),
            }),
            Err(error) => {
                let memory = self.memory.memory_snapshot();
                tracing::error!(
                    stage = "replay_stream",
                    purpose = "scribe_replay",
                    error = %error,
                    scribe_current_bytes = memory.scribe_total_bytes,
                    scribe_limit_bytes = memory.scribe_limit_bytes,
                    bifrost_current_bytes = memory.bifrost_total_bytes,
                    bifrost_limit_bytes = memory.bifrost_limit_bytes,
                    "Scribe WAL recovery failed"
                );
                Err(error)
            }
        }
    }

    /// Construct the pod-local typed tail reader.
    ///
    /// Every reader shares this Scribe's retained captures.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] when the node id is not a UUID.
    pub fn tail_service(&self) -> Result<FetchLiveTailService, ScribeError> {
        let node_id =
            uuid::Uuid::parse_str(&self.node_id).map_err(|error| ScribeError::Internal {
                detail: format!("invalid Scribe node_id: {error}"),
            })?;
        let stream = stream_identity::StreamIdentity::new(
            stream_identity::NodeId::new(node_id),
            stream_identity::WriterEpoch::new(self.writer_epoch),
        );
        Ok(FetchLiveTailService::with_runtime(
            stream,
            Arc::clone(&self.shards),
            Arc::clone(&self.hot_sources),
            Arc::clone(&self.tail_captures),
        ))
    }
}
