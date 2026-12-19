//! ClickHouse ClickBench benchmark runner for Bifrost.
//!
//! Downloads ClickBench's official partitioned Parquet dataset
//! (`hits_{0..99}.parquet`), normalizes its 105-column schema for Apache
//! Iceberg, ingests all rows through `Bifrost::bulk_load` (or
//! `Bifrost::write_batch` + Scribe + Forge compaction under `--tuned`) into
//! `bifrost.datasets.hits`, restarts the release `wyrd-server` (16 vCPU / 32
//! GiB benchmark pod shape) to clear all in-process caches, and runs the 43
//! official ClickBench SQL queries (3 runs per query: 1 cold + 2 hot) with
//! optional CPU/heap profiling and DataFusion result verification.

use arrow::array::{Array, ArrayRef, BinaryArray, LargeBinaryArray, RecordBatch, StringBuilder};
use arrow::compute::{
    CastOptions, SortColumn, SortOptions, cast, cast_with_options, concat_batches,
    lexsort_to_indices, take,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use datafusion::prelude::{ParquetReadOptions, SessionConfig, SessionContext};
use futures_util::StreamExt as _;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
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
    ALLOCATIONS_SCHEMA_VERSION, ClickBenchAllocationsArtifact, ClickBenchArtifactProvenance,
    ClickBenchRunManifest, RUN_MANIFEST_SCHEMA_VERSION, RepetitionManifestEntry, TimedOutcome,
    create_immutable_run_dir, default_run_id, file_sha256_hex, immutable_run_dir,
    parse_clickbench_profile_mode, parse_query_list, run_with_ctrl_c_token, select_exclusive_mode,
    time_request_before_processing, validate_run_id, workload_slug, write_allocations_artifact,
    write_run_manifest, write_work_diagnostics_artifact,
};
pub use modes::{ClickBenchMode, ReuseRegime};

use work_diagnostics::{
    ExecutionProvenance, WorkDiagnosticsCollector, generate_trace_context,
    load_work_diagnostics_json, write_work_diagnostics_json,
};
use work_reports::{
    FourMemoryFamiliesReport, ReportProvenance, RuntimeMemoryCapture, build_work_and_memory_report,
    finalize_runtime_memory_capture, open_allocation_window, write_work_and_memory_json,
};

/// Base URL of ClickBench's official 100-file partitioned Parquet dataset.
const CLICKBENCH_BASE_URL: &str =
    "https://datasets.clickhouse.com/hits_compatible/athena_partitioned";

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickBenchRunMode {
    /// Load (or reuse saved state) and execute the ClickBench query suite.
    Full,
    /// Load, compact, and persist state under `--keep-state` without running queries.
    LoadOnly,
}

/// Parsed CLI configuration for `capacity clickbench`.
#[derive(Debug, Clone)]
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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    #[serde(default = "default_storage_format")]
    pub storage_format: String,
}

/// Default storage format when loading older saved state JSON without the field.
fn default_storage_format() -> String {
    "parquet".to_owned()
}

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

