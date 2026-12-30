//! Shared server-tier metric names and histogram bucket constants.
//!
//! Every extracted server crate records through the standard `metrics` facade
//! using these stable names; `wyrd-server::app::metrics` installs the backend
//! recorder and attaches bucket matchers using the same constants.

/// Histogram buckets (seconds) for request-duration metrics.
pub const REQUEST_DURATION_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Forge and Bifrost-query duration buckets shared by deployed processes and
/// the read-only benchmark capture.
pub const BIFROST_DURATION_BUCKETS: &[f64] = &[
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0,
    600.0, 1800.0,
];

/// Verification execution, queue, phase, and overhead buckets (seconds).
pub const VERIFICATION_DURATION_BUCKETS: &[f64] = &[
    0.0001, 0.00025, 0.0005, 0.00075, 0.0009, 0.001, 0.0025, 0.005, 0.0075, 0.009, 0.01, 0.025,
    0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0,
];

/// Source executions pinned by one group snapshot.
pub const VERIFICATION_GROUP_SOURCE_BUCKETS: &[f64] = &[
    1.0, 2.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0,
];

/// HTTP request counter.
pub const HTTP_REQUESTS_TOTAL: &str = "wyrd_http_requests_total";
/// Histogram of HTTP request latency in seconds.
pub const HTTP_REQUEST_DURATION_SECONDS: &str = "wyrd_http_request_duration_seconds";

/// Production-facing Forge task duration metric.
pub const BIFROST_FORGE_TASK_DURATION_SECONDS: &str = "bifrost_forge_task_duration_seconds";
/// Gate request latency observed at the public write/query boundary.
pub const BIFROST_GATE_REQUEST_DURATION_SECONDS: &str = "bifrost_gate_request_duration_seconds";
/// Gate query-stream lifetime from dispatch through terminal consumption.
pub const BIFROST_GATE_QUERY_STREAM_DURATION_SECONDS: &str =
    "bifrost_gate_query_stream_duration_seconds";
/// Scribe durable acknowledgement latency.
pub const BIFROST_SCRIBE_ACK_SECONDS: &str = "bifrost_scribe_ack_seconds";
/// Scribe ingress queue wait latency.
pub const BIFROST_SCRIBE_QUEUE_WAIT_SECONDS: &str = "bifrost_scribe_queue_wait_seconds";
/// Scribe execution-lane job latency.
pub const BIFROST_SCRIBE_LANE_JOB_SECONDS: &str = "bifrost_scribe_lane_job_seconds";
/// Scribe persistence publication latency.
pub const BIFROST_SCRIBE_PERSISTENCE_PUBLICATION_SECONDS: &str =
    "bifrost_scribe_persistence_publication_seconds";
/// Scribe physical WAL append latency.
pub const BIFROST_SCRIBE_WAL_APPEND_SECONDS: &str = "bifrost_scribe_wal_append_seconds";
/// Scribe physical WAL fsync latency.
pub const BIFROST_SCRIBE_WAL_FSYNC_SECONDS: &str = "bifrost_scribe_wal_fsync_seconds";
/// One outbox write, from dispatch to settlement, labelled by `outbox`.
pub const OUTBOX_WRITE_SECONDS: &str = "outbox_write_seconds";
/// Wyrd PostgreSQL tenant-pool acquisition latency.
pub const WYRD_POSTGRES_POOL_ACQUIRE_SECONDS: &str = "wyrd_postgres_pool_acquire_seconds";
/// Vala PostgreSQL tenant-pool acquisition latency.
pub const VALA_POSTGRES_POOL_ACQUIRE_SECONDS: &str = "vala_postgres_pool_acquire_seconds";
/// Shared storage operation latency.
pub const WYRD_STORAGE_OPERATION_DURATION_SECONDS: &str = "wyrd_storage_operation_duration_seconds";

