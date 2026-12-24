//! ClickHouse ClickBench benchmark runner for Bifrost.
//!
//! Downloads ClickBench's official monolithic `hits.parquet` (or partitioned
//! `hits_{0..N-1}.parquet` for `--files < 100` smoke runs), normalizes its
//! 105-column schema for Apache Iceberg, ingests all rows through
//! `Bifrost::bulk_load` (or `Bifrost::write_batch` + Scribe + Forge compaction
//! under `--tuned`) into `bifrost.datasets.hits` with `fsync`/`sync` inside
//! the timed load window, measures cold `startup_time` (median of 3 restarts),
//! runs the 43 official ClickBench SQL queries with per-query
//! `stop -> flush-caches.sh -> start -> TRIES=3` (1 true cold + 2 hot), and
//! records final post-query on-disk `data_size`.

use arrow::array::{Array, ArrayRef, RecordBatch};
use arrow::compute::{
    CastOptions, SortColumn, SortOptions, cast, cast_with_options, concat_batches,
    lexsort_to_indices, take,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use futures_util::StreamExt as _;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use wyrd_capacity::experiment::Role;
use wyrd_capacity::profile::{HeapProfiler, ProfileNote, Profiler, SAMPLY, SYMBOLS};
use wyrd_capacity::release_server::{Host, LocalServer};
use wyrd_client::bifrost::{Bifrost, BifrostOptions, BulkLoadOptions, TableConfig};
use wyrd_client::transport::trace::with_caller_trace;
use wyrd_spec::vala::api::{
    BifrostQueryRequest, BifrostTableName, NullOrderWire, PhysicalLayoutWire, SortDirectionWire,
    SortKeyWire,
};

#[path = "hardware_perf.rs"]
pub(crate) mod hardware_perf;
#[path = "clickbench_modes.rs"]
pub mod modes;
#[path = "work_diagnostics.rs"]
pub(crate) mod work_diagnostics;
#[path = "work_reports.rs"]
pub(crate) mod work_reports;

use hardware_perf::{HardwareCountersReport, HardwarePerfCollector};
use modes::{
    ALLOCATIONS_SCHEMA_VERSION, ClickBenchAllocationsArtifact, ClickBenchRunManifest,
    RUN_MANIFEST_SCHEMA_VERSION, RepetitionManifestEntry, TimedOutcome, create_immutable_run_dir,
    default_run_id, file_sha256_hex, immutable_run_dir, parse_clickbench_profile_mode,
    parse_query_list, run_with_ctrl_c_token, select_exclusive_mode, time_request_before_processing,
    validate_run_id, workload_slug, write_allocations_artifact, write_run_manifest,
};
pub use modes::{ClickBenchMode, ReuseRegime};

use work_diagnostics::{
    WorkDiagnosticsCollector, generate_trace_context, load_work_diagnostics_json,
    write_work_diagnostics_json,
};
use work_reports::{
    FourMemoryFamiliesReport, ReportProvenance, RuntimeMemoryCapture, build_work_and_memory_report,
    finalize_runtime_memory_capture, open_allocation_window, write_work_and_memory_json,
};

/// Official ClickBench monolithic `hits.parquet` dataset URL.
const CLICKBENCH_SINGLE_PARQUET_URL: &str =
    "https://datasets.clickhouse.com/hits_compatible/hits.parquet";

/// Base URL of ClickBench's 100-file partitioned Parquet dataset (used when
/// `--files < 100` or an existing partitioned `--data-dir` is supplied).
const CLICKBENCH_BASE_URL: &str =
    "https://datasets.clickhouse.com/hits_compatible/athena_partitioned";

/// Official ClickBench exact full-dataset row count (`99,997,497`).
const EXPECTED_FULL_CLICKBENCH_ROWS: u64 = 99_997_497;

/// Official ClickBench partial-load guard: the full 100M-row `hits` dataset
/// never compresses below 5 GB on disk.
const MIN_FULL_CLICKBENCH_DATA_BYTES: u64 = 5_000_000_000;

/// Total number of partitions in ClickBench's official `hits_partitioned` dataset.
const TOTAL_PARTITIONS: usize = 100;

/// Total number of official ClickBench queries (`Q0..=Q42`).
pub const TOTAL_QUERIES: usize = 43;

/// Default number of runs per query (1 cold + 2 hot), matching ClickBench.
const DEFAULT_RUNS: usize = 3;

/// Per-query execution deadline in milliseconds (300 s, matching ClickBench).
const QUERY_DEADLINE_MS: i64 = 300_000;

/// Target Bifrost table FQN for ClickBench's `hits` dataset.
const HITS_TABLE: &str = "bifrost.datasets.hits";

/// Rows per Arrow batch streamed from Parquet into `Bifrost::bulk_load` or
/// `Bifrost::write_batch`.
const INGEST_BATCH_ROWS: usize = 65_536;

/// Target maximum decoded Arrow in-memory bytes per `Bifrost::bulk_load` IPC
/// frame (half of the server's 128 MiB `max_decoded_frame_bytes` cap) so
/// standard 65,536-row ClickBench batches (~45–60 MiB) stream without
/// triggering a 105-column `compact_batch_slice` copy, while skewed batches
/// still stay well below the server limit.
const MAX_BULK_BATCH_BYTES: usize = 64 * 1024 * 1024;

/// Target maximum Arrow in-memory bytes per `--tuned` `write_batch` RPC so
/// wide 105-column ClickBench batches stay well below gRPC `max_message_bytes`
/// after LZ4 wire compression.
const MAX_INGEST_BATCH_BYTES: usize = 16 * 1024 * 1024;

/// Maximum concurrent Parquet file downloads.
const DOWNLOAD_CONCURRENCY: usize = 8;

/// Maximum concurrent `write_batch` RPCs in flight during `--tuned` load.
const TUNED_INGEST_CONCURRENCY: usize = 4;

/// Maximum Parquet partition files decoded concurrently into the ingest queue.
const FILE_READ_CONCURRENCY: usize = 6;

/// Bounded queue capacity between concurrent Parquet readers and RPC senders.
const INGEST_QUEUE_CAPACITY: usize = 16;

/// Canonical ClickBench canary query families (`F1`–`F6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanaryFamily {
    /// Scalar aggregation and metadata (`2,3,29,0`).
    F1,
    /// DISTINCT aggregations (`4,5,8,2`).
    F2,
    /// Grouping and riders (`10,13,18,33,7`).
    F3,
    /// Predicates and dictionary evaluation (`20,19,21,1`).
    F4,
    /// Ordered Top-K and late gathering (`23,24,26,20`).
    F5,
    /// Expressions and filtered grouping (`28,27,37,39,33`).
    F6,
}

impl CanaryFamily {
    /// Parses a canary family name (`F1`–`F6`, case-insensitive).
    ///
    /// # Errors
    ///
    /// Returns a fail-closed error listing the valid families when `name` is unknown.
    pub fn parse(name: &str) -> Result<Self, String> {
        match name.trim().to_ascii_uppercase().as_str() {
            "F1" => Ok(Self::F1),
            "F2" => Ok(Self::F2),
            "F3" => Ok(Self::F3),
            "F4" => Ok(Self::F4),
            "F5" => Ok(Self::F5),
            "F6" => Ok(Self::F6),
            other => Err(format!(
                "unknown canary family '{other}'; expected one of F1, F2, F3, F4, F5, F6"
            )),
        }
    }

    /// Returns the exact ordered ClickBench query indices for this canary family.
    #[must_use]
    pub const fn queries(self) -> &'static [usize] {
        match self {
            Self::F1 => &[2, 3, 29, 0],
            Self::F2 => &[4, 5, 8, 2],
            Self::F3 => &[10, 13, 18, 33, 7],
            Self::F4 => &[20, 19, 21, 1],
            Self::F5 => &[23, 24, 26, 20],
            Self::F6 => &[28, 27, 37, 39, 33],
        }
    }
}

/// Table schema, layout, and tenant context captured during dataset load for
/// persisting the versioned `--keep-state` manifest.
#[derive(Debug, Clone)]
pub(super) struct LoadedTableContext {
    /// Normalized Arrow schema registered on `bifrost.datasets.hits`.
    pub(super) target_schema: SchemaRef,
    /// Declared physical layout applied when registering `bifrost.datasets.hits`.
    pub(super) physical_layout: PhysicalLayoutWire,
    /// Server-provisioned tenant id owning the loaded table.
    pub(super) tenant_id: String,
}

/// Execution scope for one ClickBench invocation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ClickBenchRunMode {
    /// Load (or reuse saved state) and execute the ClickBench query suite.
    #[default]
    Full,
    /// Load, compact, and persist state under `--keep-state` without running queries.
    LoadOnly,
}

/// Server lifecycle isolation across ClickBench queries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ColdRunIsolation {
    /// Restart `wyrd-server` and flush OS page caches before every query so
    /// repetition 1 of every query is a true cold run (official ClickBench).
    #[default]
    PerQueryRestart,
    /// Reuse one server process across all queries (`--shared-server` or
    /// single-PID diagnostic/profiler modes; non-official, tagged `"no-cold"`).
    SharedServer,
}

/// Parsed CLI configuration for `capacity clickbench`.
#[derive(Debug, Clone, Default)]
pub struct ClickBenchConfig {
    /// Number of ClickBench partition files to download and load (`1..=100`).
    pub files: usize,
    /// Optional subset of query indices (`0..=42`); `None` runs all 43 queries.
    pub queries: Option<Vec<usize>>,
    /// Number of runs per query (default `3`: 1 cold + 2 hot).
    pub runs: usize,
    /// Persistent local directory caching downloaded `hits_*.parquet` files.
    pub data_dir: PathBuf,
    /// Optional directory where loaded Parquet storage + Postgres dump are kept
    /// (never deleted at exit) for fast subsequent `--reuse-state` runs.
    pub keep_state: Option<PathBuf>,
    /// Optional pre-loaded state directory produced by `--keep-state` to reuse
    /// directly, skipping download and ingest.
    pub reuse_state: Option<PathBuf>,
    /// Execution mode (`Full` or `LoadOnly` when `--load-only` is passed).
    pub run_mode: ClickBenchRunMode,
    /// Whether to cross-check query results against local DataFusion.
    pub verify: bool,
    /// Whether to enable tuned ClickBench layout (`Balanced` Vortex
    /// compression / `LZ4_RAW` Parquet compression,
    /// `(CounterID, EventDate, UserID, EventTime)` sort order, Bloom filters on
    /// high-cardinality filter columns, and Forge compaction).
    pub tuned: bool,
    /// Server lifecycle isolation across queries (`--cold-per-query`).
    pub cold_isolation: ColdRunIsolation,
    /// Whether to permit a dirty git working tree.
    pub allow_dirty: bool,
    /// Exclusive measurement mode for this invocation.
    pub mode: ClickBenchMode,
    /// Optional caller-supplied unique run identity for immutable artifact paths.
    pub run_id: Option<String>,
    /// Optional declared cache/reuse regime (`disabled` or `enabled`).
    pub reuse_regime: Option<ReuseRegime>,
    /// Optional matched diagnostic control `work_diagnostics.json` artifact for
    /// computing cold/warm work deltas.
    pub control_diagnostics: Option<PathBuf>,
    /// Optional reference `hardware_counters.json` for hardware comparison ratios.
    pub control_hardware: Option<PathBuf>,
}