/// Execution timings and status for one ClickBench query.
#[derive(Debug, Clone, Serialize)]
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
        self.run_secs
            .iter()
            .skip(1)
            .filter_map(|&v| v)
            .reduce(f64::min)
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
    /// Descriptive comment (pod shape and file count).
    pub comment: String,
    /// Benchmark tags.
    pub tags: Vec<String>,
    /// Load time in seconds (ClickBench standard field).
    pub load_time: f64,
    /// Total on-disk storage footprint in bytes (ClickBench standard `du -sb` field).
    pub data_size: u64,
    /// ClickBench standard 43-entry result matrix: `[cold_s, hot1_s, hot2_s]`.
    pub result: Vec<Vec<Option<f64>>>,
    /// Wyrd-specific metadata and diagnostics.
    pub wyrd: WyrdMetadata,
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
                        "unknown clickbench flag '{other}'; expected --files, --queries, --family, --runs, --data-dir, --keep-state, --reuse-state, --load-only, --verify, --tuned, --profile <cpu|heap>, --diagnostics, --allocations, --hardware, --run-id, --reuse-regime, --control-diagnostics, --control-hardware, or --allow-dirty"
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
        if run_mode == ClickBenchRunMode::LoadOnly
            && (!mode.official_latency_eligible()
                || control_diagnostics.is_some()
                || control_hardware.is_some())
        {
            return Err(format!(
                "query diagnostic flags (mode '{}') are not permitted with --load-only",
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

        let (pod_vcpus, pod_mem_bytes) = effective_server_pod_budget(&host);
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

        let (parquet_files, server, load) = if let Some(state_dir) = &self.config.reuse_state {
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
            eprintln!("[clickbench] starting release wyrd-server (16 vCPU / 32 GiB)...");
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
                    "[clickbench] loaded {} rows in {:.2}s ({:.0} rows/s), live {} objects ({:.2} GiB), total disk {:.2} GiB ({} vortex objects); --load-only set, stopping server.",
                    load.rows_loaded,
                    load.load_time_secs,
                    load.rows_per_sec,
                    load.published_objects,
                    to_gib(load.data_size_bytes),
                    to_gib(load.total_disk_bytes),
                    load.total_vortex_objects,
                );
                server
                    .stop(&out_dir.join("server-load.log"))
                    .await
                    .map_err(|error| format!("stop wyrd-server after --load-only: {error}"))?;
                return Ok(0);
            }

            eprintln!(
                "[clickbench] loaded {} rows in {:.2}s ({:.0} rows/s), live {} objects ({:.2} GiB), total disk {:.2} GiB ({} vortex objects); restarting server for cold queries...",
                load.rows_loaded,
                load.load_time_secs,
                load.rows_per_sec,
                load.published_objects,
                to_gib(load.data_size_bytes),
                to_gib(load.total_disk_bytes),
                load.total_vortex_objects,
            );

            if let Err(error) = server.restart(&binary, &server_env).await {
                let _ = server
                    .stop(&out_dir.join("server-restart-failed.log"))
                    .await;
                return Err(format!("restart wyrd-server after load: {error}"));
            }
            (parquet_files, server, load)
        };

        let client = bench_client(&server)?;
        let bifrost = Bifrost::query_only(&client);

        let profiles_dir = out_dir.join("profiles");
        let (mut timings, profile_note, mut work_collector, runtime_memory, mut hardware_report) =
            self.execute_queries(&server, &bifrost, &profiles_dir, &cancel)
                .await?;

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
        let mut repetitions = Vec::new();
        for timing in &timings {
            for (idx, elapsed) in timing.run_secs.iter().enumerate() {
                repetitions.push(RepetitionManifestEntry {
                    query_id: timing.query_id,
                    repetition: idx + 1,
                    trace_id: timing.run_trace_ids.get(idx).cloned().flatten(),
                    elapsed_secs: *elapsed,
                    cancelled: timing.run_cancelled.get(idx).copied().unwrap_or(false),
                    error: timing.run_errors.get(idx).cloned().flatten(),
                });
            }
        }
        let artifact_provenance = ClickBenchArtifactProvenance {
            workload: Some("clickbench".to_owned()),
            run_id: Some(run_id.clone()),
            mode: Some(self.config.mode.slug().to_owned()),
            reuse_regime: self.config.reuse_regime,
            files: Some(self.config.files),
            runs: Some(self.config.runs),
            queries: self.config.queries.clone(),
            execution_scope: Some(execution_scope.clone()),
            tuned: Some(self.config.tuned),
            server_vcpus: Some(pod_vcpus),
            server_memory_gib: Some(pod_mem_bytes >> 30),
            commit: Some(commit.clone()),
            dirty: Some(dirty),
            sha256: None,
        };
        let server_log_text = fs::read_to_string(&server_log).ok();
        let capture_mode = self.config.mode.slug().to_owned();
        let (work_diagnostics, work_diagnostics_path) = if let Some(mut collector) = work_collector
        {
            if let Some(text) = server_log_text.as_deref() {
                collector.ingest_log_lines(text.lines());
            }
            let mut report = collector.finalize();
            report.execution_provenance = Some(ExecutionProvenance {
                workload: "clickbench".to_owned(),
                files: self.config.files,
                queries: self.config.queries.clone(),
                runs: self.config.runs,
                tuned: self.config.tuned,
                capture_mode: capture_mode.clone(),
                dataset_rows: Some(load.rows_loaded),
                commit: Some(commit.clone()),
                dirty: Some(dirty),
            });
            merge_work_diagnostics_rss(&mut timings, &report);
            let raw_path = write_work_diagnostics_json(&profiles_dir, &report)?;
            let mut report_val = serde_json::to_value(&report)
                .map_err(|error| format!("serialize work diagnostics report: {error}"))?;
            let path = write_work_diagnostics_artifact(
                &raw_path,
                &mut report_val,
                &artifact_provenance,
                &repetitions,
            )?;
            (Some(report), Some(path))
        } else {
            (None, None)
        };

        if self.config.mode.exact_allocations_enabled() {
            let empty_work = work_diagnostics::WorkDiagnosticsReport {
                schema_version: work_diagnostics::WORK_DIAGNOSTICS_SCHEMA_VERSION_V2,
                repetitions: Vec::new(),
                unmatched_profile_records: 0,
                source_provenance: Some("allocations".to_owned()),
                execution_provenance: None,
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
                provenance: artifact_provenance,
                allocation_window,
                allocation_error,
                memory_families: mem,
                repetitions: repetitions.clone(),
            };
            let alloc_path = write_allocations_artifact(&profiles_dir, &alloc_artifact)?;
            println!("allocations: {}", alloc_path.display());
        }

        let mut verification_passed = false;
        if self.config.verify {
            eprintln!("[clickbench] verifying query results against local DataFusion...");
            self.verify_against_datafusion(&parquet_files, &timings)
                .await?;
            verification_passed = true;
            eprintln!("[clickbench] DataFusion verification passed for all executed queries");
        }

        let failures: Vec<String> = timings
            .iter()
            .filter_map(|t| t.error.as_ref().map(|e| format!("Q{}: {e}", t.query_id)))
            .collect();

        let ctx = ReportContext {
            host: &host,
            commit: &commit,
            dirty,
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
                commit: Some(commit.clone()),
                dirty: Some(dirty),
                capture_mode,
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
        let result_sha256 = file_sha256_hex(&out_dir.join("result.json"))?;
        let manifest = ClickBenchRunManifest {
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
            result_sha256,
            repetitions,
        };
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
        if self.config.files != state.manifest.dataset_checksum.file_count {
            return Err(format!(
                "state reuse validation failed (1 mismatch(es)); create a fresh state directory with --keep-state:\n  - dataset_checksum.file_count [requested]: expected={}, found={}",
                state.manifest.dataset_checksum.file_count, self.config.files
            ));
        }
        let parquet_files = if self.config.verify {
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

    /// Downloads missing `hits_{0..N-1}.parquet` partitions into `data_dir`.
    async fn download_dataset(&self) -> Result<Vec<PathBuf>, String> {
        fs::create_dir_all(&self.config.data_dir).map_err(|error| {
            format!(
                "create clickbench data dir {}: {error}",
                self.config.data_dir.display()
            )
        })?;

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

        let load_time_secs = load_started.elapsed().as_secs_f64();
        let storage = measure_published_storage(&server.storage_dir())?;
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
            },
            LoadedTableContext {
                target_schema,
                physical_layout,
                tenant_id,
            },
        ))
    }

    /// Runs the selected ClickBench queries `runs` times each with optional profiling.
    async fn execute_queries(
        &self,
        server: &LocalServer,
        bifrost: &Bifrost,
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

        let timings = Vec::with_capacity(selected.len());
        let running_peak_rss_bytes: Option<u64> = None;
        let work_collector = self
            .config
            .work_diagnostics_enabled()
            .then(WorkDiagnosticsCollector::new);
        let hw_cancel = Arc::new(std::sync::atomic::AtomicBool::new(cancel.is_cancelled()));
        let hw_cancel_task = (self.config.mode == ClickBenchMode::Hardware).then(|| {
            let flag = Arc::clone(&hw_cancel);
            let token = cancel.clone();
            tokio::spawn(async move {
                token.cancelled().await;
                flag.store(true, std::sync::atomic::Ordering::Release);
            })
        });
        let hw_collector = (self.config.mode == ClickBenchMode::Hardware).then(|| {
            HardwarePerfCollector::start_with_cancel(server.pid(), Arc::clone(&hw_cancel))
        });
        let alloc_open = if self.config.mode.exact_allocations_enabled() {
            Some(open_allocation_window().await)
        } else {
            None
        };
        let (limits, mut loop_state) = (
            query_limits(),
            (
                timings,
                running_peak_rss_bytes,
                work_collector,
                hw_collector,
                self,
                server,
                bifrost,
                cancel,
            ),
        );
        let loop_res = modes::run_queries_with_cancel(&selected, cancel, &mut loop_state, |(timings, running_peak_rss_bytes, work_collector, hw_collector, runner, server, bifrost, cancel), query_id| {
            let sql = rewrite_hits_sql(&all_queries[query_id]);
            let hw_cancel = Arc::clone(&hw_cancel);
            Box::pin(async move {
            let (runs, verify) = (runner.config.runs, runner.config.verify);
            let mut run_secs = Vec::with_capacity(runs);
            let mut run_rows: Vec<Option<Vec<Vec<String>>>> = Vec::with_capacity(runs);
            let mut run_trace_ids: Vec<Option<String>> = Vec::with_capacity(runs);
            let mut run_cancelled: Vec<bool> = Vec::with_capacity(runs);
            let mut run_errors: Vec<Option<String>> = Vec::with_capacity(runs);
            let mut expected_rows: Option<usize> = None;
            let mut first_error: Option<String> = None;
            let mut sample_col_names: Option<Vec<String>> = None;
            let query_mem_sampler = server.memory_peak();
            for run_idx in 0..runs {
                let request = BifrostQueryRequest {
                    sql: sql.clone(),
                    params: Vec::new(),
                    deadline_ms: Some(QUERY_DEADLINE_MS),
                };
                let trace_ctx = work_collector.as_ref().map(|_| generate_trace_context());
                let trace_id = trace_ctx.as_ref().map(|ctx| ctx.trace_id.clone());
                let mut hw_win = hw_collector
                    .as_mut()
                    .map(|hc| hc.begin_window(query_id, run_idx, trace_id.clone()));
                if let Some(win) = hw_win.as_mut() {
                    win.mark_request_start();
                }
                let outcome = time_request_before_processing(
                    cancel,
                    || async {
                        match trace_ctx {
                            Some(ctx) => {
                                with_caller_trace(
                                    Some(ctx),
                                    bifrost.collect_bounded(&request, limits),
                                )
                                .await
                            }
                            None => bifrost.collect_bounded(&request, limits).await,
                        }
                    },
                    || {
                        if let Some(win) = hw_win.as_mut() {
                            win.mark_request_end();
                        }
                        if let (Some(collector), Some(tid)) =
                            (work_collector.as_mut(), trace_id.as_ref())
                        {
                            collector.register_repetition(query_id, run_idx, tid.clone());
                        }
                    },
                )
                .await;
                if let Some(win) = hw_win {
                    if cancel.is_cancelled() {
                        hw_cancel.store(true, std::sync::atomic::Ordering::Release);
                    }
                    let ok = matches!(outcome, TimedOutcome::Completed { result: Ok(_), .. });
                    win.finish(ok, None);
                }
                match outcome {
                    TimedOutcome::Completed {
                        elapsed_secs,
                        result: Ok(collected),
                    } => {
                        let row_count: usize =
                            collected.batches.iter().map(RecordBatch::num_rows).sum();
                        if let Some(prev) = expected_rows {
                            if prev != row_count {
                                let msg = format!(
                                    "row count changed across runs: run 1 had {prev}, run {} had {row_count}",
                                    run_idx + 1
                                );
                                if first_error.is_none() {
                                    first_error = Some(msg.clone());
                                }
                                run_secs.push(None);
                                run_rows.push(None);
                                run_trace_ids.push(trace_id);
                                run_cancelled.push(false);
                                run_errors.push(Some(msg));
                                continue;
                            }
                        } else {
                            expected_rows = Some(row_count);
                        }
                        if verify {
                            if sample_col_names.is_none() {
                                sample_col_names = Some(
                                    collected
                                        .schema
                                        .fields()
                                        .iter()
                                        .map(|f| f.name().clone())
                                        .collect(),
                                );
                            }
                            run_rows.push(Some(canonical_rows(&collected.batches)?));
                        } else {
                            run_rows.push(None);
                        }
                        run_secs.push(Some(elapsed_secs));
                        run_trace_ids.push(trace_id);
                        run_cancelled.push(false);
                        run_errors.push(None);
                    }
                    TimedOutcome::Completed {
                        result: Err(error), ..
                    } => {
                        let msg = error.to_string();
                        if let Some(collector) = work_collector.as_mut() {
                            collector.register_not_applicable_with_trace(
                                query_id,
                                run_idx,
                                trace_id.clone(),
                                format!("query failed: {msg}"),
                            );
                        }
                        if first_error.is_none() {
                            first_error = Some(msg.clone());
                        }
                        run_secs.push(None);
                        run_rows.push(None);
                        run_trace_ids.push(trace_id);
                        run_cancelled.push(false);
                        run_errors.push(Some(msg));
                    }
                    TimedOutcome::Cancelled => {
                        let msg = "query cancelled".to_owned();
                        if let Some(collector) = work_collector.as_mut() {
                            collector.register_not_applicable_with_trace(
                                query_id,
                                run_idx,
                                trace_id.clone(),
                                msg.clone(),
                            );
                        }
                        if first_error.is_none() {
                            first_error = Some(msg.clone());
                        }
                        run_secs.push(None);
                        run_rows.push(None);
                        run_trace_ids.push(trace_id);
                        run_cancelled.push(true);
                        run_errors.push(Some(msg));
                    }
                }
            }

            let cold_str = run_secs
                .first()
                .copied()
                .flatten()
                .map_or_else(|| "ERR".to_owned(), |s| format!("{:.1}ms", s * 1_000.0));
            let hot_str = run_secs
                .iter()
                .skip(1)
                .filter_map(|&v| v)
                .reduce(f64::min)
                .map_or_else(|| "-".to_owned(), |s| format!("{:.1}ms", s * 1_000.0));
            eprintln!(
                "[clickbench] Q{query_id:02}: cold={cold_str} hot={hot_str} rows={:?}{}",
                expected_rows,
                first_error
                    .as_ref()
                    .map_or_else(String::new, |e| format!(" ERROR: {e}"))
            );

            let sampled_peak = query_mem_sampler
                .and_then(|sampler| sampler.finish().ok())
                .map(|readings| readings.peak);
            let sampled_current = server.resident_memory();
            for candidate in [sampled_peak, sampled_current].into_iter().flatten() {
                *running_peak_rss_bytes =
                    Some(running_peak_rss_bytes.map_or(candidate, |prev| prev.max(candidate)));
            }
            let query_rss = if sampled_current.is_some() || running_peak_rss_bytes.is_some() {
                Some(QueryRssMetrics {
                    current_rss_bytes: sampled_current,
                    peak_rss_bytes: *running_peak_rss_bytes,
                })
            } else {
                None
            };

            timings.push(QueryTiming {
                query_id,
                sql,
                run_secs,
                rows: expected_rows,
                error: first_error,
                rss: query_rss,
                run_trace_ids,
                run_cancelled,
                run_errors,
                    run_rows,
                    sample_col_names,
                });
                Ok(())
                })
            },
        )
        .await;
        let (timings, _peak, work_collector, hw_collector, _, _, _, _) = loop_state;
        let cancel_err = loop_res.err();
        let hardware_report = hw_collector.map(HardwarePerfCollector::finalize);
        if let Some(task) = hw_cancel_task {
            task.abort();
        }
        if heap_enabled {
            heap_profiler.capture("queries").await;
        }
        profile_note.absorb(cpu_profiler.finish());
        heap_profiler.finish(&mut profile_note);
        let runtime_memory =
            finalize_runtime_memory_capture(server, alloc_open, heap_enabled, profile_note.clone())
                .await;
        if let Some(err) = cancel_err {
            return Err(err);
        }
        Ok((
            timings,
            profile_note,
            work_collector,
            runtime_memory,
            hardware_report,
        ))
    }

    /// Cross-checks executed query results against local DataFusion reading the
    /// downloaded Parquet files directly.
    async fn verify_against_datafusion(
        &self,
        files: &[PathBuf],
        timings: &[QueryTiming],
    ) -> Result<(), String> {
        let all_queries = bundled_queries()?;
        let mut session_config = SessionConfig::new();
        session_config
            .options_mut()
            .execution
            .parquet
            .binary_as_string = true;
        let ctx = SessionContext::new_with_config(session_config);

        let mut union_parts = Vec::with_capacity(files.len());
        for (idx, path) in files.iter().enumerate() {
            let table_name = format!("hits_raw_{idx}");
            let path_str = path.to_string_lossy();
            ctx.register_parquet(
                &table_name,
                path_str.as_ref(),
                ParquetReadOptions::default(),
            )
            .await
            .map_err(|error| format!("register {table_name} in DataFusion: {error}"))?;
            union_parts.push(format!(
                r#"SELECT * EXCEPT ("EventDate"), CAST(CAST("EventDate" AS INTEGER) AS DATE) AS "EventDate" FROM {table_name}"#
            ));
        }
        let view_ddl = format!("CREATE VIEW hits AS {}", union_parts.join(" UNION ALL "));
        ctx.sql(&view_ddl)
            .await
            .map_err(|error| format!("create hits view in DataFusion: {error}"))?
            .collect()
            .await
            .map_err(|error| format!("materialize hits view: {error}"))?;

        for timing in timings {
            if timing.error.is_some() {
                continue;
            }
            let df_sql = &all_queries[timing.query_id];
            let df_batches = ctx
                .sql(df_sql)
                .await
                .map_err(|error| format!("DataFusion plan Q{}: {error}", timing.query_id))?
                .collect()
                .await
                .map_err(|error| format!("DataFusion exec Q{}: {error}", timing.query_id))?;

            let df_row_count: usize = df_batches.iter().map(RecordBatch::num_rows).sum();
            let bifrost_row_count = timing.rows.unwrap_or(0);
            if df_row_count != bifrost_row_count {
                return Err(format!(
                    "verification mismatch on Q{}: Bifrost returned {bifrost_row_count} rows, DataFusion returned {df_row_count} rows",
                    timing.query_id
                ));
            }
            let df_rows = canonical_rows(&df_batches)?;
            let df_col_names: Vec<String> = df_batches
                .first()
                .map(|b| {
                    b.schema()
                        .fields()
                        .iter()
                        .map(|f| f.name().clone())
                        .collect()
                })
                .unwrap_or_default();

            let captured_runs: Vec<(usize, &[Vec<String>])> = timing
                .run_rows
                .iter()
                .enumerate()
                .filter_map(|(idx, rows)| rows.as_deref().map(|r| (idx, r)))
                .collect();
            if captured_runs.is_empty() {
                continue;
            }

            if timing.query_id == 17 {
                let reference_groups = fetch_q17_reference_groups(&ctx, &captured_runs).await?;
                for (run_idx, run_rows) in &captured_runs {
                    verify_q17_membership(run_rows, &reference_groups, df_row_count)
                        .map_err(|err| format!("Q17 run {}: {err}", run_idx + 1))?;
                }
            } else if timing.query_id == 24 {
                let reference_timed = fetch_q24_reference_boundary(&ctx, df_row_count).await?;
                for (run_idx, run_rows) in &captured_runs {
                    verify_q24_ordered_boundary(run_rows, &reference_timed, df_row_count)
                        .map_err(|err| format!("Q24 run {}: {err}", run_idx + 1))?;
                }
            } else if let Err(initial_err) = verify_all_runs(
                timing.query_id,
                timing.sample_col_names.as_deref().unwrap_or(&[]),
                &df_col_names,
                &timing.run_rows,
                &df_rows,
                None,
            ) {
                if let Some((key_col, has_limit, has_offset)) =
                    ordered_sort_key_column(timing.query_id, &df_col_names)
                    && (has_limit || has_offset)
                    && !df_rows.is_empty()
                {
                    let mut boundary_keys = Vec::new();
                    if has_offset && let Some(k) = df_rows.first().and_then(|r| r.get(key_col)) {
                        boundary_keys.push(k.clone());
                    }
                    if has_limit
                        && let Some(k) = df_rows.last().and_then(|r| r.get(key_col))
                        && !boundary_keys
                            .iter()
                            .any(|existing| cells_match(existing, k))
                    {
                        boundary_keys.push(k.clone());
                    }
                    let pool = fetch_ordered_boundary_pool(
                        &ctx,
                        df_sql,
                        key_col,
                        &df_batches,
                        &boundary_keys,
                    )
                    .await?;
                    verify_all_runs(
                        timing.query_id,
                        timing.sample_col_names.as_deref().unwrap_or(&[]),
                        &df_col_names,
                        &timing.run_rows,
                        &df_rows,
                        Some(&pool),
                    )?;
                } else {
                    return Err(initial_err);
                }
            }
        }
        Ok(())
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
            Field::new(field.name(), target_type, true)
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
                Err(_) => lossy_binary_to_utf8(source)?,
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

/// Default (`tuned = no`) physical layout declaring ClickBench's natural
/// `(CounterID, EventDate)` sort order (matching `hits_{0..99}.parquet`'s
/// ClickHouse `MergeTree` leading sort prefix) and selective Bloom filters on
/// high-cardinality point-lookup columns (`UserID`, `URLHash`, `RefererHash`).
pub(super) fn default_hits_layout() -> PhysicalLayoutWire {
    let sort_key = |column: &str| SortKeyWire {
        column: column.to_owned(),
        direction: SortDirectionWire::Asc,
        null_order: NullOrderWire::Last,
    };
    PhysicalLayoutWire {
        time_column: None,
        partition_by: Vec::new(),
        sort_keys: vec![
            sort_key("CounterID"),
            sort_key("EventDate"),
            sort_key("UserID"),
            sort_key("EventTime"),
            sort_key("WatchID"),
        ],
        bloom_columns: vec![
            "UserID".to_owned(),
            "URLHash".to_owned(),
            "RefererHash".to_owned(),
        ],
    }
}

/// Physical layout for `--tuned` ClickBench runs: sorts row groups by
/// `(CounterID, EventDate, UserID, EventTime)` ascending (mirroring ClickHouse's
/// `MergeTree ORDER BY`) and enables Parquet Bloom filters on the high-cardinality
/// equality-filter columns (`UserID`, `CounterID`, `RefererHash`, `URLHash`).
pub(super) fn tuned_hits_layout() -> PhysicalLayoutWire {
    let sort_key = |column: &str| SortKeyWire {
        column: column.to_owned(),
        direction: SortDirectionWire::Asc,
        null_order: NullOrderWire::Last,
    };
    PhysicalLayoutWire {
        time_column: None,
        partition_by: Vec::new(),
        sort_keys: vec![
            sort_key("CounterID"),
            sort_key("EventDate"),
            sort_key("UserID"),
            sort_key("EventTime"),
            sort_key("WatchID"),
        ],
        bloom_columns: vec![
            "UserID".to_owned(),
            "CounterID".to_owned(),
            "RefererHash".to_owned(),
            "URLHash".to_owned(),
        ],
    }
}

/// Concatenates one partition's normalized batches and sorts them lexicographically
/// by `(CounterID, EventDate, UserID, EventTime)` ascending (nulls last) so
/// Scribe's published Parquet row groups preserve tight min/max statistics.
fn sort_hits_partition(schema: &SchemaRef, batches: &[RecordBatch]) -> Result<RecordBatch, String> {
    let combined = concat_batches(schema, batches)
        .map_err(|error| format!("concat partition batches for sort: {error}"))?;
    let opts = SortOptions {
        descending: false,
        nulls_first: false,
    };
    let sort_columns = ["CounterID", "EventDate", "UserID", "EventTime"]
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

/// Reads and streams ClickBench Parquet partition files strictly sequentially
/// (file `i` finishes completely before file `i + 1` emits any batch) into
/// `batch_tx`, preserving deterministic locality for local BtrBlocks dictionary
/// encoding.
///
/// # Errors
///
/// Returns an error string when any Parquet file cannot be opened or decoded,
/// schema normalization fails, or the bulk-load stream channel closes early.
fn stream_bulk_partitions_sequential(
    files: &[PathBuf],
    target_schema: &SchemaRef,
    batch_tx: &tokio::sync::mpsc::Sender<Result<RecordBatch, std::io::Error>>,
    load_started: Instant,
) -> Result<u64, String> {
    struct PrefetchReader {
        idx: usize,
        rx: std::sync::mpsc::Receiver<Result<RecordBatch, String>>,
        handle: std::thread::JoinHandle<Result<u64, String>>,
    }

    let total_files = files.len();
    let mut total_rows: u64 = 0;

    // Prefetch Parquet files concurrently in proportion to configured CPU while
    // preserving exact file order (hits_0, hits_1, ..., hits_{N-1}) on the
    // outgoing bulk-load stream.
    let prefetch = bulk_prefetch_concurrency(total_files);
    let mut in_flight: std::collections::VecDeque<PrefetchReader> =
        std::collections::VecDeque::with_capacity(prefetch);

    let spawn_reader = |idx: usize, path: PathBuf, schema: SchemaRef| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<RecordBatch, String>>(8);
        let handle = std::thread::Builder::new()
            .name(format!("clickbench-parquet-{idx}"))
            .spawn(move || read_parquet_partition_to_sync(&path, &schema, &tx))
            .map_err(|error| format!("spawn Parquet reader thread: {error}"))?;
        Ok::<_, String>(PrefetchReader { idx, rx, handle })
    };

    let mut next_to_spawn = 0_usize;
    while next_to_spawn < total_files && in_flight.len() < prefetch {
        in_flight.push_back(spawn_reader(
            next_to_spawn,
            files[next_to_spawn].clone(),
            Arc::clone(target_schema),
        )?);
        next_to_spawn += 1;
    }

    while let Some(PrefetchReader { idx, rx, handle }) = in_flight.pop_front() {
        while let Ok(batch_res) = rx.recv() {
            match batch_res {
                Ok(slice) => {
                    batch_tx
                        .blocking_send(Ok(slice))
                        .map_err(|_| "bulk load batch channel closed".to_owned())?;
                }
                Err(error) => {
                    let _ = batch_tx.blocking_send(Err(std::io::Error::other(error.clone())));
                    return Err(error);
                }
            }
        }
        let file_rows = handle
            .join()
            .map_err(|_| "Parquet reader thread panicked".to_owned())??;
        total_rows += file_rows;
        let done = idx + 1;
        if done.is_multiple_of(10) || done == total_files {
            eprintln!(
                "[clickbench] streamed {done}/{total_files} files ({total_rows} rows, {:.1}s elapsed)",
                load_started.elapsed().as_secs_f64()
            );
        }
        if next_to_spawn < total_files {
            in_flight.push_back(spawn_reader(
                next_to_spawn,
                files[next_to_spawn].clone(),
                Arc::clone(target_schema),
            )?);
            next_to_spawn += 1;
        }
    }
    Ok(total_rows)
}

/// Decodes one ClickBench Parquet partition file into a bounded sync channel
/// for ordered prefetch streaming into `Bifrost::bulk_load`.
fn read_parquet_partition_to_sync(
    path: &Path,
    target_schema: &SchemaRef,
    batch_tx: &std::sync::mpsc::SyncSender<Result<RecordBatch, String>>,
) -> Result<u64, String> {
    let file = File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?;
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|error| format!("read Parquet {}: {error}", path.display()))?
        .with_batch_size(INGEST_BATCH_ROWS)
        .build()
        .map_err(|error| format!("build Parquet reader {}: {error}", path.display()))?;

    let mut file_rows: u64 = 0;
    for batch_result in reader {
        let raw_batch = batch_result
            .map_err(|error| format!("decode batch from {}: {error}", path.display()))?;
        if raw_batch.num_rows() == 0 {
            continue;
        }
        let batch = normalize_hits_batch(&raw_batch, target_schema)?;
        file_rows += u64::try_from(batch.num_rows()).unwrap_or(0);
        for slice in split_batch_by_bytes(batch, MAX_BULK_BATCH_BYTES) {
            if batch_tx.send(Ok(slice)).is_err() {
                return Err("bulk load prefetch channel closed".to_owned());
            }
        }
    }
    Ok(file_rows)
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
    let file = File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?;
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|error| format!("read Parquet {}: {error}", path.display()))?
        .with_batch_size(INGEST_BATCH_ROWS)
        .build()
        .map_err(|error| format!("build Parquet reader {}: {error}", path.display()))?;

    let mut file_rows: u64 = 0;
    let mut partition_batches = Vec::new();
    for batch_result in reader {
        let raw_batch = batch_result
            .map_err(|error| format!("decode batch from {}: {error}", path.display()))?;
        if raw_batch.num_rows() == 0 {
            continue;
        }
        let batch = normalize_hits_batch(&raw_batch, target_schema)?;
        file_rows += u64::try_from(batch.num_rows()).unwrap_or(0);
        partition_batches.push(batch);
    }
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