/// Non-terminal Verifier runs and Operator dispatches, by `queue` and `status`.
pub const VERIFICATION_QUEUE_DEPTH: &str = "wyrd_verification_queue_depth";
/// Settled Verifier runs the last removal sweep kept in the queue, by the
/// `reason` each is held.
pub const VERIFICATION_RETAINED_JOBS: &str = "wyrd_verification_retained_jobs";
/// Seconds since the oldest of those runs settled, by `reason`; zero when it
/// holds none.
pub const VERIFICATION_RETAINED_OLDEST_SECONDS: &str = "wyrd_verification_retained_oldest_seconds";
/// Verifier executions currently in flight in this process, by `mode`.
pub const VERIFICATION_ACTIVE_RUNS: &str = "wyrd_verification_active_runs";
/// Settled queued attempts and admitted direct executions, by `mode`.
pub const VERIFICATION_RUN_ATTEMPTS_TOTAL: &str = "wyrd_verification_run_attempts_total";
/// Unsuccessful execution outcomes, by `mode` and `outcome`.
pub const VERIFICATION_RUN_FAILURES_TOTAL: &str = "wyrd_verification_run_failures_total";
/// Queued claim-to-settlement or direct entry-to-result latency.
pub const VERIFICATION_RUN_DURATION_SECONDS: &str = "wyrd_verification_run_duration_seconds";
/// How long a claimed Verifier run had been claimable before its claim.
pub const VERIFICATION_QUEUE_WAIT_SECONDS: &str = "wyrd_verification_queue_wait_seconds";
/// Run creation to durable terminal settlement.
pub const VERIFICATION_TRIGGER_TO_TERMINAL_SECONDS: &str =
    "wyrd_verification_trigger_to_terminal_seconds";
/// Overlapping phases of one execution.
pub const VERIFICATION_PHASE_DURATION_SECONDS: &str = "wyrd_verification_phase_duration_seconds";
/// Runtime overhead of one execution.
pub const VERIFICATION_OVERHEAD_SECONDS: &str = "wyrd_verification_overhead_seconds";
/// Verifier's own execution duration.
pub const VERIFICATION_VERIFIER_SECONDS: &str = "wyrd_verification_verifier_seconds";
/// Background submission duration until staged or refused.
pub const VERIFICATION_SUBMIT_SECONDS: &str = "wyrd_verification_submit_seconds";
/// Scheduler occurrences processed, by `outcome`.
pub const VERIFICATION_SCHEDULE_TICKS_TOTAL: &str = "wyrd_verification_schedule_ticks_total";
/// One Verifier block attempt inside the engine.
pub const VERIFICATION_BLOCK_DURATION_SECONDS: &str = vala_verify_eval::BLOCK_DURATION_SECONDS;
/// One verification queue or group-scheduling SQL operation.
pub const VERIFICATION_STORE_DURATION_SECONDS: &str =
    wyrd_sql::queries::verifier_executions::VERIFICATION_STORE_DURATION_SECONDS;
/// One scheduler pass or group handoff.
pub const VERIFICATION_SCHEDULE_PASS_SECONDS: &str = "wyrd_verification_schedule_pass_seconds";
/// Bifrost read pinning one group snapshot.
pub const VERIFICATION_GROUP_SNAPSHOT_SECONDS: &str = "wyrd_verification_group_snapshot_seconds";
/// Source executions pinned by one complete group snapshot.
pub const VERIFICATION_GROUP_SNAPSHOT_SOURCES: &str = "wyrd_verification_group_snapshot_sources";
/// Group handoffs left pending by a Wyrd-side blockage.
pub const VERIFICATION_GROUP_HANDOFFS_BLOCKED_TOTAL: &str =
    "wyrd_verification_group_handoffs_blocked_total";
/// Whether each verification runtime capability task is running.
pub const VERIFICATION_CAPABILITY_UP: &str = "wyrd_verification_capability_up";
/// Unexpected verification capability exits that were restarted.
pub const VERIFICATION_CAPABILITY_RESTARTS_TOTAL: &str =
    "wyrd_verification_capability_restarts_total";