impl ClickBenchConfig {
    /// Returns `true` when Oracle work-diagnostics capture should be enabled
    /// for the server and query runner (`--diagnostics` or `--profile cpu`).
    #[must_use]
    pub const fn work_diagnostics_enabled(&self) -> bool {
        self.mode.work_diagnostics_enabled()
    }
}

/// Metrics recorded during the ClickBench load & publish phase.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LoadMetrics {
    /// Total wall-clock seconds for table registration, batch ingest, and publish.
    pub load_time_secs: f64,
    /// Total rows ingested across all selected Parquet partitions.
    pub rows_loaded: u64,
    /// Average ingest throughput (`rows_loaded / load_time_secs`).
    pub rows_per_sec: f64,
    /// Live published data-file bytes referenced by the current Iceberg snapshot.
    pub data_size_bytes: u64,
    /// Live published data-file count referenced by the current Iceberg snapshot.
    pub published_objects: u64,
    /// Live `.vortex` bytes referenced by the current Iceberg snapshot.
    #[serde(default)]
    pub live_vortex_bytes: u64,
    /// Live `.vortex` object count referenced by the current Iceberg snapshot.
    #[serde(default)]
    pub live_vortex_objects: u64,
    /// Live `.parquet` bytes referenced by the current Iceberg snapshot.
    #[serde(default)]
    pub live_parquet_bytes: u64,
    /// Live `.parquet` object count referenced by the current Iceberg snapshot.
    #[serde(default)]
    pub live_parquet_objects: u64,
    /// Total bytes on disk under the server's storage directory (live + superseded + metadata).
    #[serde(default)]
    pub total_disk_bytes: u64,
    /// Total `.vortex` bytes on disk under the server's storage directory (live + superseded).
    #[serde(default)]
    pub total_vortex_bytes: u64,
    /// Total `.vortex` object count on disk under the server's storage directory (live + superseded).
    #[serde(default)]
    pub total_vortex_objects: u64,
    /// Detected published object format (`"vortex"`, `"parquet"`, or `"mixed"`).
    #[serde(default)]
    pub storage_format: String,
    /// Official ClickBench cold server `startup_time` (median of 3 restarts
    /// with OS page-cache flush), in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_time_secs: Option<f64>,
    /// Where each cold-start sample behind `startup_time_secs` spent its time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub startup_breakdown: Vec<StartupBreakdown>,
}

/// Where one cold-start sample behind `startup_time` spent its time.
///
/// Diagnostic only: `startup_time` is computed from the same clock readings but
/// never from these fields.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StartupBreakdown {
    /// Measured: process spawn until the first successful probe was sent.
    pub ready_ms: f64,
    /// Measured: duration of that probe.
    pub probe_ms: f64,
    /// Measured: fastest of the three warm probes that followed it.
    pub warm_probe_ms: f64,
    /// Derived, not measured: `probe_ms` less `warm_probe_ms`.
    ///
    /// The official probe names the benchmark table, so its first run resolves
    /// that table, and `startup_time` includes the cost. This is an upper
    /// estimate of it: the difference also holds every other first-request
    /// cost.
    pub table_resolution_ms_estimate: f64,
}

/// One query's own cold restart and the measured run that followed it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ColdQueryStart {
    /// Zero-based ClickBench query index.
    pub query_id: usize,
    /// Measured: process spawn until `/readyz` answered.
    pub ready_ms: f64,
    /// Measured: the query's official first run, the first request the
    /// restarted server received; `None` when it failed.
    pub first_query_ms: Option<f64>,
}

/// Standard ClickBench result JSON filename.
pub(super) const RESULT_FILENAME: &str = "result.json";

/// Portable server process resident-memory snapshot (in bytes) recorded for a
/// single ClickBench query or whole benchmark run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryRssMetrics {
    /// Server process current resident set size in bytes at query completion.
    pub current_rss_bytes: Option<u64>,
    /// Server process peak resident set size (high-water mark) in bytes
    /// observed through query completion.
    pub peak_rss_bytes: Option<u64>,
}

impl QueryRssMetrics {
    /// Records the latest current RSS sample and updates the monotonic peak
    /// RSS high-water mark from both `current` and `peak`.
    pub(super) fn observe(&mut self, current: Option<u64>, peak: Option<u64>) {
        if let Some(curr) = current {
            self.current_rss_bytes = Some(curr);
            self.peak_rss_bytes = self.peak_rss_bytes.max(Some(curr));
        }
        self.peak_rss_bytes = self.peak_rss_bytes.max(peak);
    }
}

/// Execution timings and status for one ClickBench query.
#[derive(Debug, Clone, Default, Serialize)]
pub struct QueryTiming {
    /// Zero-based ClickBench query index (`0..=42`).
    pub query_id: usize,
    /// Executed SQL targeting `bifrost.datasets.hits`.
    pub sql: String,
    /// Latency in seconds for each run (`None` when that run failed/timed out).
    pub run_secs: Vec<Option<f64>>,
    /// Row count returned by the query (checked consistent across all runs).
    pub rows: Option<usize>,
    /// First error encountered for this query, if any.
    pub error: Option<String>,
    /// Milliseconds from spawn to `/readyz` of the restart before this query,
    /// when it had one of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_ready_ms: Option<f64>,
    /// Server process resident memory and peak high-water mark observed for
    /// this query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss: Option<QueryRssMetrics>,
    /// Per-repetition trace IDs captured during execution (1-based index via
    /// `run_idx + 1`), kept out of official `result.json`.
    #[serde(skip)]
    pub run_trace_ids: Vec<Option<String>>,
    /// Per-repetition cancellation flags, kept out of official `result.json`.
    #[serde(skip)]
    pub run_cancelled: Vec<bool>,
    /// Per-repetition error messages, kept out of official `result.json`.
    #[serde(skip)]
    pub run_errors: Vec<Option<String>>,
    /// Canonicalized result cells (`rows x cols`) for every measured run, kept
    /// only when `--verify` is set so warm-run value corruption cannot escape.
    #[serde(skip)]
    pub run_rows: Vec<Option<Vec<Vec<String>>>>,
    /// Output column names from the first successful run, kept only when `--verify` is set.
    #[serde(skip)]
    pub sample_col_names: Option<Vec<String>>,
}

impl QueryTiming {
    /// Returns the cold (first) run latency in seconds, if it succeeded.
    #[must_use]
    pub fn cold_secs(&self) -> Option<f64> {
        self.run_secs.first().copied().flatten()
    }

    /// Returns the best hot latency (`min(run2, run3, ...)`) in seconds.
    #[must_use]
    pub fn best_hot_secs(&self) -> Option<f64> {
        work_reports::select_best_hot_rep(&self.run_secs).map(|(_, secs)| secs)
    }

    /// Records a failed or cancelled repetition atomically across all parallel
    /// per-repetition vectors so they cannot diverge.
    pub(super) fn record_failed_run(
        &mut self,
        msg: String,
        trace_id: Option<String>,
        cancelled: bool,
    ) {
        if self.error.is_none() {
            self.error = Some(msg.clone());
        }
        self.run_secs.push(None);
        self.run_rows.push(None);
        self.run_trace_ids.push(trace_id);
        self.run_cancelled.push(cancelled);
        self.run_errors.push(Some(msg));
    }

    /// Returns the zero-based repetition index of the fastest warm run
    /// (`run_idx >= 1`), delegating to the canonical
    /// [`work_reports::select_best_hot_rep`] helper (ties favor repetition 2;
    /// never falls back to cold repetition `0`).
    #[must_use]
    pub fn best_run_idx(&self) -> Option<usize> {
        work_reports::select_best_hot_rep(&self.run_secs).map(|(idx, _)| idx)
    }
}

/// Wyrd-specific metadata stored beside ClickBench's standard JSON fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WyrdMetadata {
    /// Where each cold-start sample behind `startup_time` spent its time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub startup_breakdown: Vec<StartupBreakdown>,
    /// Each query's own cold restart and first run, in execution order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cold_queries: Vec<ColdQueryStart>,
    /// Git commit SHA of the workspace.
    pub commit: String,
    /// Whether the workspace had uncommitted changes.
    pub dirty: bool,
    /// Number of ClickBench partition files loaded (`100` = full official run).
    pub files: usize,
    /// Configured benchmark pod vCPU budget (`16`).
    pub server_vcpus: usize,
    /// Configured benchmark pod memory budget in GiB (`32`).
    pub server_memory_gib: u64,
    /// Total rows loaded and verified after restart.
    pub rows_loaded: u64,
    /// Average ingest throughput in rows/s.
    pub rows_per_sec: f64,
    /// Live published data-file bytes referenced by the current Iceberg snapshot.
    pub live_data_bytes: u64,
    /// Live published data-file count referenced by the current Iceberg snapshot.
    pub published_objects: u64,
    /// Live `.vortex` bytes referenced by the current Iceberg snapshot.
    pub live_vortex_bytes: u64,
    /// Live `.vortex` object count referenced by the current Iceberg snapshot.
    pub live_vortex_objects: u64,
    /// Live `.parquet` bytes referenced by the current Iceberg snapshot.
    pub live_parquet_bytes: u64,
    /// Live `.parquet` object count referenced by the current Iceberg snapshot.
    pub live_parquet_objects: u64,
    /// Total bytes on disk under the server's storage directory (live + superseded + metadata).
    pub total_disk_bytes: u64,
    /// Total `.vortex` bytes on disk under the server's storage directory (live + superseded).
    pub total_vortex_bytes: u64,
    /// Total `.vortex` object count on disk under the server's storage directory (live + superseded).
    pub total_vortex_objects: u64,
    /// Whether DataFusion result verification ran and passed.
    pub verified: bool,
    /// Whether the tuned ClickBench physical layout (`LZ4_RAW` + sort order + Bloom filters) was used.
    pub tuned: bool,
    /// Requested profiling mode, if any.
    #[serde(default)]
    pub profile_mode: Option<String>,
    /// Notes and artifact paths from CPU/heap profiling.
    #[serde(default)]
    pub profile_notes: Vec<String>,
    /// Server process current resident set size in bytes at end of query phase.
    #[serde(default)]
    pub server_current_rss_bytes: Option<u64>,
    /// Server process peak resident set size (high-water mark) in bytes across
    /// the query phase.
    #[serde(default)]
    pub server_peak_rss_bytes: Option<u64>,
    /// Per-query server resident memory snapshots aligned with the 43-entry
    /// `result` matrix.
    #[serde(default)]
    pub query_rss: Vec<Option<QueryRssMetrics>>,
    /// Per-query error messages, if any queries failed.
    #[serde(default)]
    pub failures: Vec<String>,
}

/// ClickBench-compatible JSON result document (`result.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClickBenchResultJson {
    /// System name for leaderboard display.
    pub system: String,
    /// UTC date (`YYYY-MM-DD`).
    pub date: String,
    /// Host hardware description.
    pub machine: String,
    /// Single-node cluster size.
    pub cluster_size: usize,
    /// Official ClickBench untuned/tuned marker (`"no"` or `"yes"`).
    #[serde(default = "default_tuned_no")]
    pub tuned: String,
    /// Descriptive comment (pod shape and file count).
    pub comment: String,
    /// Benchmark tags.
    pub tags: Vec<String>,
    /// Load time in seconds (ClickBench standard field).
    pub load_time: f64,
    /// Median cold startup time in seconds (`ClickHouse/ClickBench` standard field).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_time: Option<f64>,
    /// Total on-disk storage footprint in bytes (ClickBench standard `du -sb` field).
    pub data_size: u64,
    /// ClickBench standard 43-entry result matrix: `[cold_s, hot1_s, hot2_s]`.
    pub result: Vec<Vec<Option<f64>>>,
    /// Wyrd-specific metadata and diagnostics.
    pub wyrd: WyrdMetadata,
}

