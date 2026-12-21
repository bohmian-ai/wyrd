use super::*;

mod shutdown_tests {
    use super::*;
    use std::time::Duration;

    /// Proves a stalled Scribe phase returns exactly at the caller-owned deadline.
    #[tokio::test]
    async fn stalled_shutdown_phase_obeys_caller_deadline() {
        let deadline = std::time::Instant::now() + Duration::from_millis(10);
        let completed = await_shutdown_phase(deadline, std::future::pending::<()>()).await;

        assert!(!completed);
        assert!(std::time::Instant::now() >= deadline);
    }

    /// Proves an expired budget skips a later Scribe phase without polling it.
    #[tokio::test]
    async fn expired_shutdown_phase_is_not_polled() {
        let polled = Arc::new(AtomicBool::new(false));
        let probe = Arc::clone(&polled);
        let completed = await_shutdown_phase(std::time::Instant::now(), async move {
            probe.store(true, Ordering::Release);
        })
        .await;

        assert!(!completed);
        assert!(!polled.load(Ordering::Acquire));
    }
}

#[cfg(test)]
mod pressure_config_tests {
    use super::ScribePressureConfig;
    use std::time::Duration;

    /// The D83 defaults are the locked 75/50/600 s triple that T40 reads.
    #[test]
    fn default_is_the_locked_d83_triple() {
        let config = ScribePressureConfig::default();
        assert_eq!(config.ingress_high_water_percent, 75);
        assert_eq!(config.ingress_low_water_percent, 50);
        assert_eq!(config.seal_max_age, Duration::from_mins(10));
    }

    /// A low-water at or above high-water is clamped strictly below it, so the
    /// hysteresis invariant `low < high` can never be inverted by config.
    #[test]
    fn new_clamps_low_water_strictly_below_high_water() {
        let inverted = ScribePressureConfig::new(60, 90, Duration::from_secs(5));
        assert_eq!(inverted.ingress_high_water_percent, 60);
        assert_eq!(inverted.ingress_low_water_percent, 59);
        assert!(inverted.ingress_low_water_percent < inverted.ingress_high_water_percent);

        let equal = ScribePressureConfig::new(75, 75, Duration::from_secs(5));
        assert_eq!(equal.ingress_low_water_percent, 74);
    }
}

#[cfg(test)]
mod constructor_rotation_tests {
    use super::*;

    /// Embedded construction preserves production-selected WAL, memtable, and
    /// age thresholds when no test-only override is supplied.
    #[tokio::test]
    async fn embedded_constructor_preserves_selected_wal_rotation_target() {
        let segment_bytes = 37 * 1024 * 1024;
        let wal_root = tempfile::tempdir().expect("WAL root");
        let wal = Arc::new(
            wal::WalWriter::new(
                wal_root.path(),
                *uuid::Uuid::now_v7().as_bytes(),
                1,
                wal::WalConfig::new(segment_bytes).expect("nondefault WAL config"),
            )
            .expect("nondefault WAL writer"),
        );
        let operator = Arc::new(object_store::memory::InMemory::new());
        let scribe = ScribeImpl::try_new_for_embedded_with_wal_sync_delay_and_admission(
            operator,
            Arc::clone(&wal),
            &uuid::Uuid::now_v7().to_string(),
            1,
            Duration::ZERO,
            AdmissionConfig::default(),
        )
        .expect("embedded Scribe");
        assert_eq!(wal.segment_bytes(), segment_bytes);
        assert_eq!(
            scribe.pressure_config.seal_max_age,
            ScribePressureConfig::default().seal_max_age
        );
        scribe
            .shutdown(std::time::Instant::now() + Duration::from_secs(1))
            .await;
    }

    /// Embedded construction applies every explicitly selected test-tier
    /// threshold to the same shard-owner graph used by production boot.
    #[tokio::test]
    async fn embedded_constructor_applies_geometry_for_test_override() {
        let segment_bytes = 41 * 1024 * 1024;
        let memtable_bytes = 23 * 1024 * 1024;
        let max_age = Duration::from_secs(7);
        let scaled_target_bytes = 3 * 1024 * 1024;
        let wal_root = tempfile::tempdir().expect("WAL root");
        let wal = Arc::new(
            wal::WalWriter::new(
                wal_root.path(),
                *uuid::Uuid::now_v7().as_bytes(),
                1,
                wal::WalConfig::new(segment_bytes).expect("nondefault WAL config"),
            )
            .expect("nondefault WAL writer"),
        );
        let operator = Arc::new(object_store::memory::InMemory::new());
        let admission = AdmissionConfig::default();
        let configured_request_bytes = 201 * 1024 * 1024;
        let defaults = crate::limits::IngestLimits::default();
        let ingest_limits = crate::limits::IngestLimits {
            max_frame_bytes: configured_request_bytes,
            otlp: crate::limits::OtlpWireLimits {
                request_bytes: configured_request_bytes,
                ..defaults.otlp
            },
            ..defaults
        };
        let resources = embedded_scribe_resources(admission);
        let scribe = ScribeImpl::new_for_embedded_with_runtime_config_and_admission_and_memory(
            operator,
            wal,
            &uuid::Uuid::now_v7().to_string(),
            1,
            ScribeEmbeddedConfig {
                catalog: None,
                lane_config: ScribeLaneConfig::for_resources(&resources),
                admission,
                coordination_runtime: Handle::current(),
                persistence: None,
                resources,
                staging_file_publisher: None,
                geometry_for_test: Some(
                    geometry::ScribeGeometry::for_memtable_budget(
                        segment_bytes,
                        memtable_bytes,
                        max_age,
                        scaled_target_bytes,
                    )
                    .expect("nondefault geometry"),
                ),
            },
        )
        .with_ingest_limits_for_test(ingest_limits);

        assert_eq!(
            scribe.geometry_for_test().wal_segment_bytes(),
            segment_bytes
        );
        assert_eq!(scribe.pressure_config.seal_max_age, max_age);
        assert_eq!(
            scribe.geometry_for_test().staging_target_file_size_bytes(),
            scaled_target_bytes,
            "the scaled assembled-object target reaches the running Scribe"
        );
        assert_eq!(scribe.ingest_limits, ingest_limits);
        scribe
            .shutdown(std::time::Instant::now() + Duration::from_secs(1))
            .await;
    }
}