/// Citation Index lookups, by `outcome`.
pub const CITATION_INDEX_LOOKUPS_TOTAL: &str = "wyrd_citation_index_lookups_total";
/// Operator deliveries currently holding an Operator permit in this process.
pub const OPERATOR_ACTIVE_DISPATCHES: &str = "wyrd_operator_active_dispatches";
/// Settled Operator delivery attempts, by `outcome`.
pub const OPERATOR_DISPATCH_ATTEMPTS_TOTAL: &str = "wyrd_operator_dispatch_attempts_total";
/// Claim-to-settlement latency of one Operator attempt, by `outcome`.
pub const OPERATOR_DISPATCH_DURATION_SECONDS: &str = "wyrd_operator_dispatch_duration_seconds";
/// Process resource plan gauges.
pub const PROCESS_RESOURCE_PLAN: &str = "wyrd_process_resource_plan";
/// User plus system CPU seconds of reaped child processes.
pub const PROCESS_REAPED_CHILDREN_CPU_SECONDS: &str = "wyrd_process_reaped_children_cpu_seconds";
/// Hosted Python operations currently active.
pub const VERIFICATION_HOSTED_OPERATIONS: &str = "wyrd_verification_hosted_operations";
/// Inputs retained by active hosted Python operations, in bytes.
pub const VERIFICATION_HOSTED_BYTES: &str = "wyrd_verification_hosted_bytes";
/// Hosted Python operations refused by the process, by `reason`.
pub const VERIFICATION_HOSTED_REFUSALS_TOTAL: &str = "wyrd_verification_hosted_refusals_total";
/// Hosted Python operation admission wait duration.
pub const VERIFICATION_HOSTED_WAIT_SECONDS: &str = "wyrd_verification_hosted_wait_seconds";
/// Checked-out Python workers, by `state`.
pub const VERIFICATION_PYTHON_WORKERS: &str = "wyrd_verification_python_workers";
/// Python worker lifecycle events, by `event`.
pub const VERIFICATION_PYTHON_WORKER_EVENTS_TOTAL: &str =
    "wyrd_verification_python_worker_events_total";
/// Governed gateway call arrival-to-handover duration.
pub const GATEWAY_DURATION_SECONDS: &str = "wyrd_gateway_duration_seconds";
/// Governed gateway call server overhead duration.
pub const GATEWAY_OVERHEAD_SECONDS: &str = "wyrd_gateway_overhead_seconds";
/// Governed gateway call provider exchange duration.
pub const GATEWAY_UPSTREAM_SECONDS: &str = "wyrd_gateway_upstream_seconds";
/// One request-path phase of a governed gateway call.
pub const GATEWAY_PHASE_DURATION_SECONDS: &str = "wyrd_gateway_phase_duration_seconds";
/// Governed gateway call receipt-to-settlement duration.
pub const GATEWAY_REQUEST_DURATION_SECONDS: &str = "wyrd_gateway_request_duration_seconds";
/// One provider attempt's wall-clock duration.
pub const GATEWAY_ATTEMPT_DURATION_SECONDS: &str = "wyrd_gateway_attempt_duration_seconds";
/// Governed gateway call receipt-to-first-byte duration.
pub const GATEWAY_TIME_TO_FIRST_BYTE_SECONDS: &str = "wyrd_gateway_time_to_first_byte_seconds";
/// Governed gateway call receipt-to-execution-start queue delay.
pub const GATEWAY_QUEUE_DELAY_SECONDS: &str = "wyrd_gateway_queue_delay_seconds";
/// Controlled wait of a governed gateway call, recorded while benchmarking.
pub const GATEWAY_WAIT_SECONDS: &str = "wyrd_gateway_wait_seconds";
/// One stage of a Scribe outbox write, by `stage`.
pub const SCRIBE_OUTBOX_STAGE_SECONDS: &str = "wyrd_scribe_outbox_stage_seconds";
/// Platform diagnostic records dropped before staging, by `reason`.
pub const PLATFORM_DIAGNOSTICS_DROPPED_TOTAL: &str = "wyrd_platform_diagnostics_dropped_total";