fn default_tuned_no() -> String {
    "no".to_owned()
}

/// End-to-end ClickBench benchmark runner.
#[derive(Debug)]
pub struct ClickBenchRunner {
    config: ClickBenchConfig,
    root: PathBuf,
}

impl ClickBenchRunner {
    /// Parses `capacity clickbench` CLI arguments after `clickbench`.
    ///
    /// # Errors
    ///
    /// Returns a human-readable usage error on unknown flags or invalid values.
    pub fn parse_args(arguments: &[String], root: &Path) -> Result<Self, String> {
        let mut files = TOTAL_PARTITIONS;
        let mut queries: Option<Vec<usize>> = None;
        let mut family: Option<CanaryFamily> = None;
        let mut runs = DEFAULT_RUNS;
        let mut data_dir = default_data_dir();
        let mut keep_state: Option<PathBuf> = None;
        let mut reuse_state: Option<PathBuf> = None;
        let mut run_mode = ClickBenchRunMode::Full;
        let mut verify = false;
        let mut tuned = false;
        let mut cold_isolation_override: Option<ColdRunIsolation> = None;
        let mut allow_dirty = false;
        let mut selected_mode: Option<ClickBenchMode> = None;
        let mut run_id: Option<String> = None;
        let mut reuse_regime: Option<ReuseRegime> = None;
        let mut control_diagnostics: Option<PathBuf> = None;
        let mut control_hardware: Option<PathBuf> = None;

        let mut i = 0;
        while i < arguments.len() {
            match arguments[i].as_str() {
                "--files" => {
                    let value = arguments
                        .get(i + 1)
                        .ok_or_else(|| "--files requires an integer in 1..=100".to_owned())?;
                    let parsed: usize = value
                        .parse()
                        .map_err(|_| format!("invalid --files value '{value}'"))?;
                    if !(1..=TOTAL_PARTITIONS).contains(&parsed) {
                        return Err(format!(
                            "--files must be in 1..={TOTAL_PARTITIONS}, got {parsed}"
                        ));
                    }
                    files = parsed;
                    i += 2;
                }
                "--queries" => {
                    let value = arguments
                        .get(i + 1)
                        .ok_or_else(|| "--queries requires a comma-separated list".to_owned())?;
                    queries = Some(parse_query_list(value, TOTAL_QUERIES)?);
                    i += 2;
                }
                "--family" => {
                    let value = arguments.get(i + 1).ok_or_else(|| {
                        "--family requires one of F1, F2, F3, F4, F5, F6".to_owned()
                    })?;
                    family = Some(CanaryFamily::parse(value)?);
                    i += 2;
                }
                "--runs" => {
                    let value = arguments
                        .get(i + 1)
                        .ok_or_else(|| "--runs requires a positive integer".to_owned())?;
                    let parsed: usize = value
                        .parse()
                        .map_err(|_| format!("invalid --runs value '{value}'"))?;
                    if parsed == 0 {
                        return Err("--runs must be at least 1".to_owned());
                    }
                    runs = parsed;
                    i += 2;
                }
                "--data-dir" => {
                    let value = arguments
                        .get(i + 1)
                        .ok_or_else(|| "--data-dir requires a path".to_owned())?;
                    data_dir = PathBuf::from(value);
                    i += 2;
                }
                "--keep-state" => {
                    let value = arguments
                        .get(i + 1)
                        .ok_or_else(|| "--keep-state requires a directory path".to_owned())?;
                    keep_state = Some(PathBuf::from(value));
                    i += 2;
                }
                "--reuse-state" => {
                    let value = arguments
                        .get(i + 1)
                        .ok_or_else(|| "--reuse-state requires a directory path".to_owned())?;
                    reuse_state = Some(PathBuf::from(value));
                    i += 2;
                }
                "--load-only" => {
                    run_mode = ClickBenchRunMode::LoadOnly;
                    i += 1;
                }
                "--verify" => {
                    verify = true;
                    i += 1;
                }
                "--tuned" => {
                    tuned = true;
                    i += 1;
                }
                "--cold-per-query" => {
                    if cold_isolation_override == Some(ColdRunIsolation::SharedServer) {
                        return Err(
                            "--cold-per-query and --shared-server cannot be used together"
                                .to_owned(),
                        );
                    }
                    cold_isolation_override = Some(ColdRunIsolation::PerQueryRestart);
                    i += 1;
                }
                "--shared-server" => {
                    if cold_isolation_override == Some(ColdRunIsolation::PerQueryRestart) {
                        return Err(
                            "--cold-per-query and --shared-server cannot be used together"
                                .to_owned(),
                        );
                    }
                    cold_isolation_override = Some(ColdRunIsolation::SharedServer);
                    i += 1;
                }
                "--allow-dirty" => {
                    allow_dirty = true;
                    i += 1;
                }
                "--profile" => {
                    let next = arguments.get(i + 1).map(String::as_str);
                    let parsed_mode = parse_clickbench_profile_mode(next)?;
                    select_exclusive_mode(&mut selected_mode, parsed_mode, "--profile")?;
                    i += 2;
                }
                "--diagnostics" => {
                    select_exclusive_mode(
                        &mut selected_mode,
                        ClickBenchMode::Diagnostics,
                        "--diagnostics",
                    )?;
                    i += 1;
                }
                "--allocations" => {
                    select_exclusive_mode(
                        &mut selected_mode,
                        ClickBenchMode::Allocations,
                        "--allocations",
                    )?;
                    i += 1;
                }
                "--hardware" => {
                    select_exclusive_mode(
                        &mut selected_mode,
                        ClickBenchMode::Hardware,
                        "--hardware",
                    )?;
                    i += 1;
                }
                "--run-id" => {
                    let value = arguments
                        .get(i + 1)
                        .ok_or_else(|| "--run-id requires a non-empty identifier".to_owned())?;
                    run_id = Some(validate_run_id(value)?);
                    i += 2;
                }
                "--reuse-regime" => {
                    let value = arguments.get(i + 1).ok_or_else(|| {
                        "--reuse-regime requires 'disabled' or 'enabled'".to_owned()
                    })?;
                    reuse_regime = Some(ReuseRegime::parse(value)?);
                    i += 2;
                }
                "--control-diagnostics" => {
                    let value = arguments.get(i + 1).ok_or_else(|| {
                        "--control-diagnostics requires a JSON file path".to_owned()
                    })?;
                    control_diagnostics = Some(PathBuf::from(value));
                    i += 2;
                }
                "--control-hardware" => {
                    let value = arguments
                        .get(i + 1)
                        .ok_or_else(|| "--control-hardware requires a JSON file path".to_owned())?;
                    control_hardware = Some(PathBuf::from(value));
                    i += 2;
                }
                other => {
                    return Err(format!(
                        "unknown clickbench flag '{other}'; expected --files, --queries, --family, --runs, --data-dir, --keep-state, --reuse-state, --load-only, --verify, --tuned, --cold-per-query, --shared-server, --profile <cpu|heap>, --diagnostics, --allocations, --hardware, --run-id, --reuse-regime, --control-diagnostics, --control-hardware, or --allow-dirty"
                    ));
                }
            }
        }

        let mode = selected_mode.unwrap_or_default();
        if family.is_some() && queries.is_some() {
            return Err("--family and --queries cannot be used together".to_owned());
        }
        if let Some(selected_family) = family {
            queries = Some(selected_family.queries().to_vec());
        }
        if keep_state.is_some() && reuse_state.is_some() {
            return Err("--keep-state and --reuse-state cannot be used together".to_owned());
        }
        if run_mode == ClickBenchRunMode::LoadOnly && reuse_state.is_some() {
            return Err("--load-only and --reuse-state cannot be used together".to_owned());
        }
        if run_mode == ClickBenchRunMode::LoadOnly && keep_state.is_none() {
            return Err("--load-only requires --keep-state <dir>".to_owned());
        }
        let cold_isolation = cold_isolation_override.unwrap_or(match mode {
            ClickBenchMode::Default => ColdRunIsolation::PerQueryRestart,
            ClickBenchMode::Diagnostics
            | ClickBenchMode::ProfileCpu
            | ClickBenchMode::ProfileHeap
            | ClickBenchMode::Allocations
            | ClickBenchMode::Hardware => ColdRunIsolation::SharedServer,
        });
        let cold_per_query = cold_isolation == ColdRunIsolation::PerQueryRestart;
        if run_mode == ClickBenchRunMode::LoadOnly
            && (cold_isolation_override == Some(ColdRunIsolation::PerQueryRestart)
                || !mode.official_latency_eligible()
                || control_diagnostics.is_some()
                || control_hardware.is_some())
        {
            return Err(format!(
                "query diagnostic or --cold-per-query flags (mode '{}') are not permitted with --load-only",
                mode.slug()
            ));
        }
        if cold_per_query && !matches!(mode, ClickBenchMode::Default | ClickBenchMode::Diagnostics)
        {
            return Err(format!(
                "--cold-per-query cannot be combined with mode '{}' (requires a single server PID)",
                mode.slug()
            ));
        }
        if control_diagnostics.is_some() && !mode.work_diagnostics_enabled() {
            return Err("--control-diagnostics requires --diagnostics or --profile cpu".to_owned());
        }
        if control_hardware.is_some() && mode != ClickBenchMode::Hardware {
            return Err("--control-hardware requires --hardware".to_owned());
        }

        Ok(Self {
            config: ClickBenchConfig {
                files,
                queries,
                runs,
                data_dir,
                keep_state,
                reuse_state,
                run_mode,
                verify,
                tuned,
                cold_isolation,
                allow_dirty,
                mode,
                run_id,
                reuse_regime,
                control_diagnostics,
                control_hardware,
            },
            root: root.to_path_buf(),
        })
    }

    /// Executes the full ClickBench lifecycle with Ctrl-C cancellation wired
    /// into query execution, writing `result.json`, `summary.md`, and mode
    /// sidecar artifacts.
    ///
    /// # Errors
    ///
    /// Returns an error if preflight checks, download, ingest, restart,
    /// verification, or artifact persistence fails.
    pub async fn run(&self) -> Result<u8, String> {
        run_with_ctrl_c_token(|cancel| self.run_with_cancel(cancel)).await
    }