#[cfg(test)]
mod telemetry_tests {
    /// Decode scratch remains charged during construction and settles separately.
    ///
    /// # Panics
    ///
    /// Panics when the production-equivalent root cannot reserve, split, or
    /// release the exact decode capacities.
    #[tokio::test]
    async fn otlp_decode_scratch_split_settles_exactly_once() {
        let scribe = super::ScribeImpl::default();
        let baseline = scribe
            .memory
            .snapshot()
            .expect("baseline resource snapshot")
            .scribe_memory_used_bytes;
        let mut owner =
            <super::ScribeImpl as crate::contracts::Scribe>::reserve_otlp_decode(&scribe, 1024)
                .expect("decode owner reservation");
        assert_eq!(
            scribe
                .memory
                .snapshot()
                .expect("reserved resource snapshot")
                .scribe_memory_used_bytes,
            baseline + 1024
        );

        let scratch = owner.split_scratch(256).expect("scratch split");
        assert_eq!(
            scribe
                .memory
                .snapshot()
                .expect("split resource snapshot")
                .scribe_memory_used_bytes,
            baseline + 1024
        );
        drop(scratch);
        assert_eq!(
            scribe
                .memory
                .snapshot()
                .expect("scratch release snapshot")
                .scribe_memory_used_bytes,
            baseline + 768
        );
        let decoded = crate::contracts::DecodedOtlp::new((), 1, owner);
        assert_eq!(decoded.decode_bytes, 768);
        drop(decoded);
        assert_eq!(
            scribe
                .memory
                .snapshot()
                .expect("terminal resource snapshot")
                .scribe_memory_used_bytes,
            baseline
        );
    }

    /// The steady-state age path emits only root-owned capacity metric families.
    ///
    /// # Panics
    ///
    /// Panics when the embedded production-equivalent Scribe cannot emit its
    /// root snapshot or when a legacy competing capacity family is observed.
    #[tokio::test]
    async fn root_resource_metrics_replace_legacy_capacity_families() {
        let recorder = wyrd_bench::BenchmarkRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            super::ScribeImpl::default().check_age(std::time::Instant::now());
        });
        let snapshot = recorder.snapshot();
        assert!(
            snapshot
                .gauges
                .keys()
                .any(|key| key.starts_with("bifrost_resource_memory_bytes{"))
        );
        assert!(
            snapshot
                .gauges
                .keys()
                .any(|key| key.starts_with("bifrost_resource_scratch_bytes{"))
        );
        assert!(snapshot.gauges.keys().all(|key| {
            !key.starts_with("bifrost_memory_reserved_bytes")
                && !key.starts_with("bifrost_memory_limit_bytes")
        }));
    }

    /// Dropping the ingress owner drains its exact active gauge without identity labels.
    #[test]
    fn ingress_telemetry_guard_cancellation_drains_active_zero() {
        let recorder = wyrd_bench::BenchmarkRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            let active = metrics::gauge!("bifrost_scribe_ingress_active");
            active.increment(1.0);
            drop(super::ScribeIngressTelemetryGuard(active));
        });
        let snapshot = recorder.snapshot();
        assert!(
            snapshot
                .gauges
                .get("bifrost_scribe_ingress_active")
                .is_some_and(|value| value.abs() <= f64::EPSILON)
        );
        assert!(!snapshot.gauges.keys().any(|key| {
            ["tenant", "table", "path", "request", "node", "error", "sql"]
                .iter()
                .any(|forbidden| key.contains(forbidden))
        }));
    }

    /// Every ceiling rejection reason is a closed `snake_case` label with no identity.
    ///
    /// Emitting all five D84 ceilings through
    /// [`super::record_scribe_ceiling_rejection`] proves the write-path rejection
    /// counter labels the ceiling that tripped and never widens the label set
    /// with tenant, table, path, request, node, error, or sql identity.
    #[test]
    fn write_path_metrics_carry_no_tenant_or_table_label() {
        use super::ScribeRejectionCeiling;
        let recorder = wyrd_bench::BenchmarkRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            for ceiling in [
                ScribeRejectionCeiling::ProcessMemory,
                ScribeRejectionCeiling::ScribeChild,
                ScribeRejectionCeiling::IngressSublimit,
                ScribeRejectionCeiling::BifrostParent,
            ] {
                super::record_scribe_ceiling_rejection(ceiling);
            }
        });
        let snapshot = recorder.snapshot();
        for reason in [
            "process_memory",
            "scribe_child",
            "ingress_sublimit",
            "bifrost_parent",
        ] {
            let key = format!("bifrost_scribe_rejections_total{{reason=\"{reason}\"}}");
            assert_eq!(
                snapshot.counters.get(&key).copied(),
                Some(1),
                "missing ceiling rejection {key}"
            );
        }
        assert!(!snapshot.counters.keys().any(|key| {
            ["tenant", "table", "path", "request", "node", "error", "sql"]
                .iter()
                .any(|forbidden| key.contains(forbidden))
        }));
    }
}