/// Lossily converts a `Binary` or `LargeBinary` column to `Utf8`.
fn lossy_binary_to_utf8(array: &ArrayRef) -> Result<ArrayRef, String> {
    let mut builder = StringBuilder::with_capacity(array.len(), array.len() * 16);
    if let Some(bin) = array.as_any().downcast_ref::<BinaryArray>() {
        for idx in 0..bin.len() {
            if bin.is_null(idx) {
                builder.append_null();
            } else {
                builder.append_value(String::from_utf8_lossy(bin.value(idx)));
            }
        }
        return Ok(Arc::new(builder.finish()));
    }
    if let Some(bin) = array.as_any().downcast_ref::<LargeBinaryArray>() {
        for idx in 0..bin.len() {
            if bin.is_null(idx) {
                builder.append_null();
            } else {
                builder.append_value(String::from_utf8_lossy(bin.value(idx)));
            }
        }
        return Ok(Arc::new(builder.finish()));
    }
    Err(format!(
        "unexpected binary array type {:?}",
        array.data_type()
    ))
}

#[path = "clickbench_report.rs"]
pub(crate) mod report;
#[path = "clickbench_state.rs"]
mod state;
#[path = "clickbench_storage.rs"]
mod storage;

use report::{
    ReportContext, build_result_json, canonical_rows, cells_match, count_hits_rows,
    effective_server_pod_budget, fetch_ordered_boundary_pool, fetch_q17_reference_groups,
    fetch_q24_reference_boundary, git_revision, merge_work_diagnostics_rss,
    ordered_sort_key_column, publish_and_qualify, query_limits, render_diagnostics_console_table,
    render_summary_markdown, render_summary_markdown_with_diagnostics,
    render_summary_markdown_with_reports, to_gib, verify_all_runs, verify_q17_membership,
    verify_q24_ordered_boundary,
};
use storage::{
    bench_client, clickbench_server_env, default_data_dir, measure_published_storage,
    parquet_footer_valid, read_parquet_schema, restore_postgres_dump, save_clickbench_state,
    trigger_global_forge_compaction,
};

#[cfg(test)]
#[path = "work_diagnostics_tests.rs"]
mod work_diagnostics_tests;

#[cfg(test)]
#[path = "clickbench_tests.rs"]
mod tests;