    /// Executes the full ClickBench lifecycle observing `cancel` throughout
    /// the query phase.
    ///
    /// # Errors
    ///
    /// Returns an error if preflight checks, download, ingest, restart,
    /// verification, or artifact persistence fails.
    pub async fn run_with_cancel(
        &self,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<u8, String> {
        if cancel.is_cancelled() {
            return Err("clickbench run cancelled before starting".to_owned());
        }
        let (commit, dirty) = git_revision(&self.root)?;
        if dirty && !self.config.allow_dirty {
            return Err(
                "working tree is dirty; commit changes or pass --allow-dirty to run clickbench"
                    .to_owned(),
            );
        }

        let host = Host::detect().map_err(|error| format!("detect host: {error}"))?;
        let run_id = self.config.run_id.clone().unwrap_or_else(default_run_id);
        let workload = workload_slug(
            self.config.files,
            self.config.runs,
            self.config.tuned,
            self.config.queries.as_deref(),
        );
        let out_dir = immutable_run_dir(
            &self.root,
            &run_id,
            &commit,
            dirty,
            &workload,
            self.config.mode,
        );
        create_immutable_run_dir(&out_dir)?;

        let (pod_vcpus, pod_mem_bytes) = wyrd_capacity::release_server::effective_pod_budget(&host);
        eprintln!(
            "[clickbench] run_id={} host={} pod={}vCPU/{}GiB files={}/{} runs={} tuned={} verify={} mode={} eligible={}",
            run_id,
            host.describe(),
            pod_vcpus,
            pod_mem_bytes >> 30,
            self.config.files,
            TOTAL_PARTITIONS,
            self.config.runs,
            self.config.tuned,
            self.config.verify,
            self.config.mode.slug(),
            self.config.mode.official_latency_eligible(),
        );

        let binary = wyrd_capacity::capacity::release_binary()
            .map_err(|error| format!("locate release wyrd-server binary: {error}"))?;

        let server_env = clickbench_server_env(self.config.tuned, self.config.mode);
        // Keep load-phase server free of query diagnostics so pre-restart load
        // probes never pollute query-phase artifacts.
        let load_server_env = clickbench_server_env(self.config.tuned, ClickBenchMode::Default);

        let (parquet_files, mut server, mut load) = if let Some(state_dir) =
            &self.config.reuse_state
        {
            let (parquet_files, state) = self.prepare_reused_state(state_dir, &server_env).await?;
            let storage_dir = state_dir.join("storage");
            eprintln!(
                "[clickbench] reusing verified state in {} (manifest v{}, snapshot={:?}, edition={}, {} rows, {} live objects / {:.2} GiB live, {:.2} GiB total disk / {} total vortex objects)...",
                state_dir.display(),
                state.manifest.version,
                state.manifest.publication_cut.snapshot_id,
                state.manifest.storage_edition.edition,
                state.load.rows_loaded,
                state.load.published_objects,
                to_gib(state.load.data_size_bytes),
                to_gib(state.load.total_disk_bytes),
                state.load.total_vortex_objects,
            );
            restore_postgres_dump(&state_dir.join("postgres.dump"))?;
            let server = LocalServer::start_reusing_storage(
                &binary,
                storage_dir,
                SecretString::from(state.api_key),
                &server_env,
            )
            .await
            .map_err(|error| format!("start wyrd-server reusing storage: {error}"))?;
            (parquet_files, server, state.load)
        } else {
            let parquet_files = self.download_dataset().await?;
            eprintln!(
                "[clickbench] starting release wyrd-server ({pod_vcpus} vCPU / {} GiB)...",
                pod_mem_bytes >> 30
            );
            let mut server = if let Some(state_dir) = &self.config.keep_state {
                let storage_dir = state_dir.join("storage");
                if storage_dir.exists() {
                    fs::remove_dir_all(&storage_dir).map_err(|error| {
                        format!(
                            "clear previous state storage {}: {error}",
                            storage_dir.display()
                        )
                    })?;
                }
                let stale_manifest = state_dir.join(state::STATE_FILE_NAME);
                if stale_manifest.exists() {
                    fs::remove_file(&stale_manifest).map_err(|error| {
                        format!(
                            "remove stale state manifest {}: {error}",
                            stale_manifest.display()
                        )
                    })?;
                }
                fs::create_dir_all(&storage_dir).map_err(|error| {
                    format!("create state storage {}: {error}", storage_dir.display())
                })?;
                LocalServer::start_with_storage(&binary, storage_dir, &["bench"], &load_server_env)
                    .await
                    .map_err(|error| {
                        format!("start wyrd-server with persistent storage: {error}")
                    })?
            } else {
                LocalServer::start(&binary, &["bench"], &load_server_env)
                    .await
                    .map_err(|error| format!("start wyrd-server: {error}"))?
            };

            let load_result = self.load_dataset(&server, &parquet_files).await;
            let (load, table_ctx) = match load_result {
                Ok(loaded) => loaded,
                Err(error) => {
                    let _ = server.stop(&out_dir.join("server-load-failed.log")).await;
                    return Err(error);
                }
            };

            if let Some(state_dir) = &self.config.keep_state {
                save_clickbench_state(&storage::StateSaveRequest {
                    state_dir,
                    parquet_files: &parquet_files,
                    table: &table_ctx,
                    load: &load,
                    server_env: &load_server_env,
                    tuned: self.config.tuned,
                    api_key: server.api_key(),
                })?;
                eprintln!(
                    "[clickbench] saved reusable state and manifest v{} in {} (pass --reuse-state {} to skip load)",
                    state::STATE_MANIFEST_VERSION,
                    state_dir.display(),
                    state_dir.display()
                );
            }

            if self.config.run_mode == ClickBenchRunMode::LoadOnly {
                eprintln!(
                    "{}; --load-only set, stopping server.",
                    format_load_footprint(&load)
                );
                server
                    .stop(&out_dir.join("server-load.log"))
                    .await
                    .map_err(|error| format!("stop wyrd-server after --load-only: {error}"))?;
                return Ok(0);
            }

            if self.config.cold_isolation == ColdRunIsolation::SharedServer {
                eprintln!(
                    "{}; restarting server for shared-server queries...",
                    format_load_footprint(&load)
                );

                if let Err(error) = server.restart(&binary, &server_env).await {
                    let _ = server
                        .stop(&out_dir.join("server-restart-failed.log"))
                        .await;
                    return Err(format!("restart wyrd-server after load: {error}"));
                }
            } else {
                eprintln!(
                    "{}; running official true-cold per-query cycle (stop -> flush OS page cache -> start before every query)...",
                    format_load_footprint(&load)
                );
            }
            (parquet_files, server, load)
        };

        if self.config.cold_isolation == ColdRunIsolation::PerQueryRestart {
            let (median, breakdown) =
                storage::measure_cold_startup_time(&mut server, &binary, &server_env, &self.root)
                    .await?;
            load.startup_time_secs = Some(median);
            load.startup_breakdown = breakdown;
        }

        let profiles_dir = out_dir.join("profiles");
        let (mut timings, profile_note, mut work_collector, runtime_memory, mut hardware_report) =
            self.execute_queries(&mut server, &binary, &server_env, &profiles_dir, &cancel)
                .await?;

        let client = bench_client(&server)?;
        let bifrost = Bifrost::query_only(&client);

        let verified_rows = if let Some(collector) = work_collector.as_mut() {
            let probe_ctx = generate_trace_context();
            collector.register_ignored_trace_id(probe_ctx.trace_id.clone());
            with_caller_trace(Some(probe_ctx), count_hits_rows(&bifrost)).await?
        } else {
            count_hits_rows(&bifrost).await?
        };
        if verified_rows != load.rows_loaded {
            let _ = server
                .stop(&out_dir.join("server-count-mismatch.log"))
                .await;
            return Err(format!(
                "post-query COUNT(*) mismatch: expected {} rows, got {verified_rows}",
                load.rows_loaded
            ));
        }
        eprintln!("[clickbench] post-query COUNT(*) verified: {verified_rows} rows");

        // Measure final post-query on-disk footprint BEFORE server.stop()
        // consumes LocalServer and removes its temporary workdir (matching
        // ClickHouse/ClickBench/lib/benchmark-common.sh::bench_data_size).
        let mut final_storage = measure_published_storage(&server.storage_dir())?;
        let extra_data_bytes =
            storage::measure_directory_tree_bytes(&server.workdir().join(".wyrd"))?;
        final_storage.total_disk_bytes = final_storage
            .total_disk_bytes
            .saturating_add(extra_data_bytes);
        storage::apply_storage_metrics(&mut load, final_storage);

        let server_log = out_dir.join("server.log");
        let stop_error = server.stop(&server_log).await.err();
        if let Some(error) = &stop_error {
            eprintln!(
                "[clickbench] error: server stop failed; failing after artifacts flush: {error}"
            );
        }

        let execution_scope =
            if self.config.files == TOTAL_PARTITIONS && self.config.queries.is_none() {
                "full".to_owned()
            } else {
                "subset".to_owned()
            };
        let mut manifest = ClickBenchRunManifest {
            schema_version: RUN_MANIFEST_SCHEMA_VERSION,
            run_id,
            commit,
            dirty,
            workload,
            mode: self.config.mode,
            official_latency_eligible: self.config.mode.official_latency_eligible(),
            reuse_regime: self.config.reuse_regime,
            files: self.config.files,
            runs: self.config.runs,
            queries: self.config.queries.clone(),
            execution_scope,
            tuned: self.config.tuned,
            server_vcpus: pod_vcpus,
            server_memory_gib: pod_mem_bytes >> 30,
            result_sha256: String::new(),
            repetitions: Self::manifest_repetitions(&timings),
        };
        let server_log_text = fs::read_to_string(&server_log).ok();
        let (work_diagnostics, work_diagnostics_path) = if let Some(mut collector) = work_collector
        {
            if let Some(text) = server_log_text.as_deref() {
                collector.ingest_log_lines(text.lines());
            }
            let mut report = collector.finalize();
            report.apply_manifest_identity(&manifest, Some(load.rows_loaded))?;
            merge_work_diagnostics_rss(&mut timings, &report);
            let path = write_work_diagnostics_json(&profiles_dir, &report)?;
            (Some(report), Some(path))
        } else {
            (None, None)
        };

        if self.config.mode.exact_allocations_enabled() {
            let empty_work = work_diagnostics::WorkDiagnosticsReport {
                schema_version: work_diagnostics::WORK_DIAGNOSTICS_SCHEMA_VERSION_V2,
                source_provenance: Some("allocations".to_owned()),
                ..work_diagnostics::WorkDiagnosticsReport::default()
            };
            let mem = FourMemoryFamiliesReport::from_runtime_evidence(
                &empty_work,
                &timings,
                Some(&runtime_memory),
                server_log_text.as_deref(),
            );
            let (allocation_window, allocation_error) = match &runtime_memory.allocation_window {
                Some(Ok(win)) => (Some(*win), None),
                Some(Err(err)) => (None, Some(err.clone())),
                None => (
                    None,
                    Some("exact allocation window was not captured".to_owned()),
                ),
            };
            let alloc_artifact = ClickBenchAllocationsArtifact {
                schema_version: ALLOCATIONS_SCHEMA_VERSION,
                provenance: manifest.artifact_provenance(),
                allocation_window,
                allocation_error,
                memory_families: mem,
                repetitions: manifest.repetitions.clone(),
            };
            let alloc_path = write_allocations_artifact(&profiles_dir, &alloc_artifact)?;
            println!("allocations: {}", alloc_path.display());
        }

        let failures: Vec<String> = timings
            .iter()
            .filter_map(|t| t.error.as_ref().map(|e| format!("Q{}: {e}", t.query_id)))
            .collect();

        let mut verification_passed = false;
        if self.config.verify {
            let (verifier_mem_bytes, verifier_partitions) =
                report::verifier_resource_budget(pod_vcpus, pod_mem_bytes);
            eprintln!(
                "[clickbench] verifying query results against bounded local DataFusion (memory={} MiB, partitions={verifier_partitions})...",
                verifier_mem_bytes >> 20
            );
            let verified_comparisons = self
                .verify_against_datafusion(
                    &parquet_files,
                    &timings,
                    verifier_mem_bytes,
                    verifier_partitions,
                )
                .await?;
            verification_passed = failures.is_empty();
            if verification_passed {
                eprintln!(
                    "[clickbench] DataFusion verification passed for all {verified_comparisons} query/run comparison(s)"
                );
            } else {
                return Err(format!(
                    "DataFusion verification cannot pass with {} query failure(s)",
                    failures.len()
                ));
            }
        }

        let ctx = ReportContext {
            host: &host,
            commit: &manifest.commit,
            dirty: manifest.dirty,
            config: &self.config,
            load: &load,
            timings: &timings,
            profile_note: &profile_note,
            verified: verification_passed,
            failures: &failures,
        };
        let result_json = build_result_json(&ctx);
        let control_report = match self.config.control_diagnostics.as_deref() {
            Some(path) => Some((
                load_work_diagnostics_json(path)?,
                path.display().to_string(),
            )),
            None => None,
        };
        let work_memory_report = work_diagnostics.as_ref().map(|report| {
            let mem = FourMemoryFamiliesReport::from_runtime_evidence(
                report,
                &timings,
                Some(&runtime_memory),
                server_log_text.as_deref(),
            );
            let prov = ReportProvenance {
                candidate_source: server_log.display().to_string(),
                work_schema_version: report.schema_version,
                commit: Some(manifest.commit.clone()),
                dirty: Some(manifest.dirty),
                capture_mode: manifest.mode.slug().to_owned(),
                control_source: control_report.as_ref().map(|(_, p)| p.clone()),
            };
            let ctrl = control_report.as_ref().map(|(r, p)| (r, p.as_str()));
            build_work_and_memory_report(&timings, report, mem, prov, ctrl)
        });
        if let Some(wm_report) = work_memory_report.as_ref() {
            let wm_path = write_work_and_memory_json(&profiles_dir, wm_report)?;
            eprintln!(
                "[clickbench] wrote work & memory report: {}",
                wm_path.display()
            );
        }
        let mut summary_md = match work_memory_report.as_ref() {
            Some(wm_report) => render_summary_markdown_with_reports(
                &ctx,
                work_diagnostics.as_ref(),
                Some(wm_report),
            ),
            None => match work_diagnostics.as_ref() {
                Some(report) => render_summary_markdown_with_diagnostics(&ctx, Some(report)),
                None => render_summary_markdown(&ctx),
            },
        };
        if let (Some(hw), Some(p)) = (hardware_report.as_mut(), &self.config.control_hardware) {
            hw.apply_reference_file(p)?;
        }
        if let Some(hw_report) = hardware_report.as_ref() {
            summary_md.push_str(&hardware_perf::render_hardware_markdown(hw_report));
            let hw_path = hardware_perf::write_hardware_counters_json(&profiles_dir, hw_report)?;
            eprintln!("hw:      {}", hw_path.display());
        }

        let console = match work_diagnostics.as_ref() {
            Some(report) if self.config.mode == ClickBenchMode::Diagnostics => {
                render_diagnostics_console_table(&timings, report)
            }
            _ => String::new(),
        };
        let exit_code = publish_and_qualify(
            &out_dir,
            &result_json,
            &summary_md,
            &console,
            work_diagnostics_path
                .as_deref()
                .zip(work_diagnostics.as_ref()),
            stop_error.map(|error| error.to_string()),
            !failures.is_empty(),
        )?;
        manifest.result_sha256 = file_sha256_hex(&out_dir.join(RESULT_FILENAME))?;
        let manifest_path = write_run_manifest(&out_dir, &manifest)?;
        println!("manifest: {}", manifest_path.display());
        let any_cancelled = cancel.is_cancelled()
            || timings
                .iter()
                .any(|t| t.run_cancelled.iter().any(|&cancelled| cancelled));
        if any_cancelled {
            return Err("clickbench run cancelled; partial timings are not qualifying".to_owned());
        }
        Ok(exit_code)
    }

    /// Validates the persisted manifest and on-disk Iceberg metadata before
    /// restoring PostgreSQL or starting `wyrd-server` for `--reuse-state`.
    ///
    /// # Errors
    ///
    /// Returns an error if the saved manifest is missing, corrupt, or fails any
    /// of the seven state-reuse invariants against caller inputs or on-disk
    /// Iceberg metadata.
    async fn prepare_reused_state(
        &self,
        state_dir: &Path,
        server_env: &[(&'static str, &'static str)],
    ) -> Result<(Vec<PathBuf>, state::SavedClickBenchState), String> {
        let state = state::read_saved_state(state_dir)?;
        let expected_file_count = if self.config.files == TOTAL_PARTITIONS {
            1
        } else {
            self.config.files
        };
        if state.manifest.dataset_checksum.file_count != expected_file_count {
            return Err(format!(
                "state reuse validation failed (1 mismatch(es)); create a fresh state directory with --keep-state:\n  - dataset_checksum.file_count [requested]: expected={}, found={}",
                state.manifest.dataset_checksum.file_count, expected_file_count
            ));
        }
        let parquet_files = if self.config.files == TOTAL_PARTITIONS {
            vec![self.config.data_dir.join("hits.parquet")]
        } else if self.config.verify {
            self.download_dataset().await?
        } else {
            (0..self.config.files)
                .map(|idx| self.config.data_dir.join(format!("hits_{idx}.parquet")))
                .collect()
        };
        let dataset_checksum = state::compute_dataset_checksum(&parquet_files)?;
        let first = parquet_files
            .first()
            .ok_or_else(|| "dataset_checksum: no input Parquet files selected".to_owned())?;
        let arrow_schema_sha256 = state::compute_arrow_schema_fingerprint(&normalize_hits_schema(
            read_parquet_schema(first)?.as_ref(),
        ));
        let on_disk = state::inspect_storage_state(&state_dir.join("storage"))?;
        let layout = if self.config.tuned {
            tuned_hits_layout()
        } else {
            default_hits_layout()
        };
        let (layout_sha256, sort_keys, bloom_columns) =
            state::canonicalize_declared_layout(&layout);
        let storage_config = state::storage_config_from_process_env(
            self.config.tuned,
            server_env,
            std::collections::BTreeMap::new(),
        );
        let expected = state::ExpectedReuseState {
            dataset_checksum,
            arrow_schema_sha256,
            fqn: HITS_TABLE.to_owned(),
            namespace: "datasets".to_owned(),
            table: "hits".to_owned(),
            layout_sha256,
            sort_keys,
            bloom_columns,
            tuned: storage_config.tuned,
            parquet_compression: storage_config.parquet_compression,
            vortex_compression: storage_config.vortex_compression,
            server_env: storage_config.server_env,
        };
        state::validate_state_reuse(&state.manifest, &expected, &on_disk)
            .map_err(|error| error.to_string())?;
        Ok((parquet_files, state))
    }

    /// Ensures ClickBench input Parquet files exist in `data_dir`.
    ///
    /// Dataset representation is strictly deterministic by explicit intent:
    /// - Full 100M runs (`--files 100`) ALWAYS use ClickBench's official
    ///   monolithic `hits.parquet` (`https://datasets.clickhouse.com/hits_compatible/hits.parquet`).
    /// - Subset smoke runs (`--files < 100`) ALWAYS use partitioned
    ///   `hits_{0..N-1}.parquet` (never silently loading 100M `hits.parquet`).
    ///
    /// Syncs the filesystem after download/reuse so download writeback is
    /// never charged to the timed load window.
    async fn download_dataset(&self) -> Result<Vec<PathBuf>, String> {
        fs::create_dir_all(&self.config.data_dir).map_err(|error| {
            format!(
                "create clickbench data dir {}: {error}",
                self.config.data_dir.display()
            )
        })?;
        if self.config.files == TOTAL_PARTITIONS {
            let dest = self.config.data_dir.join("hits.parquet");
            if dest.is_file() && parquet_footer_valid(&dest) {
                eprintln!(
                    "[clickbench] using monolithic ClickBench Parquet file {}",
                    dest.display()
                );
                storage::sync_filesystem()?;
                return Ok(vec![dest]);
            }
            let path =
                storage::download_single_hits_parquet(CLICKBENCH_SINGLE_PARQUET_URL, &dest).await?;
            return Ok(vec![path]);
        }

        let mut paths = Vec::with_capacity(self.config.files);
        let mut missing = Vec::new();
        for idx in 0..self.config.files {
            let file_name = format!("hits_{idx}.parquet");
            let path = self.config.data_dir.join(&file_name);
            if path.exists() && parquet_footer_valid(&path) {
                paths.push(path);
            } else {
                missing.push((idx, file_name, path.clone()));
                paths.push(path);
            }
        }

        if missing.is_empty() {
            eprintln!(
                "[clickbench] reusing {} cached Parquet files in {}",
                paths.len(),
                self.config.data_dir.display()
            );
            storage::sync_filesystem()?;
            return Ok(paths);
        }

        eprintln!(
            "[clickbench] downloading {} of {} ClickBench Parquet files into {}...",
            missing.len(),
            self.config.files,
            self.config.data_dir.display()
        );

        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| format!("build HTTP client: {error}"))?;
        let sem = Arc::new(Semaphore::new(DOWNLOAD_CONCURRENCY));
        let mut tasks = tokio::task::JoinSet::new();

        for (idx, file_name, dest) in missing {
            let client = client.clone();
            let sem = Arc::clone(&sem);
            tasks.spawn(async move {
                let _permit = sem
                    .acquire_owned()
                    .await
                    .map_err(|_| "download semaphore closed".to_owned())?;
                let url = format!("{CLICKBENCH_BASE_URL}/{file_name}");
                let part = dest.with_extension("parquet.part");
                let response = client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|error| format!("GET {url}: {error}"))?
                    .error_for_status()
                    .map_err(|error| format!("GET {url} status: {error}"))?;

                let mut out = File::create(&part)
                    .map_err(|error| format!("create {}: {error}", part.display()))?;
                let mut stream = response.bytes_stream();
                while let Some(chunk) = stream.next().await {
                    let bytes = chunk.map_err(|error| format!("read {url}: {error}"))?;
                    out.write_all(&bytes)
                        .map_err(|error| format!("write {}: {error}", part.display()))?;
                }
                out.flush()
                    .map_err(|error| format!("flush {}: {error}", part.display()))?;
                drop(out);

                if !parquet_footer_valid(&part) {
                    let _ = fs::remove_file(&part);
                    return Err(format!(
                        "downloaded {file_name} failed Parquet footer check"
                    ));
                }
                fs::rename(&part, &dest).map_err(|error| {
                    format!("rename {} -> {}: {error}", part.display(), dest.display())
                })?;
                eprintln!("[clickbench] downloaded {file_name} (partition {idx})");
                Ok::<(), String>(())
            });
        }

        while let Some(joined) = tasks.join_next().await {
            joined.map_err(|error| format!("download task panicked: {error}"))??;
        }
        storage::sync_filesystem()?;

        Ok(paths)
    }

    /// Registers `bifrost.datasets.hits` and loads all selected Parquet files
    /// via `Bifrost::bulk_load` (default) or `Bifrost::write_batch` + Scribe +
    /// Forge compaction (`--tuned`).
    ///
    /// # Errors
    ///
    /// Returns `Err(String)` when `files` is empty, Parquet schema or row-group
    /// reading fails, client construction or table registration fails, the
    /// bulk-load or Scribe/Forge ingest pipeline fails, or a worker task
    /// panics.
    async fn load_dataset(
        &self,
        server: &LocalServer,
        files: &[PathBuf],
    ) -> Result<(LoadMetrics, LoadedTableContext), String> {
        let first = files
            .first()
            .ok_or_else(|| "no ClickBench Parquet files selected".to_owned())?;
        let raw_schema = read_parquet_schema(first)?;
        let target_schema = Arc::new(normalize_hits_schema(&raw_schema));

        let client = bench_client(server)?;
        let load_started = Instant::now();
        let writer = if self.config.tuned {
            Arc::new(
                Bifrost::connect_with(&client, BifrostOptions::default())
                    .await
                    .map_err(|error| format!("connect Bifrost writer: {error}"))?,
            )
        } else {
            Arc::new(Bifrost::query_only(&client))
        };
        let physical_layout = if self.config.tuned {
            tuned_hits_layout()
        } else {
            default_hits_layout()
        };
        let table_config = TableConfig::from_arrow(HITS_TABLE, Arc::clone(&target_schema))
            .map_err(|error| format!("build TableConfig for {HITS_TABLE}: {error}"))?
            .with_layout(physical_layout.clone());
        writer.use_table(table_config);
        writer
            .register()
            .await
            .map_err(|error| format!("register {HITS_TABLE}: {error}"))?;

        let total_files = files.len();
        let total_rows = if self.config.tuned {
            let (batch_tx, mut batch_rx) =
                tokio::sync::mpsc::channel::<RecordBatch>(INGEST_QUEUE_CAPACITY);
            let read_sem = Arc::new(Semaphore::new(FILE_READ_CONCURRENCY));
            let completed_files = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let ingested_rows = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let mut reader_tasks = tokio::task::JoinSet::new();

            for path in files {
                let path = path.clone();
                let permit_sem = Arc::clone(&read_sem);
                let target_schema = Arc::clone(&target_schema);
                let batch_tx = batch_tx.clone();
                let completed_files = Arc::clone(&completed_files);
                let ingested_rows = Arc::clone(&ingested_rows);
                reader_tasks.spawn(async move {
                    let _permit = permit_sem
                        .acquire_owned()
                        .await
                        .map_err(|_| "file reader semaphore closed".to_owned())?;
                    let file_rows = tokio::task::spawn_blocking(move || {
                        read_and_enqueue_tuned_partition(&path, &target_schema, &batch_tx)
                    })
                    .await
                    .map_err(|error| format!("Parquet reader task panicked: {error}"))??;
                    let rows_so_far = ingested_rows
                        .fetch_add(file_rows, std::sync::atomic::Ordering::Relaxed)
                        + file_rows;
                    let done =
                        completed_files.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if done.is_multiple_of(10) || done == total_files {
                        eprintln!(
                            "[clickbench] ingested {done}/{total_files} files ({rows_so_far} rows, {:.1}s elapsed)",
                            load_started.elapsed().as_secs_f64()
                        );
                    }
                    Ok::<u64, String>(file_rows)
                });
            }
            drop(batch_tx);

            let sem = Arc::new(Semaphore::new(TUNED_INGEST_CONCURRENCY));
            let mut send_tasks = tokio::task::JoinSet::new();
            while let Some(slice) = batch_rx.recv().await {
                while let Some(joined) = send_tasks.try_join_next() {
                    joined.map_err(|error| format!("ingest task panicked: {error}"))??;
                }
                let writer = Arc::clone(&writer);
                let permit = sem
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| "ingest semaphore closed".to_owned())?;
                send_tasks.spawn(async move {
                    let _permit = permit;
                    write_batch_adaptive(&writer, slice).await
                });
            }
            while let Some(joined) = send_tasks.join_next().await {
                joined.map_err(|error| format!("ingest task panicked: {error}"))??;
            }
            let mut total_rows: u64 = 0;
            while let Some(joined) = reader_tasks.join_next().await {
                total_rows +=
                    joined.map_err(|error| format!("reader task panicked: {error}"))??;
            }

            writer
                .flush()
                .await
                .map_err(|error| format!("flush Bifrost writer: {error}"))?;

            server
                .publish_scribe()
                .await
                .map_err(|error| format!("publish_scribe: {error}"))?;

            trigger_global_forge_compaction(server, total_rows).await?;
            total_rows
        } else {
            let (batch_tx, batch_rx) = tokio::sync::mpsc::channel::<
                Result<RecordBatch, std::io::Error>,
            >(INGEST_QUEUE_CAPACITY);
            let files_owned: Vec<PathBuf> = files.to_vec();
            let reader_schema = Arc::clone(&target_schema);
            let reader_handle = tokio::task::spawn_blocking(move || {
                stream_bulk_partitions_sequential(
                    &files_owned,
                    &reader_schema,
                    &batch_tx,
                    load_started,
                )
            });

            let batch_stream = futures_util::stream::unfold(batch_rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            let table_name = BifrostTableName::new(HITS_TABLE);
            let bulk_result = writer
                .bulk_load(
                    &table_name,
                    &target_schema,
                    batch_stream,
                    BulkLoadOptions::default(),
                )
                .await
                .map_err(|error| format!("bulk_load({HITS_TABLE}): {error}"));

            let reader_result = reader_handle
                .await
                .map_err(|error| format!("Parquet reader task panicked: {error}"))?;

            let receipt = match bulk_result {
                Ok(receipt) => receipt,
                Err(bulk_err) => return Err(bulk_err),
            };
            let streamed_rows = reader_result?;
            if receipt.rows_loaded != streamed_rows {
                return Err(format!(
                    "bulk_load({HITS_TABLE}) row count mismatch: streamed {streamed_rows} rows, committed {} rows",
                    receipt.rows_loaded
                ));
            }
            eprintln!(
                "[clickbench] bulk_load committed snapshot={} rows={} files_written={} bytes_written={} ({:.2} GiB) in {:.2}s",
                receipt.snapshot_id,
                receipt.rows_loaded,
                receipt.files_written,
                receipt.bytes_written,
                to_gib(receipt.bytes_written),
                load_started.elapsed().as_secs_f64(),
            );
            receipt.rows_loaded
        };

        let verified_load_rows = count_hits_rows(&Bifrost::query_only(&client)).await?;
        if verified_load_rows != total_rows {
            return Err(format!(
                "post-load SELECT COUNT(*) mismatch: loaded {total_rows} rows, queried {verified_load_rows} rows"
            ));
        }
        storage::sync_directory_and_fs(&server.storage_dir())?;
        let load_time_secs = load_started.elapsed().as_secs_f64();
        let mut storage = measure_published_storage(&server.storage_dir())?;
        storage.total_disk_bytes =
            storage
                .total_disk_bytes
                .saturating_add(storage::measure_directory_tree_bytes(
                    &server.workdir().join(".wyrd"),
                )?);
        if self.config.files == TOTAL_PARTITIONS {
            if total_rows != EXPECTED_FULL_CLICKBENCH_ROWS {
                return Err(format!(
                    "post-load row count {total_rows} does not match ClickBench's expected {EXPECTED_FULL_CLICKBENCH_ROWS} rows"
                ));
            }
            if storage.total_disk_bytes < MIN_FULL_CLICKBENCH_DATA_BYTES {
                return Err(format!(
                    "post-load data_size {} bytes is below ClickBench's 5 GB partial-load guard",
                    storage.total_disk_bytes
                ));
            }
        }
        let rows_per_sec = if load_time_secs > 0.0 {
            total_rows as f64 / load_time_secs
        } else {
            0.0
        };

        let tenant_id = server
            .tenants()
            .first()
            .map(|t| t.tenant_id.clone())
            .unwrap_or_default();
        Ok((
            LoadMetrics {
                load_time_secs,
                rows_loaded: total_rows,
                rows_per_sec,
                data_size_bytes: storage.live_data_bytes(),
                published_objects: storage.live_data_objects(),
                live_vortex_bytes: storage.live_vortex_bytes,
                live_vortex_objects: storage.live_vortex_objects,
                live_parquet_bytes: storage.live_parquet_bytes,
                live_parquet_objects: storage.live_parquet_objects,
                total_disk_bytes: storage.total_disk_bytes,
                total_vortex_bytes: storage.total_vortex_bytes,
                total_vortex_objects: storage.total_vortex_objects,
                storage_format: storage.format,
                startup_time_secs: None,
                startup_breakdown: Vec::new(),
            },
            LoadedTableContext {
                target_schema,
                physical_layout,
                tenant_id,
            },
        ))
    }

    /// Runs the selected ClickBench queries `runs` times each with optional
    /// profiling and optional `--cold-per-query` server restarts.
    async fn execute_queries(
        &self,
        server: &mut LocalServer,
        binary: &Path,
        server_env: &[(&'static str, &'static str)],
        profiles_dir: &Path,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<
        (
            Vec<QueryTiming>,
            ProfileNote,
            Option<WorkDiagnosticsCollector>,
            RuntimeMemoryCapture,
            Option<HardwareCountersReport>,
        ),
        String,
    > {
        let all_queries = bundled_queries()?;
        let selected: Vec<usize> = match &self.config.queries {
            Some(ids) => ids.clone(),
            None => (0..all_queries.len()).collect(),
        };

        if self.config.mode.hardware_perf_enabled() {
            eprintln!(
                "[clickbench] hardware counter mode active; official latency qualification disabled"
            );
        }
        let mut profile_note = ProfileNote {
            requested: self.config.mode.profile_mode().is_some(),
            mode: self.config.mode.profile_mode(),
            ..ProfileNote::default()
        };

        let cpu_profiler = match self.config.mode {
            ClickBenchMode::ProfileCpu => {
                fs::create_dir_all(profiles_dir).map_err(|error| {
                    format!("create profiles dir {}: {error}", profiles_dir.display())
                })?;
                let mut targets = Vec::new();
                if let Some(pid) = server.pid() {
                    targets.push((Role::Server, pid));
                }
                targets.push((Role::Driver, std::process::id()));
                Profiler::start(
                    Path::new(SAMPLY),
                    &targets,
                    &profiles_dir.join("queries"),
                    &self.root.join(SYMBOLS),
                )
            }
            _ => Profiler::disabled(),
        };

        let heap_enabled = self.config.mode.heap_profile_enabled();
        let heap_url = heap_enabled.then(|| server.heap_profile_url());
        if heap_enabled {
            fs::create_dir_all(profiles_dir).map_err(|error| {
                format!("create profiles dir {}: {error}", profiles_dir.display())
            })?;
        }
        let mut heap_profiler = HeapProfiler::start(heap_url, heap_enabled, profiles_dir).await;

        let (timings, peak) = (Vec::with_capacity(selected.len()), None::<u64>);
        let work = self
            .config
            .work_diagnostics_enabled()
            .then(WorkDiagnosticsCollector::new);
        let hw_enabled = self.config.mode.hardware_perf_enabled();
        let hw_cancel = Arc::new(std::sync::atomic::AtomicBool::new(cancel.is_cancelled()));
        let hw_cancel_task = hw_enabled.then(|| {
            let flag = Arc::clone(&hw_cancel);
            let token = cancel.clone();
            tokio::spawn(async move {
                token.cancelled().await;
                flag.store(true, std::sync::atomic::Ordering::Release);
            })
        });
        let hw = hw_enabled.then(|| {
            HardwarePerfCollector::start_with_cancel(server.pid(), Arc::clone(&hw_cancel))
        });
        let alloc_open = if self.config.mode.exact_allocations_enabled() {
            Some(open_allocation_window().await)
        } else {
            None
        };
        let limits = query_limits();
        let initial_client = bench_client(server)?;
        let initial_bifrost = Bifrost::query_only(&initial_client);
        let mut loop_state = (
            timings,
            peak,
            work,
            hw,
            self,
            server,
            initial_bifrost,
            cancel,
        );
        let loop_res = modes::run_queries_with_cancel(
            &selected,
            cancel,
            &mut loop_state,
            |state, query_id| {
                let (timings, peak_rss, work, hw, runner, srv, bf, cancel) = state;
                let sql = rewrite_hits_sql(&all_queries[query_id]);
                let hw_cancel = Arc::clone(&hw_cancel);
                Box::pin(async move {
                    let mut restart_ready_ms = None;
                    if runner.config.cold_isolation == ColdRunIsolation::PerQueryRestart {
                        eprintln!(
                            "[clickbench] Q{query_id:02}: stop -> flush OS page cache -> start wyrd-server for official cold run..."
                        );
                        let repo_root = runner.root.clone();
                        let ready = srv.restart_after(binary, server_env, move |storage_dir, workdir| {
                            storage::flush_os_page_cache_for_dirs(&[storage_dir, workdir], &repo_root)
                        })
                        .await
                        .map_err(|error| {
                            format!(
                                "cold restart + OS cache flush before Q{query_id:02}: {error}"
                            )
                        })?;
                        restart_ready_ms = Some(ready.as_secs_f64() * 1e3);
                        let refreshed = bench_client(srv)?;
                        *bf = Bifrost::query_only(&refreshed);
                    }
                    let (runs, verify) = (runner.config.runs, runner.config.verify);
                    let mut timing = QueryTiming {
                        query_id,
                        sql: sql.clone(),
                        restart_ready_ms,
                        ..QueryTiming::default()
                    };
                    let query_mem_sampler = srv.memory_peak();
                    let request = BifrostQueryRequest {
                        sql,
                        params: Vec::new(),
                        deadline_ms: Some(QUERY_DEADLINE_MS),
                        row_limit: None,
                        profile: false,
                    };
                    for run_idx in 0..runs {
                        Self::run_repetition(
                            (run_idx, verify),
                            (cancel, &hw_cancel),
                            &mut timing,
                            (work, hw),
                            || async {
                                bf.collect_bounded(&request, limits)
                                    .await
                                    .map(|c| (c.schema, c.batches))
                            },
                        )
                        .await?;
                    }

                    let fmt_ms = |o: Option<f64>, d: &str| {
                        o.map_or_else(
                            || d.into(),
                            |s| format!("{}ms", work_reports::fmt_opt_ms(Some(s * 1e3))),
                        )
                    };
                    let cold_str = fmt_ms(timing.cold_secs(), "ERR");
                    let hot_str = fmt_ms(timing.best_hot_secs(), "-");
                    eprintln!(
                        "[clickbench] Q{query_id:02}: cold={cold_str} hot={hot_str} rows={:?}{}",
                        timing.rows,
                        timing
                            .error
                            .as_ref()
                            .map_or_else(String::new, |e| format!(" ERROR: {e}"))
                    );

                    let sampled_peak = query_mem_sampler
                        .and_then(|s| s.finish().ok())
                        .map(|r| r.peak);
                    let sampled_current = srv.resident_memory();
                    let query_peak = sampled_peak.max(sampled_current);
                    *peak_rss = (*peak_rss).max(query_peak);
                    timing.rss = (sampled_current.is_some() || query_peak.is_some()).then_some(
                        QueryRssMetrics {
                            current_rss_bytes: sampled_current,
                            peak_rss_bytes: query_peak,
                        },
                    );
                    timings.push(timing);
                    Ok(())
                })
            },
        )
        .await;
        let (timings, _peak, work, hw, _, server, _, _) = loop_state;
        let cancel_err = loop_res.err();
        let hw_report = hw.map(HardwarePerfCollector::finalize);
        if let Some(task) = hw_cancel_task {
            task.abort();
        }
        if heap_enabled {
            heap_profiler.capture("queries").await;
        }
        profile_note.absorb(cpu_profiler.finish());
        heap_profiler.finish(&mut profile_note);
        let mem =
            finalize_runtime_memory_capture(server, alloc_open, heap_enabled, profile_note.clone())
                .await;
        if let Some(err) = cancel_err {
            return Err(err);
        }
        Ok((timings, profile_note, work, mem, hw_report))
    }

    /// Projects query timings into run-manifest repetition entries.
    pub(crate) fn manifest_repetitions(timings: &[QueryTiming]) -> Vec<RepetitionManifestEntry> {
        timings
            .iter()
            .flat_map(|t| {
                t.run_secs
                    .iter()
                    .enumerate()
                    .map(|(idx, &elapsed_secs)| RepetitionManifestEntry {
                        query_id: t.query_id,
                        repetition: idx + 1,
                        trace_id: t.run_trace_ids.get(idx).cloned().flatten(),
                        elapsed_secs,
                        cancelled: t.run_cancelled.get(idx).copied().unwrap_or(false),
                        error: t.run_errors.get(idx).cloned().flatten(),
                    })
            })
            .collect()
    }

    /// Executes one timed repetition with benchmark trace propagation (when
    /// work or hardware collection is active), immediate hardware disable, and
    /// post-validation hardware `succeeded` publication.
    ///
    /// # Errors
    ///
    /// Returns an error if `--verify` batch canonicalization fails.
    async fn run_repetition<F, Fut, E>(
        (run_idx, verify): (usize, bool),
        (cancel, hw_cancel): (
            &tokio_util::sync::CancellationToken,
            &std::sync::atomic::AtomicBool,
        ),
        timing: &mut QueryTiming,
        (work, hw): (
            &mut Option<WorkDiagnosticsCollector>,
            &mut Option<HardwarePerfCollector>,
        ),
        execute: F,
    ) -> Result<(), String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(SchemaRef, Vec<RecordBatch>), E>>,
        E: std::fmt::Display,
    {
        let q = timing.query_id;
        let trace_ctx = (work.is_some() || hw.is_some()).then(generate_trace_context);
        let trace_id = trace_ctx.as_ref().map(|ctx| ctx.trace_id.clone());
        let mut hw_win = hw.as_mut().map(|hc| {
            let mut win = hc.begin_window(q, run_idx, trace_id.clone());
            win.mark_request_start();
            win
        });
        let outcome = time_request_before_processing(
            cancel,
            || with_caller_trace(trace_ctx, execute()),
            || {
                if let Some(win) = hw_win.as_mut() {
                    win.mark_request_end();
                }
                if let (Some(c), Some(tid)) = (work.as_mut(), trace_id.as_ref()) {
                    c.register_repetition(q, run_idx, tid.clone());
                }
            },
        )
        .await;
        if let Some(win) = hw_win.as_mut() {
            if cancel.is_cancelled() {
                hw_cancel.store(true, std::sync::atomic::Ordering::Release);
            }
            win.disable();
        }
        let hw_succeeded = match outcome {
            TimedOutcome::Completed {
                elapsed_secs,
                result: Ok((schema, batches)),
            } => {
                let row_count: usize = batches.iter().map(RecordBatch::num_rows).sum();
                if let Some(prev) = timing.rows
                    && prev != row_count
                {
                    let run = run_idx + 1;
                    let msg = format!(
                        "row count changed across runs: run 1 had {prev}, run {run} had {row_count}"
                    );
                    timing.record_failed_run(msg, trace_id, false);
                    false
                } else {
                    timing.rows.get_or_insert(row_count);
                    timing.run_rows.push(if verify {
                        timing.sample_col_names.get_or_insert_with(|| {
                            schema.fields().iter().map(|f| f.name().clone()).collect()
                        });
                        Some(canonical_rows(&batches)?)
                    } else {
                        None
                    });
                    timing.run_secs.push(Some(elapsed_secs));
                    timing.run_trace_ids.push(trace_id);
                    timing.run_cancelled.push(false);
                    timing.run_errors.push(None);
                    true
                }
            }
            other => {
                let (msg, reason, cancelled) = match other {
                    TimedOutcome::Completed { result: Err(e), .. } => {
                        let m = e.to_string();
                        (m.clone(), format!("query failed: {m}"), false)
                    }
                    _ => ("query cancelled".into(), "query cancelled".into(), true),
                };
                if let Some(c) = work.as_mut() {
                    c.register_not_applicable_with_trace(q, run_idx, trace_id.clone(), reason);
                }
                timing.record_failed_run(msg, trace_id, cancelled);
                false
            }
        };
        if let Some(win) = hw_win {
            win.finish(hw_succeeded, None);
        }
        Ok(())
    }

    /// Cross-checks executed query results against a bounded, spill-capable
    /// local DataFusion context reading the downloaded Parquet files directly.
    async fn verify_against_datafusion(
        &self,
        files: &[PathBuf],
        timings: &[QueryTiming],
        memory_limit_bytes: usize,
        target_partitions: usize,
    ) -> Result<usize, String> {
        let all_queries = bundled_queries()?;
        let expected_query_ids: Vec<usize> = match &self.config.queries {
            Some(ids) => ids.clone(),
            None => (0..all_queries.len()).collect(),
        };
        let ctx =
            report::build_bounded_verifier_context(memory_limit_bytes, target_partitions, None)?;
        report::verify_timings_against_datafusion(
            &ctx,
            files,
            timings,
            &expected_query_ids,
            self.config.runs,
        )
        .await
    }
}

/// Re-exported ClickBench query helpers from `clickbench_report`.
pub use report::{bundled_queries, rewrite_hits_sql};

/// Normalizes ClickBench's raw Parquet schema into an Apache Iceberg-compatible
/// Arrow schema for `bifrost.datasets.hits`.
#[must_use]
pub fn normalize_hits_schema(raw: &Schema) -> Schema {
    let fields: Vec<Field> = raw
        .fields()
        .iter()
        .map(|field| {
            let target_type = if field.name() == "EventDate" {
                DataType::Date32
            } else {
                match field.data_type() {
                    DataType::Int8 | DataType::Int16 | DataType::UInt8 | DataType::UInt16 => {
                        DataType::Int32
                    }
                    DataType::UInt32 => DataType::Int64,
                    DataType::Binary | DataType::LargeBinary | DataType::BinaryView => {
                        DataType::Utf8
                    }
                    other => other.clone(),
                }
            };
            Field::new(field.name(), target_type, false)
        })
        .collect();
    Schema::new(fields)
}

/// Casts one raw ClickBench Parquet batch into the normalized `target` schema.
///
/// Handles ClickBench's `UInt16` `EventDate` (days since epoch → `Date32`),
/// small integers (`Int16`/`UInt16` → `Int32`), and raw `Binary` text columns
/// (with lossy UTF-8 fallback if any row contains malformed bytes).
///
/// # Errors
///
/// Returns an error if any column cast or `RecordBatch` construction fails.
pub fn normalize_hits_batch(
    batch: &RecordBatch,
    target: &SchemaRef,
) -> Result<RecordBatch, String> {
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(target.fields().len());
    for (idx, target_field) in target.fields().iter().enumerate() {
        let source = batch.column(idx);
        let converted = if source.data_type() == target_field.data_type() {
            Arc::clone(source)
        } else if target_field.name() == "EventDate"
            && *target_field.data_type() == DataType::Date32
        {
            let as_i32 = cast(source, &DataType::Int32)
                .map_err(|error| format!("cast EventDate -> Int32: {error}"))?;
            cast(&as_i32, &DataType::Date32)
                .map_err(|error| format!("cast EventDate Int32 -> Date32: {error}"))?
        } else if *target_field.data_type() == DataType::Utf8
            && matches!(source.data_type(), DataType::Binary | DataType::LargeBinary)
        {
            let strict = CastOptions {
                safe: false,
                ..CastOptions::default()
            };
            match cast_with_options(source, &DataType::Utf8, &strict) {
                Ok(array) => array,
                Err(_) => storage::lossy_binary_to_utf8(source)?,
            }
        } else {
            cast(source, target_field.data_type()).map_err(|error| {
                format!(
                    "cast column '{}' ({:?} -> {:?}): {error}",
                    target_field.name(),
                    source.data_type(),
                    target_field.data_type()
                )
            })?
        };
        columns.push(converted);
    }

    RecordBatch::try_new(Arc::clone(target), columns)
        .map_err(|error| format!("build normalized RecordBatch: {error}"))
}

/// Ordered ClickBench `hits` sort-key columns shared by default and tuned layouts.
const HITS_SORT_COLUMNS: [&str; 5] = ["CounterID", "EventDate", "UserID", "EventTime", "WatchID"];

/// Builds the canonical ascending, nulls-last ClickBench `hits` sort keys.
fn hits_sort_keys() -> Vec<SortKeyWire> {
    HITS_SORT_COLUMNS
        .iter()
        .map(|column| SortKeyWire {
            column: (*column).to_owned(),
            direction: SortDirectionWire::Asc,
            null_order: NullOrderWire::Last,
        })
        .collect()
}

/// Formats the summary load-footprint message shared by `--load-only` and
/// post-load restart logs.
fn format_load_footprint(load: &LoadMetrics) -> String {
    format!(
        "[clickbench] loaded {} rows in {:.2}s ({:.0} rows/s), live {} objects ({:.2} GiB), total disk {:.2} GiB ({} vortex objects)",
        load.rows_loaded,
        load.load_time_secs,
        load.rows_per_sec,
        load.published_objects,
        to_gib(load.data_size_bytes),
        to_gib(load.total_disk_bytes),
        load.total_vortex_objects,
    )
}

/// Default (`tuned = no`) physical layout declaring ClickBench's canonical
/// 5-column sort order `(CounterID, EventDate, UserID, EventTime, WatchID)`
/// (matching ClickHouse `ORDER BY`) with zero manual secondary / Bloom indexes.
pub(super) fn default_hits_layout() -> PhysicalLayoutWire {
    PhysicalLayoutWire {
        time_column: None,
        partition_by: Vec::new(),
        sort_keys: hits_sort_keys(),
        bloom_columns: Vec::new(),
    }
}

/// Physical layout for `--tuned` ClickBench runs: sorts by
/// `(CounterID, EventDate, UserID, EventTime, WatchID)` ascending and enables
/// Bloom filters on high-cardinality equality-filter columns.
pub(super) fn tuned_hits_layout() -> PhysicalLayoutWire {
    PhysicalLayoutWire {
        time_column: None,
        partition_by: Vec::new(),
        sort_keys: hits_sort_keys(),
        bloom_columns: vec![
            "UserID".to_owned(),
            "CounterID".to_owned(),
            "RefererHash".to_owned(),
            "URLHash".to_owned(),
        ],
    }
}

/// Concatenates one partition's normalized batches and sorts them lexicographically
/// by `(CounterID, EventDate, UserID, EventTime, WatchID)` ascending (nulls last)
/// so Scribe's published row groups preserve tight min/max statistics.
fn sort_hits_partition(schema: &SchemaRef, batches: &[RecordBatch]) -> Result<RecordBatch, String> {
    let combined = concat_batches(schema, batches)
        .map_err(|error| format!("concat partition batches for sort: {error}"))?;
    let opts = SortOptions {
        descending: false,
        nulls_first: false,
    };
    let sort_columns = HITS_SORT_COLUMNS
        .into_iter()
        .map(|name| {
            let idx = schema
                .index_of(name)
                .map_err(|error| format!("missing sort key column '{name}': {error}"))?;
            Ok(SortColumn {
                values: Arc::clone(combined.column(idx)),
                options: Some(opts),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let indices = lexsort_to_indices(&sort_columns, None)
        .map_err(|error| format!("lexsort partition batches: {error}"))?;
    let sorted_columns = combined
        .columns()
        .iter()
        .map(|col| {
            take(col.as_ref(), &indices, None)
                .map_err(|error| format!("take sorted column: {error}"))
        })
        .collect::<Result<Vec<_>, String>>()?;
    RecordBatch::try_new(Arc::clone(schema), sorted_columns)
        .map_err(|error| format!("build sorted partition RecordBatch: {error}"))
}

/// Computes the ordered Parquet file prefetch depth for bulk loading from a
/// positive CPU count, scaling proportionally (`cpus / 2`, minimum `4`) with
/// no arbitrary upper cap and bounded by `total_files`.
const fn bulk_prefetch_concurrency_for_cpus(cpus: usize, total_files: usize) -> usize {
    let half = cpus / 2;
    let desired = if half < 4 { 4 } else { half };
    let max_files = if total_files == 0 { 1 } else { total_files };
    if desired < max_files {
        desired
    } else {
        max_files
    }
}

/// Resolves the ordered Parquet file prefetch depth for `Bifrost::bulk_load`,
/// honoring `WYRD_CPU_LIMIT` when set (unless `WYRD_USE_NATIVE_RESOURCES=1`)
/// and otherwise scaling from [`std::thread::available_parallelism`].
fn bulk_prefetch_concurrency(total_files: usize) -> usize {
    let use_native = std::env::var("WYRD_USE_NATIVE_RESOURCES")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let env_cpus = if use_native {
        None
    } else {
        std::env::var("WYRD_CPU_LIMIT")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&v| v > 0)
    };
    let cpus = env_cpus.unwrap_or_else(|| {
        std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get)
    });
    bulk_prefetch_concurrency_for_cpus(cpus, total_files)
}

/// Decodes one ClickBench Parquet partition file for `--tuned` runs,
/// normalizes its schema, sorts the partition by the tuned sort key, splits
/// oversized batches, and enqueues each slice into `batch_tx`.
///
/// # Errors
///
/// Returns an error string when the Parquet file cannot be opened or decoded,
/// schema normalization or tuned partition sorting fails, or the ingest channel
/// closes early because a sender task failed.
fn read_and_enqueue_tuned_partition(
    path: &Path,
    target_schema: &SchemaRef,
    batch_tx: &tokio::sync::mpsc::Sender<RecordBatch>,
) -> Result<u64, String> {
    let mut partition_batches = Vec::new();
    let file_rows =
        storage::for_each_normalized_hits_batch_in_group(path, None, target_schema, |batch| {
            partition_batches.push(batch);
            Ok(())
        })?;
    if !partition_batches.is_empty() {
        let sorted = sort_hits_partition(target_schema, &partition_batches)?;
        for slice in split_batch_by_bytes(sorted, MAX_INGEST_BATCH_BYTES) {
            batch_tx
                .blocking_send(slice)
                .map_err(|_| "ingest batch channel closed".to_owned())?;
        }
    }
    Ok(file_rows)
}

/// Writes `batch` to `HITS_TABLE`, recursively halving it if skewed wide
/// string rows cause the slice to exceed gRPC `max_message_bytes`.
async fn write_batch_adaptive(writer: &Bifrost, batch: RecordBatch) -> Result<(), String> {
    let mut stack = vec![batch];
    while let Some(slice) = stack.pop() {
        match writer.write_batch(HITS_TABLE, &slice).await {
            Ok(()) => {}
            Err(error) => {
                let msg = error.to_string();
                if msg.contains("payload too large") && slice.num_rows() > 1 {
                    let mid = slice.num_rows() / 2;
                    stack.push(slice.slice(mid, slice.num_rows() - mid));
                    stack.push(slice.slice(0, mid));
                } else {
                    return Err(format!("write_batch({HITS_TABLE}): {msg}"));
                }
            }
        }
    }
    Ok(())
}

/// Copies rows `offset..offset + len` of `batch` into freshly allocated compact
/// Arrow buffers so `arrow_ipc::StreamWriter` never serializes an oversized
/// parent string buffer retained by `RecordBatch::slice`.
fn compact_batch_slice(batch: &RecordBatch, offset: usize, len: usize) -> RecordBatch {
    let start = u32::try_from(offset).unwrap_or(u32::MAX);
    let end = u32::try_from(offset.saturating_add(len)).unwrap_or(u32::MAX);
    let indices = arrow::array::UInt32Array::from_iter_values(start..end);
    let Ok(columns) = batch
        .columns()
        .iter()
        .map(|col| take(col.as_ref(), &indices, None))
        .collect::<Result<Vec<_>, _>>()
    else {
        return batch.slice(offset, len);
    };
    RecordBatch::try_new(batch.schema(), columns).unwrap_or_else(|_| batch.slice(offset, len))
}

/// Splits `batch` into row slices whose compacted Arrow in-memory size stays
/// within `max_bytes`.
///
/// `RecordBatch::slice` shares parent buffers (so `arrow_ipc::StreamWriter`
/// would still serialize the full parent string buffer). Whenever `batch`
/// exceeds `max_bytes`, each slice is materialized into compact buffers via
/// [`compact_batch_slice`] and recursively halved if skewed string columns
/// still keep a slice over `max_bytes`.
fn split_batch_by_bytes(batch: RecordBatch, max_bytes: usize) -> Vec<RecordBatch> {
    let rows = batch.num_rows();
    let mem = batch.get_array_memory_size();
    if rows <= 1 || mem <= max_bytes {
        return vec![batch];
    }
    let chunks = mem.div_ceil(max_bytes).max(2);
    let rows_per_chunk = rows.div_ceil(chunks).max(1);
    let mut pending = Vec::with_capacity(chunks);
    let mut offset = 0;
    while offset < rows {
        let len = (rows - offset).min(rows_per_chunk);
        pending.push(compact_batch_slice(&batch, offset, len));
        offset += len;
    }

    let mut out = Vec::with_capacity(pending.len());
    let mut stack: Vec<RecordBatch> = pending.into_iter().rev().collect();
    while let Some(slice) = stack.pop() {
        if slice.num_rows() <= 1 || slice.get_array_memory_size() <= max_bytes {
            out.push(slice);
        } else {
            let mid = slice.num_rows() / 2;
            stack.push(compact_batch_slice(&slice, mid, slice.num_rows() - mid));
            stack.push(compact_batch_slice(&slice, 0, mid));
        }
    }
    out
}

#[path = "clickbench_report.rs"]
pub(crate) mod report;
#[path = "clickbench_state.rs"]
mod state;
#[path = "clickbench_storage.rs"]
mod storage;

use report::{
    ReportContext, build_result_json, canonical_rows, count_hits_rows, git_revision,
    merge_work_diagnostics_rss, publish_and_qualify, query_limits,
    render_diagnostics_console_table, render_summary_markdown,
    render_summary_markdown_with_diagnostics, render_summary_markdown_with_reports, to_gib,
};
use storage::{
    bench_client, clickbench_server_env, default_data_dir, measure_published_storage,
    parquet_footer_valid, read_parquet_schema, restore_postgres_dump, save_clickbench_state,
    stream_bulk_partitions_sequential, trigger_global_forge_compaction,
};

#[cfg(test)]
#[path = "work_diagnostics_tests.rs"]
mod work_diagnostics_tests;

#[cfg(test)]
#[path = "clickbench_tests.rs"]
mod tests;
