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

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arrow::array::{Array, ArrayRef, BinaryArray, LargeBinaryArray, RecordBatch, StringBuilder};
use arrow::compute::{
    CastOptions, SortColumn, SortOptions, cast, cast_with_options, concat_batches,
    lexsort_to_indices, take,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use chrono::Utc;
use datafusion::prelude::{ParquetReadOptions, SessionConfig, SessionContext};
use futures_util::StreamExt as _;
use iceberg::spec::{DataFileFormat, Manifest, ManifestContentType, ManifestList, TableMetadata};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use wyrd_capacity::experiment::Role;
use wyrd_capacity::profile::{HeapProfiler, ProfileMode, ProfileNote, Profiler, SAMPLY, SYMBOLS};
use wyrd_capacity::release_server::{
    Host, LocalServer, SERVER_MEMORY_BYTES, SERVER_VCPUS, server_url,
};
use wyrd_client::bifrost::{
    Bifrost, BifrostOptions, BulkLoadOptions, CollectedQueryLimits, TableConfig,
};
use wyrd_client::config::ClientConfig;
use wyrd_client::transport::trace::with_caller_trace;
use wyrd_client::{GlobalConfig, WyrdClient};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::{
    BifrostQueryRequest, BifrostTableName, NullOrderWire, PhysicalLayoutWire, SortDirectionWire,
    SortKeyWire,
};

#[path = "work_diagnostics.rs"]
mod work_diagnostics;

use work_diagnostics::{
    EvidenceStatus, ORACLE_WORK_DIAGNOSTICS_ENV, WorkDiagnosticsCollector, WorkDiagnosticsReport,
    generate_trace_context, render_work_diagnostics_markdown, write_work_diagnostics_json,
};

/// Base URL of ClickBench's official 100-file partitioned Parquet dataset.
const CLICKBENCH_BASE_URL: &str =
    "https://datasets.clickhouse.com/hits_compatible/athena_partitioned";

/// Total number of partitions in ClickBench's official `hits_partitioned` dataset.
const TOTAL_PARTITIONS: usize = 100;

/// Total number of official ClickBench queries (`Q0..=Q42`).
const TOTAL_QUERIES: usize = 43;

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

/// All 43 official DataFusion ClickBench queries, one per line.
const QUERIES_SQL: &str =
    include_str!("../../../../../../benchmarks/fixtures/bifrost/clickbench/queries.sql");

/// Execution scope for one ClickBench invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickBenchRunMode {
    /// Load (or reuse saved state) and execute the ClickBench query suite.
    Full,
    /// Load, compact, and persist state under `--keep-state` without running queries.
    LoadOnly,
}

/// Opt-in mode for standalone Oracle query work-diagnostics capture
/// (`--diagnostics`) without attaching CPU or heap profilers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkDiagnosticsMode {
    /// Leave `WYRD_ORACLE_WORK_DIAGNOSTICS` unset unless `--profile cpu|both`
    /// requests it.
    #[default]
    Disabled,
    /// Enable `WYRD_ORACLE_WORK_DIAGNOSTICS=1`, collect
    /// `WorkDiagnosticsReport`, and print a concise per-query console table.
    Enabled,
}

impl WorkDiagnosticsMode {
    /// Returns `true` when standalone `--diagnostics` capture is enabled.
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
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
    /// Optional CPU/heap profiler attachment during the query phase.
    pub profile: Option<ProfileMode>,
    /// Whether to opt into Oracle work-diagnostics capture
    /// (`WYRD_ORACLE_WORK_DIAGNOSTICS=1`) and print a concise per-query
    /// diagnostics summary without attaching CPU/heap profilers.
    pub diagnostics: WorkDiagnosticsMode,
}

impl ClickBenchConfig {
    /// Returns `true` when Oracle work-diagnostics capture should be enabled
    /// for the server and query runner (`--diagnostics` or `--profile cpu|both`).
    #[must_use]
    pub fn work_diagnostics_enabled(&self) -> bool {
        self.diagnostics.is_enabled() || self.profile.is_some_and(ProfileMode::cpu)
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

/// Persisted state descriptor written by `--keep-state` and read by `--reuse-state`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedClickBenchState {
    files: usize,
    load: LoadMetrics,
    api_key: String,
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

    /// Returns the zero-based repetition index of the fastest hot run, falling
    /// back to run `0` (cold) if only run `0` succeeded.
    #[must_use]
    pub fn best_run_idx(&self) -> Option<usize> {
        self.run_secs
            .iter()
            .enumerate()
            .skip(1)
            .filter_map(|(idx, &v)| v.map(|secs| (idx, secs)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(idx, _)| idx)
            .or_else(|| self.cold_secs().map(|_| 0))
    }
}

/// Wyrd-specific metadata stored beside ClickBench's standard JSON fields.
#[derive(Debug, Clone, Serialize)]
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
    pub profile_mode: Option<String>,
    /// Notes and artifact paths from CPU/heap profiling.
    pub profile_notes: Vec<String>,
    /// Server process current resident set size in bytes at end of query phase.
    pub server_current_rss_bytes: Option<u64>,
    /// Server process peak resident set size (high-water mark) in bytes across
    /// the query phase.
    pub server_peak_rss_bytes: Option<u64>,
    /// Per-query server resident memory snapshots aligned with the 43-entry
    /// `result` matrix.
    pub query_rss: Vec<Option<QueryRssMetrics>>,
    /// Per-query error messages, if any queries failed.
    pub failures: Vec<String>,
}

/// ClickBench-compatible JSON result document (`result.json`).
#[derive(Debug, Clone, Serialize)]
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
        let mut runs = DEFAULT_RUNS;
        let mut data_dir = default_data_dir();
        let mut keep_state: Option<PathBuf> = None;
        let mut reuse_state: Option<PathBuf> = None;
        let mut run_mode = ClickBenchRunMode::Full;
        let mut verify = false;
        let mut tuned = false;
        let mut allow_dirty = false;
        let mut profile: Option<ProfileMode> = None;
        let mut diagnostics = WorkDiagnosticsMode::Disabled;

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
                    let mut selected = Vec::new();
                    for part in value.split(',') {
                        let trimmed = part.trim().trim_start_matches(['q', 'Q']);
                        let id: usize = trimmed
                            .parse()
                            .map_err(|_| format!("invalid query id '{part}' in --queries"))?;
                        if id >= TOTAL_QUERIES {
                            return Err(format!(
                                "query id {id} out of range 0..{}",
                                TOTAL_QUERIES - 1
                            ));
                        }
                        selected.push(id);
                    }
                    if selected.is_empty() {
                        return Err("--queries list cannot be empty".to_owned());
                    }
                    queries = Some(selected);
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
                    if profile.is_some() {
                        return Err("--profile may only be passed once".to_owned());
                    }
                    match arguments.get(i + 1).map(String::as_str) {
                        Some(next) if !next.starts_with("--") => {
                            profile = Some(ProfileMode::parse(next).ok_or_else(|| {
                                format!(
                                    "unknown --profile mode '{next}'; expected cpu, heap, or both"
                                )
                            })?);
                            i += 2;
                        }
                        _ => {
                            profile = Some(ProfileMode::Both);
                            i += 1;
                        }
                    }
                }
                "--diagnostics" => {
                    diagnostics = WorkDiagnosticsMode::Enabled;
                    i += 1;
                }
                other => {
                    return Err(format!(
                        "unknown clickbench flag '{other}'; expected --files, --queries, --runs, --data-dir, --keep-state, --reuse-state, --load-only, --verify, --tuned, --profile [cpu|heap|both], --diagnostics, or --allow-dirty"
                    ));
                }
            }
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
                profile,
                diagnostics,
            },
            root: root.to_path_buf(),
        })
    }

    /// Executes the full ClickBench lifecycle and writes `result.json` + `summary.md`.
    ///
    /// # Errors
    ///
    /// Returns an error if preflight checks, download, ingest, restart,
    /// verification, or artifact persistence fails.
    pub async fn run(&self) -> Result<u8, String> {
        let (commit, dirty) = git_revision(&self.root)?;
        if dirty && !self.config.allow_dirty {
            return Err(
                "working tree is dirty; commit changes or pass --allow-dirty to run clickbench"
                    .to_owned(),
            );
        }

        let host = Host::detect().map_err(|error| format!("detect host: {error}"))?;
        let run_stamp = Utc::now().format("%Y%m%dt%H%M%S%3fz").to_string();
        let out_dir = self
            .root
            .join("target/benchmarks/clickbench")
            .join(&run_stamp);
        fs::create_dir_all(&out_dir)
            .map_err(|error| format!("create output dir {}: {error}", out_dir.display()))?;

        let (pod_vcpus, pod_mem_bytes) = effective_server_pod_budget(&host);
        eprintln!(
            "[clickbench] host={} pod={}vCPU/{}GiB files={}/{} runs={} tuned={} verify={} profile={:?} diagnostics={}",
            host.describe(),
            pod_vcpus,
            pod_mem_bytes >> 30,
            self.config.files,
            TOTAL_PARTITIONS,
            self.config.runs,
            self.config.tuned,
            self.config.verify,
            self.config.profile,
            self.config.diagnostics.is_enabled(),
        );

        let binary = wyrd_capacity::capacity::release_binary()
            .map_err(|error| format!("locate release wyrd-server binary: {error}"))?;

        let server_env = clickbench_server_env(
            self.config.tuned,
            self.config.profile,
            self.config.diagnostics.is_enabled(),
        );
        // Keep load-phase server free of query work-diagnostics logging so
        // pre-restart load probes never pollute `server.log` for the query
        // phase's `work_diagnostics.json`.
        let load_server_env = clickbench_server_env(self.config.tuned, None, false);

        let (parquet_files, server, load) = if let Some(state_dir) = &self.config.reuse_state {
            let mut state = read_saved_state(state_dir)?;
            let storage_dir = state_dir.join("storage");
            if state.load.total_disk_bytes == 0 && storage_dir.exists() {
                let measured = measure_published_storage(&storage_dir)?;
                state.load.data_size_bytes = measured.live_data_bytes();
                state.load.published_objects = measured.live_data_objects();
                state.load.live_vortex_bytes = measured.live_vortex_bytes;
                state.load.live_vortex_objects = measured.live_vortex_objects;
                state.load.live_parquet_bytes = measured.live_parquet_bytes;
                state.load.live_parquet_objects = measured.live_parquet_objects;
                state.load.total_disk_bytes = measured.total_disk_bytes;
                state.load.total_vortex_bytes = measured.total_vortex_bytes;
                state.load.total_vortex_objects = measured.total_vortex_objects;
                state.load.storage_format = measured.format;
            }
            eprintln!(
                "[clickbench] reusing pre-loaded state in {} ({} rows, {} live objects / {:.2} GiB live, {:.2} GiB total disk / {} total vortex objects)...",
                state_dir.display(),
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
            let parquet_files = if self.config.verify {
                self.download_dataset().await?
            } else {
                Vec::new()
            };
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
            let load = match load_result {
                Ok(load) => load,
                Err(error) => {
                    let _ = server.stop(&out_dir.join("server-load-failed.log")).await;
                    return Err(error);
                }
            };

            if let Some(state_dir) = &self.config.keep_state {
                save_clickbench_state(state_dir, self.config.files, &load, server.api_key())?;
                eprintln!(
                    "[clickbench] saved reusable state in {} (pass --reuse-state {} to skip load)",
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
        let (mut timings, profile_note, mut work_collector) = self
            .execute_queries(&server, &bifrost, &profiles_dir)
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
        if let Err(error) = server.stop(&server_log).await {
            eprintln!("[clickbench] warning: server stop returned error: {error}");
        }

        let (work_diagnostics, work_diagnostics_path) = if let Some(mut collector) = work_collector
        {
            if server_log.exists()
                && let Err(error) = collector.ingest_log_file(&server_log)
            {
                eprintln!(
                    "[clickbench] warning: failed to read server log for work diagnostics: {error}"
                );
            }
            let report = collector.finalize();
            merge_work_diagnostics_rss(&mut timings, &report);
            let path = write_work_diagnostics_json(&profiles_dir, &report)?;
            (Some(report), Some(path))
        } else {
            (None, None)
        };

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
        let summary_md = match work_diagnostics.as_ref() {
            Some(report) => render_summary_markdown_with_diagnostics(&ctx, Some(report)),
            None => render_summary_markdown(&ctx),
        };

        let json_path = out_dir.join("result.json");
        let md_path = out_dir.join("summary.md");
        fs::write(
            &json_path,
            serde_json::to_string_pretty(&result_json)
                .map_err(|error| format!("serialize result.json: {error}"))?,
        )
        .map_err(|error| format!("write {}: {error}", json_path.display()))?;
        fs::write(&md_path, &summary_md)
            .map_err(|error| format!("write {}: {error}", md_path.display()))?;

        print!("{summary_md}");
        if self.config.diagnostics.is_enabled()
            && let Some(report) = work_diagnostics.as_ref()
        {
            print!("{}", render_diagnostics_console_table(&timings, report));
        }
        println!();
        println!("result:  {}", json_path.display());
        println!("summary: {}", md_path.display());
        if let Some(path) = work_diagnostics_path {
            println!("work:    {}", path.display());
        }

        if failures.is_empty() { Ok(0) } else { Ok(2) }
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
    ) -> Result<LoadMetrics, String> {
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
        let mut table_config = TableConfig::from_arrow(HITS_TABLE, Arc::clone(&target_schema))
            .map_err(|error| format!("build TableConfig for {HITS_TABLE}: {error}"))?;
        if self.config.tuned {
            table_config = table_config.with_layout(tuned_hits_layout());
        } else {
            table_config = table_config.with_layout(default_hits_layout());
        }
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

        Ok(LoadMetrics {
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
        })
    }

    /// Runs the selected ClickBench queries `runs` times each with optional profiling.
    async fn execute_queries(
        &self,
        server: &LocalServer,
        bifrost: &Bifrost,
        profiles_dir: &Path,
    ) -> Result<
        (
            Vec<QueryTiming>,
            ProfileNote,
            Option<WorkDiagnosticsCollector>,
        ),
        String,
    > {
        let all_queries = bundled_queries()?;
        let selected: Vec<usize> = match &self.config.queries {
            Some(ids) => ids.clone(),
            None => (0..all_queries.len()).collect(),
        };

        let mut profile_note = ProfileNote {
            requested: self.config.profile.is_some(),
            mode: self.config.profile,
            ..ProfileNote::default()
        };

        let cpu_profiler = match self.config.profile {
            Some(mode) if mode.cpu() => {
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

        let heap_enabled = self.config.profile.is_some_and(ProfileMode::heap);
        let heap_url = heap_enabled.then(|| server.heap_profile_url());
        if heap_enabled {
            fs::create_dir_all(profiles_dir).map_err(|error| {
                format!("create profiles dir {}: {error}", profiles_dir.display())
            })?;
        }
        let mut heap_profiler = HeapProfiler::start(heap_url, heap_enabled, profiles_dir).await;

        let mut timings = Vec::with_capacity(selected.len());
        let mut running_peak_rss_bytes: Option<u64> = None;
        let mut work_collector = self
            .config
            .work_diagnostics_enabled()
            .then(WorkDiagnosticsCollector::new);
        let limits = query_limits();

        for query_id in selected {
            let sql = rewrite_hits_sql(&all_queries[query_id]);
            let mut run_secs = Vec::with_capacity(self.config.runs);
            let mut run_rows: Vec<Option<Vec<Vec<String>>>> = Vec::with_capacity(self.config.runs);
            let mut expected_rows: Option<usize> = None;
            let mut first_error: Option<String> = None;
            let mut sample_col_names: Option<Vec<String>> = None;
            let query_mem_sampler = server.memory_peak();

            for run_idx in 0..self.config.runs {
                let request = BifrostQueryRequest {
                    sql: sql.clone(),
                    params: Vec::new(),
                    deadline_ms: Some(QUERY_DEADLINE_MS),
                };
                let trace_ctx = work_collector.as_ref().map(|_| generate_trace_context());
                let started = Instant::now();
                let query_result = match trace_ctx.clone() {
                    Some(ctx) => {
                        with_caller_trace(Some(ctx), bifrost.collect_bounded(&request, limits))
                            .await
                    }
                    None => bifrost.collect_bounded(&request, limits).await,
                };
                match query_result {
                    Ok(collected) => {
                        if let (Some(collector), Some(ctx)) = (work_collector.as_mut(), trace_ctx) {
                            collector.register_repetition(query_id, run_idx, ctx.trace_id);
                        }
                        let elapsed = started.elapsed().as_secs_f64();
                        let row_count: usize =
                            collected.batches.iter().map(RecordBatch::num_rows).sum();
                        if let Some(prev) = expected_rows {
                            if prev != row_count {
                                let msg = format!(
                                    "row count changed across runs: run 1 had {prev}, run {} had {row_count}",
                                    run_idx + 1
                                );
                                if first_error.is_none() {
                                    first_error = Some(msg);
                                }
                                run_secs.push(None);
                                run_rows.push(None);
                                continue;
                            }
                        } else {
                            expected_rows = Some(row_count);
                        }
                        if self.config.verify {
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
                        run_secs.push(Some(elapsed));
                    }
                    Err(error) => {
                        if let Some(collector) = work_collector.as_mut() {
                            collector.register_not_applicable_with_trace(
                                query_id,
                                run_idx,
                                trace_ctx.map(|ctx| ctx.trace_id),
                                format!("query failed: {error}"),
                            );
                        }
                        if first_error.is_none() {
                            first_error = Some(error.to_string());
                        }
                        run_secs.push(None);
                        run_rows.push(None);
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
                running_peak_rss_bytes =
                    Some(running_peak_rss_bytes.map_or(candidate, |prev| prev.max(candidate)));
            }
            let query_rss = if sampled_current.is_some() || running_peak_rss_bytes.is_some() {
                Some(QueryRssMetrics {
                    current_rss_bytes: sampled_current,
                    peak_rss_bytes: running_peak_rss_bytes,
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
                run_rows,
                sample_col_names,
            });
        }

        if heap_enabled {
            heap_profiler.capture("queries").await;
        }
        profile_note.absorb(cpu_profiler.finish());
        heap_profiler.finish(&mut profile_note);

        Ok((timings, profile_note, work_collector))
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

/// Returns the 43 bundled ClickBench queries (`Q0..=Q42`).
///
/// # Errors
///
/// Returns an error if the bundled fixture does not contain exactly 43 queries.
pub fn bundled_queries() -> Result<Vec<String>, String> {
    let queries: Vec<String> = QUERIES_SQL
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if queries.len() != TOTAL_QUERIES {
        return Err(format!(
            "bundled ClickBench fixture has {} queries, expected {TOTAL_QUERIES}",
            queries.len()
        ));
    }
    Ok(queries)
}

/// Rewrites `FROM hits` in a ClickBench query to target `bifrost.datasets.hits`.
#[must_use]
pub fn rewrite_hits_sql(sql: &str) -> String {
    sql.replace("FROM hits", &format!("FROM {HITS_TABLE}"))
}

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
fn default_hits_layout() -> PhysicalLayoutWire {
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
fn tuned_hits_layout() -> PhysicalLayoutWire {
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

/// Returns the default persistent ClickBench download cache directory.
fn default_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("WYRD_CLICKBENCH_DATA_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    PathBuf::from(home).join(".cache/wyrd/clickbench/hits_partitioned")
}

/// Checks whether `path` has a readable Parquet footer.
fn parquet_footer_valid(path: &Path) -> bool {
    File::open(path)
        .ok()
        .and_then(|file| ParquetRecordBatchReaderBuilder::try_new(file).ok())
        .is_some()
}

/// Reads the Arrow schema of a Parquet file.
fn read_parquet_schema(path: &Path) -> Result<SchemaRef, String> {
    let file =
        File::open(path).map_err(|error| format!("open Parquet {}: {error}", path.display()))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|error| format!("read Parquet metadata {}: {error}", path.display()))?;
    Ok(Arc::clone(builder.schema()))
}

/// Published object-store footprint for one ClickBench run, distinguishing
/// live data files referenced by the current Iceberg snapshot from total
/// on-disk bytes (including superseded files and metadata).
#[derive(Debug, Clone, PartialEq, Eq)]
struct PublishedStorageMetrics {
    /// Live `.vortex` data-file bytes referenced by the current Iceberg snapshot (`status != Deleted`).
    live_vortex_bytes: u64,
    /// Live `.vortex` data-file count referenced by the current Iceberg snapshot (`status != Deleted`).
    live_vortex_objects: u64,
    /// Live `.parquet` data-file bytes referenced by the current Iceberg snapshot (`status != Deleted`).
    live_parquet_bytes: u64,
    /// Live `.parquet` data-file count referenced by the current Iceberg snapshot (`status != Deleted`).
    live_parquet_objects: u64,
    /// Total bytes of all files on disk under `storage_dir` (data files, metadata, and superseded files).
    total_disk_bytes: u64,
    /// Total `.vortex` file bytes on disk under `storage_dir` (live + superseded).
    total_vortex_bytes: u64,
    /// Total `.vortex` file count on disk under `storage_dir` (live + superseded).
    total_vortex_objects: u64,
    /// Total `.parquet` file bytes on disk under `storage_dir` (live + superseded).
    total_parquet_bytes: u64,
    /// Total `.parquet` file count on disk under `storage_dir` (live + superseded).
    total_parquet_objects: u64,
    /// Detected live storage format: `"vortex"`, `"parquet"`, `"mixed"`, or `"unknown"`.
    format: String,
}

impl PublishedStorageMetrics {
    /// Returns total live data-file bytes (`.vortex` + `.parquet`) referenced by the current snapshot.
    const fn live_data_bytes(&self) -> u64 {
        self.live_vortex_bytes + self.live_parquet_bytes
    }

    /// Returns total live data-file object count (`.vortex` + `.parquet`) referenced by the current snapshot.
    const fn live_data_objects(&self) -> u64 {
        self.live_vortex_objects + self.live_parquet_objects
    }
}

/// Live data-file totals parsed from one Iceberg snapshot's manifests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct LiveSnapshotTotals {
    /// Live `.vortex` data-file bytes (`status != Deleted`).
    vortex_bytes: u64,
    /// Live `.vortex` data-file count (`status != Deleted`).
    vortex_objects: u64,
    /// Live `.parquet` data-file bytes (`status != Deleted`).
    parquet_bytes: u64,
    /// Live `.parquet` data-file count (`status != Deleted`).
    parquet_objects: u64,
}

/// Returns true when `path` is inside a `datasets/hits/metadata` directory.
fn is_hits_metadata_path(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let mut comps = parent.components().rev();
    matches!(
        (comps.next(), comps.next(), comps.next()),
        (Some(c0), Some(c1), Some(c2))
            if c0.as_os_str() == "metadata"
                && c1.as_os_str() == "hits"
                && c2.as_os_str() == "datasets"
    )
}

/// Extracts the leading numeric metadata version prefix from `<version>-<uuid>.metadata.json`
/// or `v<version>.metadata.json`, returning `0` when absent.
fn metadata_version_prefix(path: &Path) -> u64 {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return 0;
    };
    let stem = name.strip_suffix(".metadata.json").unwrap_or(name);
    let digits = stem
        .strip_prefix('v')
        .unwrap_or(stem)
        .split('-')
        .next()
        .unwrap_or("");
    digits.parse::<u64>().unwrap_or(0)
}

/// Resolves an Iceberg file URI (such as `file:///...` or a relative path) to a
/// local filesystem path under `storage_dir` or `metadata_dir`.
///
/// # Errors
///
/// Returns an error if a `file://` URI cannot be converted to a local filesystem path.
fn resolve_iceberg_local_path(
    uri: &str,
    storage_dir: &Path,
    metadata_dir: &Path,
) -> Result<PathBuf, String> {
    if uri.starts_with("file://") {
        if let Ok(parsed) = url::Url::parse(uri)
            && let Ok(path) = parsed.to_file_path()
        {
            return Ok(path);
        }
        return uri
            .strip_prefix("file://")
            .filter(|rest| !rest.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| format!("invalid file URI in Iceberg metadata: {uri}"));
    }
    let path = Path::new(uri);
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let under_storage = storage_dir.join(path);
    if under_storage.exists() {
        return Ok(under_storage);
    }
    Ok(metadata_dir.join(path))
}

/// Parses the latest Iceberg table metadata JSON and its current snapshot's Avro
/// manifest list and data manifests, summing only live (`status != Deleted`)
/// `.vortex` and `.parquet` data files.
///
/// # Errors
///
/// Returns an error if any metadata JSON, manifest list, or data manifest cannot
/// be read or parsed.
fn measure_live_snapshot_from_metadata(
    metadata_files: &[PathBuf],
    storage_dir: &Path,
) -> Result<LiveSnapshotTotals, String> {
    let hits_files: Vec<&PathBuf> = metadata_files
        .iter()
        .filter(|path| is_hits_metadata_path(path))
        .collect();
    let candidates: Vec<&PathBuf> = if hits_files.is_empty() {
        metadata_files.iter().collect()
    } else {
        hits_files
    };

    let mut latest: Option<(i64, i64, u64, PathBuf, TableMetadata)> = None;
    for path in candidates {
        let bytes = fs::read(path)
            .map_err(|error| format!("read Iceberg metadata {}: {error}", path.display()))?;
        let metadata: TableMetadata = serde_json::from_slice(&bytes)
            .map_err(|error| format!("parse Iceberg metadata {}: {error}", path.display()))?;
        let key = (
            metadata.last_updated_ms(),
            metadata.last_sequence_number(),
            metadata_version_prefix(path),
        );
        let replace = match &latest {
            None => true,
            Some((updated, seq, ver, prev_path, _)) => {
                (key.0, key.1, key.2, path.as_path()) > (*updated, *seq, *ver, prev_path.as_path())
            }
        };
        if replace {
            latest = Some((key.0, key.1, key.2, path.clone(), metadata));
        }
    }

    let Some((_, _, _, metadata_path, metadata)) = latest else {
        return Ok(LiveSnapshotTotals::default());
    };
    let Some(snapshot) = metadata.current_snapshot() else {
        return Ok(LiveSnapshotTotals::default());
    };
    let metadata_dir = metadata_path.parent().unwrap_or(storage_dir);
    let manifest_list_path =
        resolve_iceberg_local_path(snapshot.manifest_list(), storage_dir, metadata_dir)?;
    let manifest_list_bytes = fs::read(&manifest_list_path).map_err(|error| {
        format!(
            "read Iceberg manifest list {}: {error}",
            manifest_list_path.display()
        )
    })?;
    let manifest_list =
        ManifestList::parse_with_version(&manifest_list_bytes, metadata.format_version()).map_err(
            |error| {
                format!(
                    "parse Iceberg manifest list {}: {error}",
                    manifest_list_path.display()
                )
            },
        )?;

    let mut totals = LiveSnapshotTotals::default();
    let mut seen_paths = HashSet::<String>::new();
    for manifest_file in manifest_list.entries() {
        if manifest_file.content != ManifestContentType::Data {
            continue;
        }
        let manifest_path =
            resolve_iceberg_local_path(&manifest_file.manifest_path, storage_dir, metadata_dir)?;
        let manifest_bytes = fs::read(&manifest_path).map_err(|error| {
            format!("read Iceberg manifest {}: {error}", manifest_path.display())
        })?;
        let manifest = Manifest::parse_avro(&manifest_bytes).map_err(|error| {
            format!(
                "parse Iceberg manifest {}: {error}",
                manifest_path.display()
            )
        })?;
        for entry in manifest.entries() {
            if !entry.is_alive() {
                continue;
            }
            let data_file = entry.data_file();
            if !seen_paths.insert(data_file.file_path().to_owned()) {
                continue;
            }
            let file_bytes = data_file.file_size_in_bytes();
            let ext = Path::new(data_file.file_path())
                .extension()
                .and_then(|e| e.to_str());
            match ext {
                Some("vortex") => {
                    totals.vortex_bytes += file_bytes;
                    totals.vortex_objects += 1;
                }
                Some("parquet") => {
                    totals.parquet_bytes += file_bytes;
                    totals.parquet_objects += 1;
                }
                _ if data_file.file_format() == DataFileFormat::Parquet => {
                    totals.parquet_bytes += file_bytes;
                    totals.parquet_objects += 1;
                }
                _ => {}
            }
        }
    }
    Ok(totals)
}

/// Walks `storage_dir` recursively to compute total on-disk bytes and file
/// counts, and parses the latest Iceberg table metadata JSON and Avro
/// manifests (when present) to compute live data-file bytes and counts
/// referenced by the current snapshot (`status != Deleted`).
///
/// # Errors
///
/// Returns an error if `storage_dir` cannot be traversed, any file cannot be
/// stat'd, or Iceberg metadata/manifests present under `storage_dir` cannot be
/// read or parsed.
fn measure_published_storage(storage_dir: &Path) -> Result<PublishedStorageMetrics, String> {
    let mut total_disk_bytes = 0_u64;
    let mut total_parquet_bytes = 0_u64;
    let mut total_parquet_objects = 0_u64;
    let mut total_vortex_bytes = 0_u64;
    let mut total_vortex_objects = 0_u64;
    let mut metadata_files = Vec::new();
    let mut stack = vec![storage_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|error| format!("read storage dir {}: {error}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("read dir entry: {error}"))?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let meta = entry
                    .metadata()
                    .map_err(|error| format!("stat {}: {error}", path.display()))?;
                let len = meta.len();
                total_disk_bytes += len;
                match path.extension().and_then(|e| e.to_str()) {
                    Some("parquet") => {
                        total_parquet_bytes += len;
                        total_parquet_objects += 1;
                    }
                    Some("vortex") => {
                        total_vortex_bytes += len;
                        total_vortex_objects += 1;
                    }
                    _ => {
                        if path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.ends_with(".metadata.json"))
                        {
                            metadata_files.push(path);
                        }
                    }
                }
            }
        }
    }

    let live = if metadata_files.is_empty() {
        LiveSnapshotTotals {
            vortex_bytes: total_vortex_bytes,
            vortex_objects: total_vortex_objects,
            parquet_bytes: total_parquet_bytes,
            parquet_objects: total_parquet_objects,
        }
    } else {
        measure_live_snapshot_from_metadata(&metadata_files, storage_dir)?
    };

    let (has_vortex, has_parquet) = if live.vortex_objects > 0 || live.parquet_objects > 0 {
        (live.vortex_objects > 0, live.parquet_objects > 0)
    } else {
        (total_vortex_objects > 0, total_parquet_objects > 0)
    };
    let format = match (has_vortex, has_parquet) {
        (true, false) => "vortex",
        (false, true) => "parquet",
        (true, true) => "mixed",
        (false, false) => "unknown",
    }
    .to_owned();

    Ok(PublishedStorageMetrics {
        live_vortex_bytes: live.vortex_bytes,
        live_vortex_objects: live.vortex_objects,
        live_parquet_bytes: live.parquet_bytes,
        live_parquet_objects: live.parquet_objects,
        total_disk_bytes,
        total_vortex_bytes,
        total_vortex_objects,
        total_parquet_bytes,
        total_parquet_objects,
        format,
    })
}

/// Builds the extra server environment variables for one ClickBench run.
///
/// Normal (`!tuned`, non-heap-profiled) runs pass an empty slice so official
/// ClickBench runs work against a vanilla production `wyrd-server` binary
/// built without `--features bench`. Under `--tuned`, Vortex is pinned to the
/// `Balanced` compression preset and Parquet to `LZ4_RAW`, and
/// `WYRD_METRICS_BENCHMARK_SNAPSHOT=1` is enabled for Forge compaction metrics
/// (or when `--profile heap` / `--profile both` requests `/benchmark/heap`).
/// Under CPU diagnostic profiling (`--profile cpu` or `--profile both`),
/// `WYRD_ORACLE_WORK_DIAGNOSTICS=1` is enabled so settled Oracle `QueryProfile`
/// records emit per-query work counters without enabling capture on normal or
/// heap-only runs.
fn clickbench_server_env(
    tuned: bool,
    profile: Option<ProfileMode>,
    diagnostics: bool,
) -> Vec<(&'static str, &'static str)> {
    let mut env = Vec::new();
    if tuned {
        env.push(("WYRD_BIFROST_PARQUET_COMPRESSION", "lz4_raw"));
        env.push(("WYRD_BIFROST_VORTEX_COMPRESSION", "balanced"));
    }
    if tuned || profile.is_some_and(ProfileMode::heap) {
        env.push(("WYRD_METRICS_BENCHMARK_SNAPSHOT", "1"));
    }
    if diagnostics || profile.is_some_and(ProfileMode::cpu) {
        env.push((ORACLE_WORK_DIAGNOSTICS_ENV, "1"));
    }
    env
}

/// Builds a tenant `WyrdClient` authenticated against `server`.
fn bench_client(server: &LocalServer) -> Result<WyrdClient, String> {
    WyrdClient::with_config(ClientConfig {
        credential: Some(server.api_key().clone()),
        ..ClientConfig::from_global_with_overrides(
            &GlobalConfig::default(),
            Some(&server_url()),
            None,
        )
    })
    .map_err(|error| format!("build bench WyrdClient: {error}"))
}

/// Observed Forge compaction progress and table snapshot state used to verify
/// that the intended `small_files` compaction task actually completed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CompactionObservation {
    /// Current Iceberg snapshot id of `bifrost.datasets.hits`.
    snapshot_id: Option<i64>,
    /// Current `total-data-files` count from the table's snapshot summary.
    data_files: Option<u64>,
    /// Cumulative `bifrost_forge_task_attempts_total{task_type="small_files",result="succeeded"}`.
    succeeded_tasks: u64,
    /// Cumulative `bifrost_forge_task_failures_total{task_type="small_files"}`.
    failed_tasks: u64,
    /// Currently running `bifrost_forge_active_tasks{task_type="small_files"}`.
    active_tasks: u64,
    /// Cumulative `bifrost_forge_input_files_total{task_type="small_files"}`.
    input_files: u64,
    /// Cumulative `bifrost_forge_output_files_total{task_type="small_files"}`.
    output_files: u64,
}

/// Evaluates whether the intended Forge `small_files` compaction task has
/// settled between `before` and `current`.
///
/// Requires explicit `small_files` task completion (`succeeded_tasks >
/// before.succeeded_tasks` and `active_tasks == 0`), a new snapshot ID,
/// rewritten input and output file evidence, and a valid post-compaction
/// data-file count so an unrelated snapshot change is never mistaken for
/// completed global-sort compaction.
///
/// # Errors
///
/// Returns an error if a `small_files` compaction task failed without any
/// succeeding task and no compaction task remains active.
fn evaluate_compaction_progress(
    before: &CompactionObservation,
    current: &CompactionObservation,
) -> Result<bool, String> {
    if current.failed_tasks > before.failed_tasks
        && current.active_tasks == 0
        && current.succeeded_tasks == before.succeeded_tasks
    {
        return Err(format!(
            "Forge small_files compaction task failed (failures {} -> {}, snapshot={:?})",
            before.failed_tasks, current.failed_tasks, current.snapshot_id
        ));
    }
    if current.succeeded_tasks <= before.succeeded_tasks
        || current.active_tasks > 0
        || current.snapshot_id == before.snapshot_id
    {
        return Ok(false);
    }
    if current.input_files <= before.input_files || current.output_files <= before.output_files {
        return Ok(false);
    }
    let Some(after_files) = current.data_files else {
        return Ok(false);
    };
    if after_files == 0 {
        return Err("Forge compaction produced 0 active data files".to_owned());
    }
    if let Some(before_files) = before.data_files
        && before_files > 1
        && after_files > before_files
    {
        return Err(format!(
            "Forge compaction increased data file count from {before_files} to {after_files}"
        ));
    }
    Ok(true)
}

/// Snapshots Forge `small_files` compaction counters from `server`.
///
/// # Errors
///
/// Returns an error if the server metrics endpoint cannot be queried.
async fn sample_compaction_observation(
    server: &LocalServer,
    snapshot_id: Option<i64>,
    data_files: Option<&str>,
) -> Result<CompactionObservation, String> {
    let metrics = server
        .metrics()
        .await
        .map_err(|error| format!("read server metrics during Forge compaction: {error}"))?;
    let sum_u64 = |family: &str, labels: &[&str]| -> u64 {
        let value = metrics.sum(family, labels);
        if !value.is_finite() || value <= 0.0 {
            0
        } else {
            format!("{:.0}", value.round()).parse::<u64>().unwrap_or(0)
        }
    };
    Ok(CompactionObservation {
        snapshot_id,
        data_files: data_files.and_then(|s| s.parse::<u64>().ok()),
        succeeded_tasks: sum_u64(
            "bifrost_forge_task_attempts_total",
            &["task_type=\"small_files\"", "result=\"succeeded\""],
        ),
        failed_tasks: sum_u64(
            "bifrost_forge_task_failures_total",
            &["task_type=\"small_files\""],
        ),
        active_tasks: sum_u64("bifrost_forge_active_tasks", &["task_type=\"small_files\""]),
        input_files: sum_u64(
            "bifrost_forge_input_files_total",
            &["task_type=\"small_files\""],
        ),
        output_files: sum_u64(
            "bifrost_forge_output_files_total",
            &["task_type=\"small_files\""],
        ),
    })
}

/// Enables Forge compaction on `bifrost.datasets.hits` under `--tuned`, waits
/// for the intended `small_files` global merge-sort compaction task over
/// `(CounterID, EventDate, UserID, EventTime)` to finish, and verifies
/// resulting file and sort-order evidence before measurements begin.
///
/// # Errors
///
/// Returns an error if the catalog cannot be reached, the table properties
/// cannot be updated, the Forge task fails or times out, or post-compaction
/// row-count / sort-order evidence checks fail.
async fn trigger_global_forge_compaction(
    server: &LocalServer,
    expected_rows: u64,
) -> Result<(), String> {
    const COMPACTION_TIMEOUT: Duration = Duration::from_mins(15);

    let tenant_setup = server
        .tenants()
        .first()
        .ok_or_else(|| "clickbench server provisioned no tenant".to_owned())?;
    let tenant: DataTenantId = tenant_setup
        .tenant_id
        .parse()
        .map_err(|error| format!("parse tenant id: {error}"))?;

    let enabled = server
        .enable_compaction(tenant, "datasets", "hits", 1, true)
        .await
        .map_err(|error| format!("enable Forge compaction on hits: {error}"))?;
    if enabled.skipped {
        eprintln!("[clickbench] hits table already has 1 data file; skipping Forge compaction");
        return Ok(());
    }
    let before = sample_compaction_observation(
        server,
        enabled.before_snapshot_id,
        enabled.before_data_files.as_deref(),
    )
    .await?;

    eprintln!(
        "[clickbench] enabled Forge global merge-sort compaction on {HITS_TABLE} (before_snapshot={:?}, files={:?}); waiting for small_files task completion...",
        before.snapshot_id, before.data_files
    );

    let started = Instant::now();
    let mut last_log = Instant::now();
    let settled = loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let status = server
            .compaction_status(tenant, "datasets", "hits")
            .await
            .map_err(|error| format!("reload hits table during Forge compaction: {error}"))?;
        let current = sample_compaction_observation(
            server,
            status.current_snapshot_id,
            status.data_files.as_deref(),
        )
        .await?;
        if evaluate_compaction_progress(&before, &current)? {
            break current;
        }
        if last_log.elapsed() >= Duration::from_secs(15) {
            eprintln!(
                "[clickbench] still waiting for Forge global sort compaction ({:.0}s elapsed, active={}, succeeded={}, files={:?})...",
                started.elapsed().as_secs_f64(),
                current.active_tasks,
                current
                    .succeeded_tasks
                    .saturating_sub(before.succeeded_tasks),
                current.data_files
            );
            last_log = Instant::now();
        }
        if started.elapsed() >= COMPACTION_TIMEOUT {
            return Err(format!(
                "timed out after {}s waiting for Forge compaction on {HITS_TABLE}",
                COMPACTION_TIMEOUT.as_secs()
            ));
        }
    };

    // Verify resulting file and sort-order evidence before measuring --tuned.
    let client = bench_client(server)?;
    let bifrost = Bifrost::query_only(&client);
    let after_rows = count_hits_rows(&bifrost).await?;
    if after_rows != expected_rows {
        return Err(format!(
            "post-compaction row count mismatch on {HITS_TABLE}: expected {expected_rows}, got {after_rows}"
        ));
    }
    let order_probe = BifrostQueryRequest {
        sql: format!(
            r#"SELECT "CounterID", "EventDate", "UserID", "EventTime" FROM {HITS_TABLE} ORDER BY "CounterID", "EventDate", "UserID", "EventTime" LIMIT 1"#
        ),
        params: Vec::new(),
        deadline_ms: Some(QUERY_DEADLINE_MS),
    };
    let probe_res = bifrost
        .collect_bounded(&order_probe, query_limits())
        .await
        .map_err(|error| format!("post-compaction sort-order probe failed: {error}"))?;
    let probe_rows: usize = probe_res.batches.iter().map(RecordBatch::num_rows).sum();
    if expected_rows > 0 && probe_rows == 0 {
        return Err("post-compaction sort-order probe returned 0 rows".to_owned());
    }
    let storage = measure_published_storage(&server.storage_dir())?;
    if storage.live_data_objects() == 0 {
        return Err("post-compaction storage contains 0 live published data files".to_owned());
    }
    eprintln!(
        "[clickbench] Forge global sort compaction settled in {:.1}s (snapshot={:?}, files={:?}->{:?}, rewritten={}->{}, live={:.2} GiB/{} objects, disk={:.2} GiB/{} vortex objects, rows={after_rows})",
        started.elapsed().as_secs_f64(),
        settled.snapshot_id,
        before.data_files,
        settled.data_files,
        settled.input_files.saturating_sub(before.input_files),
        settled.output_files.saturating_sub(before.output_files),
        to_gib(storage.live_data_bytes()),
        storage.live_data_objects(),
        to_gib(storage.total_disk_bytes),
        storage.total_vortex_objects,
    );
    Ok(())
}

/// Bounded collection limits for ClickBench query results.
const fn query_limits() -> CollectedQueryLimits {
    CollectedQueryLimits {
        max_rows: 1_000_000,
        max_encoded_bytes: 256 * 1024 * 1024,
    }
}

/// Queries `SELECT COUNT(*) FROM bifrost.datasets.hits` and returns the count.
async fn count_hits_rows(bifrost: &Bifrost) -> Result<u64, String> {
    let request = BifrostQueryRequest {
        sql: format!("SELECT COUNT(*) FROM {HITS_TABLE}"),
        params: Vec::new(),
        deadline_ms: Some(QUERY_DEADLINE_MS),
    };
    let collected = bifrost
        .collect_bounded(&request, query_limits())
        .await
        .map_err(|error| format!("COUNT(*) on {HITS_TABLE}: {error}"))?;
    let batch = collected
        .batches
        .first()
        .ok_or_else(|| "COUNT(*) returned no batches".to_owned())?;
    let col = batch
        .column(0)
        .as_any()
        .downcast_ref::<arrow::array::Int64Array>()
        .ok_or_else(|| {
            format!(
                "COUNT(*) column had unexpected type {:?}",
                batch.column(0).data_type()
            )
        })?;
    u64::try_from(col.value(0)).map_err(|_| format!("negative COUNT(*): {}", col.value(0)))
}

/// Formats Arrow batches into a canonical `rows x cols` string matrix for `--verify`.
fn canonical_rows(batches: &[RecordBatch]) -> Result<Vec<Vec<String>>, String> {
    let mut rows = Vec::new();
    for batch in batches {
        let formatters: Vec<_> = batch
            .columns()
            .iter()
            .map(|col| {
                arrow::util::display::ArrayFormatter::try_new(
                    col.as_ref(),
                    &arrow::util::display::FormatOptions::default(),
                )
            })
            .collect::<Result<_, _>>()
            .map_err(|error| format!("build Arrow formatter: {error}"))?;
        for row in 0..batch.num_rows() {
            let mut cells = Vec::with_capacity(formatters.len());
            for fmt in &formatters {
                let mut cell = String::new();
                let _ = write!(&mut cell, "{}", fmt.value(row));
                cells.push(cell);
            }
            rows.push(cells);
        }
    }
    Ok(rows)
}

/// Aligns `SELECT *` columns (Q23) by column name when DataFusion's `hits` view
/// reorders `EventDate` to the end or Bifrost appends managed metadata columns.
fn align_rows_by_column_name(
    query_id: usize,
    bf_col_names: &[String],
    bf_rows: &[Vec<String>],
    df_col_names: &[String],
) -> Vec<Vec<String>> {
    if query_id != 23 || bf_col_names.is_empty() || bf_col_names == df_col_names {
        return bf_rows.to_vec();
    }
    let indices: Option<Vec<usize>> = df_col_names
        .iter()
        .map(|name| bf_col_names.iter().position(|c| c == name))
        .collect();
    let Some(indices) = indices else {
        return bf_rows.to_vec();
    };
    bf_rows
        .iter()
        .map(|row| {
            indices
                .iter()
                .map(|&idx| row.get(idx).cloned().unwrap_or_default())
                .collect()
        })
        .collect()
}

/// Queries local DataFusion for the exact `(UserID, SearchPhrase) -> COUNT(*)`
/// group counts of every `UserID` returned by Bifrost across all runs of Q17.
///
/// # Errors
///
/// Returns an error if the DataFusion reference query fails or a returned
/// `UserID` cannot be parsed as an integer.
async fn fetch_q17_reference_groups(
    ctx: &SessionContext,
    captured_runs: &[(usize, &[Vec<String>])],
) -> Result<std::collections::HashMap<(String, String), String>, String> {
    let mut user_ids = std::collections::BTreeSet::new();
    for (_, rows) in captured_runs {
        for row in *rows {
            if let Some(uid_str) = row.first() {
                let uid: i64 = uid_str
                    .parse()
                    .map_err(|error| format!("invalid Q17 UserID {uid_str:?}: {error}"))?;
                user_ids.insert(uid);
            }
        }
    }
    if user_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let in_list = user_ids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let ref_sql = format!(
        r#"SELECT "UserID", "SearchPhrase", COUNT(*) FROM hits WHERE "UserID" IN ({in_list}) GROUP BY "UserID", "SearchPhrase""#
    );
    let batches = ctx
        .sql(&ref_sql)
        .await
        .map_err(|error| format!("DataFusion plan Q17 reference: {error}"))?
        .collect()
        .await
        .map_err(|error| format!("DataFusion exec Q17 reference: {error}"))?;
    let rows = canonical_rows(&batches)?;
    let mut map = std::collections::HashMap::with_capacity(rows.len());
    for row in rows {
        if row.len() >= 3 {
            map.insert((row[0].clone(), row[1].clone()), row[2].clone());
        }
    }
    Ok(map)
}

/// Queries local DataFusion for all `(EventTime, SearchPhrase)` rows up to and
/// including the `expected_len`-th `EventTime` boundary for Q24.
///
/// # Errors
///
/// Returns an error if either DataFusion reference query fails or the boundary
/// `EventTime` cannot be parsed.
async fn fetch_q24_reference_boundary(
    ctx: &SessionContext,
    expected_len: usize,
) -> Result<Vec<(String, String)>, String> {
    if expected_len == 0 {
        return Ok(Vec::new());
    }
    let top_sql = format!(
        r#"SELECT "EventTime", "SearchPhrase" FROM hits WHERE "SearchPhrase" <> '' ORDER BY "EventTime" LIMIT {expected_len}"#
    );
    let top_batches = ctx
        .sql(&top_sql)
        .await
        .map_err(|error| format!("DataFusion plan Q24 boundary: {error}"))?
        .collect()
        .await
        .map_err(|error| format!("DataFusion exec Q24 boundary: {error}"))?;
    let top_rows = canonical_rows(&top_batches)?;
    let Some(boundary_str) = top_rows.last().and_then(|r| r.first()) else {
        return Ok(Vec::new());
    };
    let boundary: i64 = boundary_str
        .parse()
        .map_err(|error| format!("invalid Q24 boundary EventTime {boundary_str:?}: {error}"))?;
    let pool_sql = format!(
        r#"SELECT "EventTime", "SearchPhrase" FROM hits WHERE "SearchPhrase" <> '' AND "EventTime" <= {boundary} ORDER BY "EventTime""#
    );
    let pool_batches = ctx
        .sql(&pool_sql)
        .await
        .map_err(|error| format!("DataFusion plan Q24 pool: {error}"))?
        .collect()
        .await
        .map_err(|error| format!("DataFusion exec Q24 pool: {error}"))?;
    let pool_rows = canonical_rows(&pool_batches)?;
    Ok(pool_rows
        .into_iter()
        .filter(|r| r.len() >= 2)
        .map(|r| (r[0].clone(), r[1].clone()))
        .collect())
}

/// Queries local DataFusion for all rows matching any boundary sort-key value
/// in `boundary_keys` from `sql` with its trailing `LIMIT`/`OFFSET` clause
/// removed, so tied boundary rows returned by Bifrost can be checked against
/// the true reference boundary multiset.
///
/// # Errors
///
/// Returns an error if `sql` has no trailing `LIMIT` clause, the sort column is
/// absent from `df_batches`, or the DataFusion reference query fails.
async fn fetch_ordered_boundary_pool(
    ctx: &SessionContext,
    sql: &str,
    key_col: usize,
    df_batches: &[RecordBatch],
    boundary_keys: &[String],
) -> Result<Vec<Vec<String>>, String> {
    if boundary_keys.is_empty() {
        return Ok(Vec::new());
    }
    let Some(batch) = df_batches.first() else {
        return Ok(Vec::new());
    };
    let field = batch
        .schema()
        .fields()
        .get(key_col)
        .cloned()
        .ok_or_else(|| format!("boundary sort column index {key_col} out of range"))?;
    let upper = sql.to_ascii_uppercase();
    let limit_pos = upper
        .rfind(" LIMIT ")
        .ok_or_else(|| format!("ordered boundary query missing trailing LIMIT clause: {sql}"))?;
    let inner_sql = sql[..limit_pos].trim().trim_end_matches(';');
    let escaped_col = field.name().replace('"', "\"\"");
    let is_numeric = matches!(
        field.data_type(),
        arrow::datatypes::DataType::Int8
            | arrow::datatypes::DataType::Int16
            | arrow::datatypes::DataType::Int32
            | arrow::datatypes::DataType::Int64
            | arrow::datatypes::DataType::UInt8
            | arrow::datatypes::DataType::UInt16
            | arrow::datatypes::DataType::UInt32
            | arrow::datatypes::DataType::UInt64
            | arrow::datatypes::DataType::Float16
            | arrow::datatypes::DataType::Float32
            | arrow::datatypes::DataType::Float64
            | arrow::datatypes::DataType::Decimal128(_, _)
            | arrow::datatypes::DataType::Decimal256(_, _)
    );
    let mut predicates = Vec::with_capacity(boundary_keys.len());
    for key in boundary_keys {
        if key.is_empty() && is_numeric {
            predicates.push(format!(r#""{escaped_col}" IS NULL"#));
        } else if is_numeric {
            predicates.push(format!(r#""{escaped_col}" = {key}"#));
        } else {
            let escaped_val = key.replace('\'', "''");
            predicates.push(format!(r#""{escaped_col}" = '{escaped_val}'"#));
        }
    }
    let pool_sql = format!(
        "SELECT * FROM ({inner_sql}) AS _cb_ref WHERE {}",
        predicates.join(" OR ")
    );
    let batches = ctx
        .sql(&pool_sql)
        .await
        .map_err(|error| format!("DataFusion plan boundary pool: {error}"))?
        .collect()
        .await
        .map_err(|error| format!("DataFusion exec boundary pool: {error}"))?;
    canonical_rows(&batches)
}

/// Validates every captured run of a standard ClickBench query against
/// DataFusion's reference rows (and an optional boundary tie pool for ordered
/// `LIMIT`/`OFFSET` queries).
///
/// # Errors
///
/// Returns an error naming the failing run index when any cold or warm run
/// disagrees with `df_rows`.
fn verify_all_runs(
    query_id: usize,
    bf_col_names: &[String],
    df_col_names: &[String],
    run_rows: &[Option<Vec<Vec<String>>>],
    df_rows: &[Vec<String>],
    boundary_pool: Option<&[Vec<String>]>,
) -> Result<(), String> {
    for (run_idx, maybe_rows) in run_rows.iter().enumerate() {
        let Some(bifrost_rows) = maybe_rows else {
            continue;
        };
        let aligned = align_rows_by_column_name(query_id, bf_col_names, bifrost_rows, df_col_names);
        verify_query_rows(query_id, df_col_names, &aligned, df_rows, boundary_pool)
            .map_err(|err| format!("run {}: {err}", run_idx + 1))?;
    }
    Ok(())
}

/// Validates Q17 (`GROUP BY "UserID", "SearchPhrase" LIMIT 10`) by verifying
/// exact row count, distinct group keys, and exact group-count membership in
/// DataFusion's reference groups.
///
/// # Errors
///
/// Returns an error if row count differs, duplicate `(UserID, SearchPhrase)`
/// groups appear, or any returned group/count is absent from
/// `reference_groups`.
fn verify_q17_membership(
    bifrost_rows: &[Vec<String>],
    reference_groups: &std::collections::HashMap<(String, String), String>,
    expected_len: usize,
) -> Result<(), String> {
    if bifrost_rows.len() != expected_len {
        return Err(format!(
            "verification mismatch on Q17: Bifrost returned {} rows, expected {expected_len}",
            bifrost_rows.len()
        ));
    }
    let mut seen = std::collections::HashSet::with_capacity(bifrost_rows.len());
    for (idx, row) in bifrost_rows.iter().enumerate() {
        if row.len() != 3 {
            return Err(format!(
                "verification mismatch on Q17 row {idx}: expected 3 columns, got {}",
                row.len()
            ));
        }
        let key = (row[0].clone(), row[1].clone());
        if !seen.insert(key.clone()) {
            return Err(format!(
                "verification mismatch on Q17 row {idx}: duplicate group key {key:?}"
            ));
        }
        match reference_groups.get(&key) {
            Some(expected_count) if cells_match(&row[2], expected_count) => {}
            Some(expected_count) => {
                return Err(format!(
                    "verification mismatch on Q17 row {idx} key {key:?}: Bifrost count={:?}, DataFusion count={expected_count:?}",
                    row[2]
                ));
            }
            None => {
                return Err(format!(
                    "verification mismatch on Q17 row {idx}: group {key:?} does not exist in DataFusion reference"
                ));
            }
        }
    }
    Ok(())
}

/// Validates Q24 (`SELECT "SearchPhrase" ... ORDER BY "EventTime" LIMIT 10`)
/// against all `(EventTime, SearchPhrase)` rows up to the boundary `EventTime`.
///
/// Every non-boundary `EventTime` group must appear in exact `EventTime` order
/// (with arbitrary tie order within an equal `EventTime`), and any remaining
/// slots at the boundary `EventTime` must be drawn from the boundary multiset.
///
/// # Errors
///
/// Returns an error if row count differs, any non-boundary `EventTime` group
/// is out of order or missing, or any boundary value is fabricated.
fn verify_q24_ordered_boundary(
    bifrost_rows: &[Vec<String>],
    reference_timed_rows: &[(String, String)],
    expected_len: usize,
) -> Result<(), String> {
    if bifrost_rows.len() != expected_len {
        return Err(format!(
            "verification mismatch on Q24: Bifrost returned {} rows, expected {expected_len}",
            bifrost_rows.len()
        ));
    }
    if expected_len == 0 {
        return Ok(());
    }
    let Some((boundary_time, _)) = reference_timed_rows.last() else {
        return Err("Q24 reference boundary is empty for non-empty result".to_owned());
    };

    // Group reference rows by consecutive equal EventTime.
    let mut offset = 0_usize;
    let mut idx = 0_usize;
    while idx < reference_timed_rows.len() && offset < bifrost_rows.len() {
        let group_time = &reference_timed_rows[idx].0;
        let mut end = idx;
        while end < reference_timed_rows.len() && &reference_timed_rows[end].0 == group_time {
            end += 1;
        }
        let group_phrases: Vec<&str> = reference_timed_rows[idx..end]
            .iter()
            .map(|(_, phrase)| phrase.as_str())
            .collect();
        if group_time == boundary_time {
            let mut remaining: std::collections::HashMap<&str, usize> =
                std::collections::HashMap::new();
            for phrase in group_phrases {
                *remaining.entry(phrase).or_insert(0) += 1;
            }
            for (slot, row) in bifrost_rows[offset..].iter().enumerate() {
                let phrase = row.first().map_or("", String::as_str);
                match remaining.get_mut(phrase) {
                    Some(count) if *count > 0 => *count -= 1,
                    _ => {
                        return Err(format!(
                            "verification mismatch on Q24 boundary row {}: {phrase:?} is not in EventTime={boundary_time} candidate pool",
                            offset + slot
                        ));
                    }
                }
            }
            offset = bifrost_rows.len();
        } else {
            let group_len = group_phrases.len();
            if offset + group_len > bifrost_rows.len() {
                return Err(format!(
                    "verification mismatch on Q24: non-boundary EventTime={group_time} group exceeds limit"
                ));
            }
            let mut bf_group: Vec<&str> = bifrost_rows[offset..offset + group_len]
                .iter()
                .map(|r| r.first().map_or("", String::as_str))
                .collect();
            let mut ref_group = group_phrases;
            bf_group.sort_unstable();
            ref_group.sort_unstable();
            if bf_group != ref_group {
                return Err(format!(
                    "verification mismatch on Q24 EventTime={group_time} group: Bifrost={bf_group:?}, DataFusion={ref_group:?}"
                ));
            }
            offset += group_len;
        }
        idx = end;
    }
    if offset != bifrost_rows.len() {
        return Err(format!(
            "verification mismatch on Q24: only verified {offset} of {} rows",
            bifrost_rows.len()
        ));
    }
    Ok(())
}

/// Strictly compares Bifrost's query output against DataFusion's reference output.
///
/// - Uses exact equality for integers, strings, dates, and nulls, and `1e-9`
///   relative tolerance for floating-point values (`AVG`).
/// - For `Q26` (`ORDER BY "EventTime", "SearchPhrase" LIMIT 10`), the projected
///   column is the final tiebreaker, so exact row-for-row order is required.
/// - For ordered queries (`Q7..=Q16`, `Q18`, `Q21..=Q23`, `Q25`, `Q27`, `Q28`,
///   `Q30..=Q42`), ordering is verified **before** any multiset comparison: the
///   sort-key column sequence must match in exact order, and every non-boundary
///   equal-sort-key group must match as a multiset.
/// - For unordered non-`LIMIT` queries (`Q0..=Q6`, `Q19`, `Q20`, `Q29`), every
///   row and cell must match (as a multiset).
/// - `Q17` and `Q24` are validated separately via [`verify_q17_membership`] and
///   [`verify_q24_ordered_boundary`].
///
/// # Errors
///
/// Returns an error describing the first ordering, row-count, or cell mismatch.
fn verify_query_rows(
    query_id: usize,
    col_names: &[String],
    bifrost_rows: &[Vec<String>],
    df_rows: &[Vec<String>],
    boundary_pool: Option<&[Vec<String>]>,
) -> Result<(), String> {
    if bifrost_rows.len() != df_rows.len() {
        return Err(format!(
            "verification mismatch on Q{query_id}: Bifrost returned {} rows, DataFusion returned {} rows",
            bifrost_rows.len(),
            df_rows.len()
        ));
    }
    if bifrost_rows.is_empty() {
        return Ok(());
    }

    // Fast path: exact row-for-row match (with float tolerance).
    if bifrost_rows
        .iter()
        .zip(df_rows.iter())
        .all(|(bf, df)| row_cells_match(bf, df))
    {
        return Ok(());
    }

    // Q26 projects only SearchPhrase and orders by (EventTime, SearchPhrase),
    // making its output 100% deterministic in exact order.
    if query_id == 26 {
        return Err(format!(
            "verification mismatch on Q26 (deterministic order): Bifrost={bifrost_rows:?}, DataFusion={df_rows:?}"
        ));
    }

    // Check ordering BEFORE unordered multiset equality for every ordered query
    // so reversed or mis-ordered results are always rejected.
    if let Some((key_col, has_limit, has_offset)) = ordered_sort_key_column(query_id, col_names) {
        for (idx, (bf, df)) in bifrost_rows.iter().zip(df_rows.iter()).enumerate() {
            let bf_key = bf.get(key_col).map_or("", String::as_str);
            let df_key = df.get(key_col).map_or("", String::as_str);
            if !cells_match(bf_key, df_key) {
                return Err(format!(
                    "verification mismatch on Q{query_id} row {idx} sort key (col {key_col}): Bifrost={bf_key:?}, DataFusion={df_key:?}"
                ));
            }
        }
        let first_key = df_rows
            .first()
            .and_then(|r| r.get(key_col))
            .map_or("", String::as_str);
        let last_key = df_rows
            .last()
            .and_then(|r| r.get(key_col))
            .map_or("", String::as_str);
        // Validate every non-boundary equal-sort-key group as a multiset.
        let mut start = 0_usize;
        while start < df_rows.len() {
            let group_key = df_rows[start].get(key_col).map_or("", String::as_str);
            let mut end = start + 1;
            while end < df_rows.len()
                && cells_match(
                    df_rows[end].get(key_col).map_or("", String::as_str),
                    group_key,
                )
            {
                end += 1;
            }
            let is_top_boundary = has_offset && cells_match(group_key, first_key);
            let is_bottom_boundary = has_limit && cells_match(group_key, last_key);
            let group_matches = sorted_rows_match(&bifrost_rows[start..end], &df_rows[start..end]);
            if !group_matches {
                let valid_boundary_selection = (is_top_boundary || is_bottom_boundary)
                    && boundary_pool
                        .is_some_and(|pool| rows_are_submultiset(&bifrost_rows[start..end], pool));
                if !valid_boundary_selection {
                    return Err(format!(
                        "verification mismatch on Q{query_id} sort-key group {group_key:?}: Bifrost={:?}, DataFusion={:?}",
                        &bifrost_rows[start..end],
                        &df_rows[start..end]
                    ));
                }
            }
            start = end;
        }
        return Ok(());
    }

    // Unordered non-LIMIT queries may return rows in any order.
    if sorted_rows_match(bifrost_rows, df_rows) {
        return Ok(());
    }

    Err(format!(
        "verification mismatch on Q{query_id}: Bifrost={bifrost_rows:?}, DataFusion={df_rows:?}"
    ))
}

/// Returns `Some((sort_key_col_index, has_limit, has_offset))` for ordered
/// ClickBench queries whose sort key is projected in the output.
fn ordered_sort_key_column(query_id: usize, col_names: &[String]) -> Option<(usize, bool, bool)> {
    match query_id {
        7 => Some((1, false, false)),
        8 | 10 | 12 | 13 | 15 | 27 | 28 | 33 | 36 | 37 => Some((1, true, false)),
        9 | 11 | 14 | 16 | 21 | 30 | 31 | 32 | 34 => Some((2, true, false)),
        18 | 22 => Some((3, true, false)),
        23 => col_names
            .iter()
            .position(|name| name == "EventTime")
            .map(|idx| (idx, true, false)),
        25 => Some((0, true, false)),
        35 => Some((4, true, false)),
        38 => Some((1, true, true)),
        39 => Some((5, true, true)),
        40 | 41 => Some((2, true, true)),
        42 => Some((0, true, true)),
        _ => None,
    }
}

/// Compares two formatted cells with exact equality for non-floats and `1e-9`
/// relative tolerance for floating-point strings.
fn cells_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let is_float = |s: &str| s.contains('.') || s.contains('e') || s.contains('E');
    if is_float(a)
        && is_float(b)
        && let (Ok(fa), Ok(fb)) = (a.parse::<f64>(), b.parse::<f64>())
        && fa.is_finite()
        && fb.is_finite()
    {
        let scale = fa.abs().max(fb.abs()).max(1.0);
        return (fa - fb).abs() <= 1e-9 * scale;
    }
    false
}

/// Reports whether every row in `candidate` matches a distinct unused row in
/// `pool` (respecting floating-point tolerance via [`row_cells_match`]).
fn rows_are_submultiset(candidate: &[Vec<String>], pool: &[Vec<String>]) -> bool {
    let mut used = vec![false; pool.len()];
    for cand in candidate {
        let Some(pos) = pool
            .iter()
            .enumerate()
            .position(|(idx, ref_row)| !used[idx] && row_cells_match(cand, ref_row))
        else {
            return false;
        };
        used[pos] = true;
    }
    true
}

/// Reports whether two rows have identical length and every cell matches.
fn row_cells_match(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| cells_match(x, y))
}

/// Reports whether two row slices match as multisets (with `cells_match`).
fn sorted_rows_match(a: &[Vec<String>], b: &[Vec<String>]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut sa = a.to_vec();
    let mut sb = b.to_vec();
    sa.sort();
    sb.sort();
    sa.iter()
        .zip(sb.iter())
        .all(|(ra, rb)| row_cells_match(ra, rb))
}

/// Shared inputs for rendering ClickBench JSON and Markdown reports.
struct ReportContext<'a> {
    host: &'a Host,
    commit: &'a str,
    dirty: bool,
    config: &'a ClickBenchConfig,
    load: &'a LoadMetrics,
    timings: &'a [QueryTiming],
    profile_note: &'a ProfileNote,
    verified: bool,
    failures: &'a [String],
}

/// Locates the running Docker Postgres container serving `DATABASE_URL`.
fn postgres_container_id() -> Result<String, String> {
    let dsn = std::env::var("DATABASE_URL").map_err(|_| {
        "DATABASE_URL is not set; run via mise run benchmark:bifrost:clickbench".to_owned()
    })?;
    let parsed = url::Url::parse(&dsn).map_err(|error| format!("parse DATABASE_URL: {error}"))?;
    let port = parsed
        .port()
        .ok_or_else(|| "DATABASE_URL has no explicit port".to_owned())?;
    let output = std::process::Command::new("docker")
        .args([
            "ps",
            "--filter",
            &format!("publish={port}"),
            "--format",
            "{{.ID}}",
        ])
        .output()
        .map_err(|error| format!("run docker ps: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "docker ps failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let cid = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_owned();
    if cid.is_empty() {
        return Err(format!(
            "no running Docker Postgres container found publishing port {port}"
        ));
    }
    Ok(cid)
}

/// Dumps the current Postgres database and saves `state.json` into `state_dir`.
fn save_clickbench_state(
    state_dir: &Path,
    files: usize,
    load: &LoadMetrics,
    api_key: &SecretString,
) -> Result<(), String> {
    let cid = postgres_container_id()?;
    let dump_path = state_dir.join("postgres.dump");
    let output = std::process::Command::new("docker")
        .args([
            "exec",
            &cid,
            "pg_dump",
            "--username=wyrd_test_admin",
            "--dbname=wyrd",
            "--format=custom",
        ])
        .output()
        .map_err(|error| format!("run docker exec pg_dump: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "pg_dump failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    fs::write(&dump_path, &output.stdout)
        .map_err(|error| format!("write {}: {error}", dump_path.display()))?;

    let state = SavedClickBenchState {
        files,
        load: load.clone(),
        api_key: api_key.expose_secret().to_owned(),
    };
    let state_path = state_dir.join("state.json");
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&state)
            .map_err(|error| format!("serialize state.json: {error}"))?,
    )
    .map_err(|error| format!("write {}: {error}", state_path.display()))?;
    Ok(())
}

/// Restores `dump_path` into the fresh Postgres database via `docker exec pg_restore`.
fn restore_postgres_dump(dump_path: &Path) -> Result<(), String> {
    let cid = postgres_container_id()?;
    let dump_bytes =
        fs::read(dump_path).map_err(|error| format!("read {}: {error}", dump_path.display()))?;
    let mut child = std::process::Command::new("docker")
        .args([
            "exec",
            "-i",
            &cid,
            "pg_restore",
            "--username=wyrd_test_admin",
            "--dbname=wyrd",
            "--clean",
            "--if-exists",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("spawn docker exec pg_restore: {error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&dump_bytes)
            .map_err(|error| format!("pipe postgres.dump to pg_restore: {error}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("wait for pg_restore: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "pg_restore failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(())
}

/// Reads `state.json` from a `--keep-state` directory.
fn read_saved_state(state_dir: &Path) -> Result<SavedClickBenchState, String> {
    let state_path = state_dir.join("state.json");
    let raw = fs::read_to_string(&state_path)
        .map_err(|error| format!("read {}: {error}", state_path.display()))?;
    serde_json::from_str(&raw).map_err(|error| format!("parse {}: {error}", state_path.display()))
}

/// Reads the current git HEAD SHA and dirty status.
fn git_revision(root: &Path) -> Result<(String, bool), String> {
    let head = std::process::Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--short=10", "HEAD"])
        .output()
        .map_err(|error| format!("git rev-parse: {error}"))?;
    let commit = String::from_utf8_lossy(&head.stdout).trim().to_owned();
    let status = std::process::Command::new("git")
        .current_dir(root)
        .args(["status", "--porcelain"])
        .output()
        .map_err(|error| format!("git status: {error}"))?;
    let dirty = !status.stdout.is_empty();
    Ok((commit, dirty))
}

/// Converts bytes to GiB as `f64`.
fn to_gib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0 * 1024.0)
}

/// Merges server-reported portable `current_rss_bytes` and `peak_rss_bytes`
/// from settled [`WorkDiagnosticsReport`] records into each matching
/// [`QueryTiming`], keeping the monotonic maximum for `peak_rss_bytes`.
fn merge_work_diagnostics_rss(timings: &mut [QueryTiming], report: &WorkDiagnosticsReport) {
    let mut running_peak: Option<u64> = None;
    for timing in timings {
        let mut diag_current: Option<u64> = None;
        let mut diag_peak: Option<u64> = None;
        for rep in report
            .repetitions
            .iter()
            .filter(|r| r.query_id == timing.query_id)
        {
            if let Some(curr) = rep.counts.current_rss_bytes {
                diag_current = Some(curr);
            }
            if let Some(peak) = rep.counts.peak_rss_bytes {
                diag_peak = Some(diag_peak.map_or(peak, |prev| prev.max(peak)));
            }
        }
        if diag_current.is_some() || diag_peak.is_some() || running_peak.is_some() {
            let entry = timing.rss.get_or_insert_with(QueryRssMetrics::default);
            if diag_current.is_some() {
                entry.current_rss_bytes = diag_current;
            }
            for candidate in [entry.peak_rss_bytes, entry.current_rss_bytes, diag_peak]
                .into_iter()
                .flatten()
            {
                running_peak = Some(running_peak.map_or(candidate, |prev| prev.max(candidate)));
            }
            entry.peak_rss_bytes = running_peak;
        }
    }
}

/// Builds the ClickBench-compatible JSON result document.
fn build_result_json(ctx: &ReportContext<'_>) -> ClickBenchResultJson {
    let mut matrix: Vec<Vec<Option<f64>>> = vec![vec![None; ctx.config.runs]; TOTAL_QUERIES];
    let mut query_rss: Vec<Option<QueryRssMetrics>> = vec![None; TOTAL_QUERIES];
    let mut server_current_rss_bytes: Option<u64> = None;
    let mut server_peak_rss_bytes: Option<u64> = None;
    for timing in ctx.timings {
        if timing.query_id < TOTAL_QUERIES {
            matrix[timing.query_id].clone_from(&timing.run_secs);
            query_rss[timing.query_id] = timing.rss;
        }
        if let Some(rss) = timing.rss {
            if let Some(curr) = rss.current_rss_bytes {
                server_current_rss_bytes = Some(curr);
                server_peak_rss_bytes =
                    Some(server_peak_rss_bytes.map_or(curr, |prev| prev.max(curr)));
            }
            if let Some(peak) = rss.peak_rss_bytes {
                server_peak_rss_bytes =
                    Some(server_peak_rss_bytes.map_or(peak, |prev| prev.max(peak)));
            }
        }
    }

    let (pod_vcpus, pod_mem_bytes) = effective_server_pod_budget(ctx.host);
    ClickBenchResultJson {
        system: "Bifrost".to_owned(),
        date: Utc::now().format("%Y-%m-%d").to_string(),
        machine: ctx.host.describe(),
        cluster_size: 1,
        comment: format!(
            "Wyrd Bifrost ({} vCPU / {} GiB pod, {}, {}/{} partitions, {}, commit {}{})",
            pod_vcpus,
            pod_mem_bytes >> 30,
            ctx.load.storage_format,
            ctx.config.files,
            TOTAL_PARTITIONS,
            if ctx.config.tuned {
                "tuned: sorted + Bloom"
            } else {
                "default: unsorted"
            },
            ctx.commit,
            if ctx.dirty { "-dirty" } else { "" }
        ),
        tags: vec![
            "rust".to_owned(),
            "iceberg".to_owned(),
            ctx.load.storage_format.clone(),
            "datafusion".to_owned(),
        ],
        load_time: ctx.load.load_time_secs,
        data_size: ctx.load.total_disk_bytes,
        result: matrix,
        wyrd: WyrdMetadata {
            commit: ctx.commit.to_owned(),
            dirty: ctx.dirty,
            files: ctx.config.files,
            server_vcpus: pod_vcpus,
            server_memory_gib: pod_mem_bytes >> 30,
            rows_loaded: ctx.load.rows_loaded,
            rows_per_sec: ctx.load.rows_per_sec,
            live_data_bytes: ctx.load.data_size_bytes,
            published_objects: ctx.load.published_objects,
            live_vortex_bytes: ctx.load.live_vortex_bytes,
            live_vortex_objects: ctx.load.live_vortex_objects,
            live_parquet_bytes: ctx.load.live_parquet_bytes,
            live_parquet_objects: ctx.load.live_parquet_objects,
            total_disk_bytes: ctx.load.total_disk_bytes,
            total_vortex_bytes: ctx.load.total_vortex_bytes,
            total_vortex_objects: ctx.load.total_vortex_objects,
            verified: ctx.verified,
            tuned: ctx.config.tuned,
            profile_mode: ctx.config.profile.map(|m| format!("{m:?}").to_lowercase()),
            profile_notes: ctx.profile_note.notes.clone(),
            server_current_rss_bytes,
            server_peak_rss_bytes,
            query_rss,
            failures: ctx.failures.to_vec(),
        },
    }
}

/// Resolves the effective server `(vcpus, memory_bytes)` pod budget from the
/// same environment contract [`LocalServer`] applies on boot:
/// `WYRD_USE_NATIVE_RESOURCES=1` reports the host's native CPU and RAM;
/// otherwise explicit `WYRD_CPU_LIMIT` / `WYRD_MEMORY_LIMIT_BYTES` overrides
/// take precedence over the default `SERVER_VCPUS` / `SERVER_MEMORY_BYTES` pod.
fn effective_server_pod_budget(host: &Host) -> (usize, u64) {
    let use_native = std::env::var("WYRD_USE_NATIVE_RESOURCES")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if use_native {
        return (host.cpus, host.memory_bytes);
    }
    let vcpus = std::env::var("WYRD_CPU_LIMIT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(SERVER_VCPUS);
    let mem_bytes = std::env::var("WYRD_MEMORY_LIMIT_BYTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(SERVER_MEMORY_BYTES);
    (vcpus, mem_bytes)
}

/// Renders the human-readable Markdown summary table (`summary.md`).
fn render_summary_markdown(ctx: &ReportContext<'_>) -> String {
    render_summary_markdown_with_diagnostics(ctx, None)
}

/// Renders the human-readable Markdown summary table (`summary.md`), including
/// a `Work Diagnostics` section when CPU diagnostic profiling is active.
fn render_summary_markdown_with_diagnostics(
    ctx: &ReportContext<'_>,
    work_diagnostics: Option<&WorkDiagnosticsReport>,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# ClickBench — Wyrd Bifrost\n");
    let _ = writeln!(
        out,
        "- **Commit:** `{}`{}",
        ctx.commit,
        if ctx.dirty { " (dirty)" } else { "" }
    );
    let (pod_vcpus, pod_mem_bytes) = effective_server_pod_budget(ctx.host);
    let _ = writeln!(out, "- **Host:** {}", ctx.host.describe());
    let _ = writeln!(
        out,
        "- **Pod budget:** {} vCPU / {} GiB",
        pod_vcpus,
        pod_mem_bytes >> 30
    );
    let _ = writeln!(
        out,
        "- **Dataset:** {}/{} partitions (`{}` rows){}",
        ctx.config.files,
        TOTAL_PARTITIONS,
        ctx.load.rows_loaded,
        if ctx.config.tuned {
            " — **tuned** (`Balanced` Vortex / `LZ4_RAW` Parquet, sorted by `CounterID, EventDate, UserID, EventTime`, Bloom filters)"
        } else {
            ""
        }
    );
    let _ = writeln!(
        out,
        "- **Load time:** {:.2} s ({:.0} rows/s)",
        ctx.load.load_time_secs, ctx.load.rows_per_sec
    );
    let _ = writeln!(
        out,
        "- **Live {} size:** {:.2} GiB ({} objects; live Vortex: {:.2} GiB / {} objects, live Parquet: {:.2} GiB / {} objects)",
        ctx.load.storage_format,
        to_gib(ctx.load.data_size_bytes),
        ctx.load.published_objects,
        to_gib(ctx.load.live_vortex_bytes),
        ctx.load.live_vortex_objects,
        to_gib(ctx.load.live_parquet_bytes),
        ctx.load.live_parquet_objects,
    );
    let _ = writeln!(
        out,
        "- **Total disk footprint:** {:.2} GiB (total Vortex on disk: {:.2} GiB / {} objects)",
        to_gib(ctx.load.total_disk_bytes),
        to_gib(ctx.load.total_vortex_bytes),
        ctx.load.total_vortex_objects,
    );
    let _ = writeln!(
        out,
        "- **Runs per query:** {} (1 cold + {} hot)",
        ctx.config.runs,
        ctx.config.runs.saturating_sub(1)
    );
    let _ = writeln!(out, "- **DataFusion verified:** {}", ctx.verified);
    if let Some(mode) = ctx.config.profile {
        let _ = writeln!(out, "- **Profile mode:** `{mode:?}` (diagnostic)");
    }
    let _ = writeln!(out);

    let _ = writeln!(
        out,
        "| Query | Rows | Cold (ms) | Hot 1 (ms) | Hot 2 (ms) | Best Hot (ms) | Status |"
    );
    let _ = writeln!(out, "|---|---:|---:|---:|---:|---:|---|");

    let mut cold_sum = 0.0_f64;
    let mut hot_sum = 0.0_f64;
    let mut cold_log_sum = 0.0_f64;
    let mut hot_log_sum = 0.0_f64;
    let mut cold_ok = 0_usize;
    let mut hot_ok = 0_usize;

    for t in ctx.timings {
        let rows = t.rows.map_or_else(|| "-".to_owned(), |r| r.to_string());
        let fmt_ms = |opt: Option<f64>| {
            opt.map_or_else(|| "-".to_owned(), |s| format!("{:.1}", s * 1_000.0))
        };
        let cold = t.cold_secs();
        let hot1 = t.run_secs.get(1).copied().flatten();
        let hot2 = t.run_secs.get(2).copied().flatten();
        let best_hot = t.best_hot_secs();
        if let Some(c) = cold {
            cold_sum += c;
            cold_log_sum += c.max(1e-6).ln();
            cold_ok += 1;
        }
        if let Some(h) = best_hot {
            hot_sum += h;
            hot_log_sum += h.max(1e-6).ln();
            hot_ok += 1;
        }
        let status = t
            .error
            .as_ref()
            .map_or_else(|| "OK".to_owned(), |e| format!("ERR: {e}"));
        let _ = writeln!(
            out,
            "| Q{:02} | {} | {} | {} | {} | {} | {} |",
            t.query_id,
            rows,
            fmt_ms(cold),
            fmt_ms(hot1),
            fmt_ms(hot2),
            fmt_ms(best_hot),
            status
        );
    }

    let _ = writeln!(out);
    if cold_ok > 0 {
        let cold_geomean_ms = (cold_log_sum / cold_ok as f64).exp() * 1_000.0;
        let _ = writeln!(
            out,
            "- **Cold total ({cold_ok}/{}):** {:.2} s (geomean: {cold_geomean_ms:.1} ms)",
            ctx.timings.len(),
            cold_sum
        );
    }
    if hot_ok > 0 {
        let hot_geomean_ms = (hot_log_sum / hot_ok as f64).exp() * 1_000.0;
        let _ = writeln!(
            out,
            "- **Best-hot total ({hot_ok}/{}):** {:.2} s (geomean: {hot_geomean_ms:.1} ms)",
            ctx.timings.len(),
            hot_sum
        );
    }
    if !ctx.profile_note.notes.is_empty() {
        let _ = writeln!(out, "\n### Profile Notes");
        for note in &ctx.profile_note.notes {
            let _ = writeln!(out, "- {note}");
        }
    }
    if ctx.config.work_diagnostics_enabled() {
        out.push_str(&render_work_diagnostics_markdown(work_diagnostics));
    }
    out
}

/// Renders a concise per-query console diagnostics table when `--diagnostics`
/// is passed, pairing each query's best latency with its substrate counters
/// and per-stage millisecond timings.
#[must_use]
fn render_diagnostics_console_table(
    timings: &[QueryTiming],
    report: &WorkDiagnosticsReport,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "\n### Query Substrate Diagnostics");
    let _ = writeln!(
        out,
        "| Query | Best (ms) | Scans | Files | Segments | Bytes | Hashes | DictMat | Sched (ms) | Decode (ms) | Ingest (ms) | Merge (ms) |"
    );
    let _ = writeln!(
        out,
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    );
    for timing in timings {
        let best_ms = timing
            .best_hot_secs()
            .or_else(|| timing.cold_secs())
            .map_or_else(|| "-".to_owned(), |s| format!("{:.1}", s * 1_000.0));
        let rep = timing
            .best_run_idx()
            .and_then(|run_idx| report.repetition_for_query(timing.query_id, run_idx));
        if let Some(rep) = rep
            && matches!(
                rep.status,
                EvidenceStatus::Complete | EvidenceStatus::Partial
            )
        {
            let c = &rep.counts;
            let _ = writeln!(
                out,
                "| Q{:02} | {} | {} | {} | {} | {} | {} | {} | {:.2} | {:.2} | {:.2} | {:.2} |",
                timing.query_id,
                best_ms,
                c.scans_built,
                c.files_opened,
                c.segments_scanned,
                c.bytes_read,
                c.hashes_computed,
                c.dict_slices_materialized,
                c.scan_schedule_ns as f64 / 1_000_000.0,
                c.decode_ns as f64 / 1_000_000.0,
                c.ingest_ns as f64 / 1_000_000.0,
                c.merge_ns as f64 / 1_000_000.0,
            );
        } else {
            let _ = writeln!(
                out,
                "| Q{:02} | {} | - | - | - | - | - | - | - | - | - | - |",
                timing.query_id, best_ms
            );
        }
    }
    out
}

#[cfg(test)]
#[path = "work_diagnostics_tests.rs"]
mod work_diagnostics_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{BinaryArray, Int16Array, Int64Array, UInt16Array};

    #[test]
    fn bundled_fixture_has_all_43_queries_targeting_hits() {
        let queries = bundled_queries().expect("43 queries load");
        assert_eq!(queries.len(), 43);
        for (idx, sql) in queries.iter().enumerate() {
            assert!(
                sql.contains("FROM hits"),
                "Q{idx} should reference `FROM hits`: {sql}"
            );
            let rewritten = rewrite_hits_sql(sql);
            assert!(
                rewritten.contains("FROM bifrost.datasets.hits"),
                "Q{idx} rewrite failed: {rewritten}"
            );
        }
    }

    #[test]
    fn schema_normalization_converts_clickbench_types_for_iceberg() {
        let raw = Schema::new(vec![
            Field::new("WatchID", DataType::Int64, false),
            Field::new("EventDate", DataType::UInt16, false),
            Field::new("AdvEngineID", DataType::Int16, false),
            Field::new("URL", DataType::Binary, false),
        ]);
        let normalized = Arc::new(normalize_hits_schema(&raw));
        assert_eq!(normalized.field(0).data_type(), &DataType::Int64);
        assert_eq!(normalized.field(1).data_type(), &DataType::Date32);
        assert_eq!(normalized.field(2).data_type(), &DataType::Int32);
        assert_eq!(normalized.field(3).data_type(), &DataType::Utf8);

        let batch = RecordBatch::try_new(
            Arc::new(raw),
            vec![
                Arc::new(Int64Array::from(vec![1_i64, 2])),
                Arc::new(UInt16Array::from(vec![15_887_u16, 15_888])),
                Arc::new(Int16Array::from(vec![0_i16, 7])),
                Arc::new(BinaryArray::from_vec(vec![
                    b"https://example.com",
                    b"bad\xffutf8",
                ])),
            ],
        )
        .expect("raw batch builds");

        let out = normalize_hits_batch(&batch, &normalized).expect("batch normalizes");
        assert_eq!(out.num_rows(), 2);
        let urls = out
            .column(3)
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
            .expect("URL is Utf8");
        assert_eq!(urls.value(0), "https://example.com");
        assert!(urls.value(1).starts_with("bad"));
    }

    #[test]
    fn parse_args_supports_flags_and_rejects_invalid_values() {
        let args: Vec<String> = [
            "--files",
            "1",
            "--queries",
            "0,Q20,q42",
            "--runs",
            "2",
            "--verify",
            "--profile",
            "cpu",
            "--allow-dirty",
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
        let runner = ClickBenchRunner::parse_args(&args, Path::new(".")).expect("args parse");
        assert_eq!(runner.config.files, 1);
        assert_eq!(runner.config.queries, Some(vec![0, 20, 42]));
        assert_eq!(runner.config.runs, 2);
        assert!(runner.config.verify);
        assert_eq!(runner.config.profile, Some(ProfileMode::Cpu));
        assert!(runner.config.allow_dirty);

        let bad_files = vec!["--files".to_owned(), "0".to_owned()];
        assert!(ClickBenchRunner::parse_args(&bad_files, Path::new(".")).is_err());

        let bad_query = vec!["--queries".to_owned(), "43".to_owned()];
        assert!(ClickBenchRunner::parse_args(&bad_query, Path::new(".")).is_err());

        let load_only_ok: Vec<String> = ["--keep-state", "/tmp/cb-state", "--load-only"]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        let load_only_runner =
            ClickBenchRunner::parse_args(&load_only_ok, Path::new(".")).expect("load-only parses");
        assert_eq!(
            load_only_runner.config.run_mode,
            ClickBenchRunMode::LoadOnly
        );
        assert_eq!(
            load_only_runner.config.keep_state,
            Some(PathBuf::from("/tmp/cb-state"))
        );

        let load_only_without_keep = vec!["--load-only".to_owned()];
        assert!(ClickBenchRunner::parse_args(&load_only_without_keep, Path::new(".")).is_err());

        let load_only_with_reuse: Vec<String> = ["--reuse-state", "/tmp/cb-state", "--load-only"]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(
            ClickBenchRunner::parse_args(&load_only_with_reuse, Path::new(".")).err(),
            Some("--load-only and --reuse-state cannot be used together".to_owned())
        );
    }

    #[test]
    fn verify_query_rows_fails_on_value_mismatch_and_handles_float_and_limit_ties() {
        let r = |vals: &[&str]| -> Vec<String> { vals.iter().map(|s| (*s).to_owned()).collect() };

        // Exact scalar mismatch hard-fails.
        assert!(verify_query_rows(0, &[], &[r(&["100"])], &[r(&["101"])], None).is_err());

        // Float AVG within 1e-9 passes; larger drift hard-fails.
        assert!(
            verify_query_rows(
                3,
                &[],
                &[r(&["1234567890.1234567"])],
                &[r(&["1234567890.1234569"])],
                None,
            )
            .is_ok()
        );
        assert!(verify_query_rows(3, &[], &[r(&["100.0"])], &[r(&["100.5"])], None).is_err());

        // ORDER BY c DESC LIMIT tie at boundary: valid selection from the
        // reference boundary pool passes, while fabricated non-sort-key cells
        // or excess duplicates fail.
        let bf = vec![r(&["1", "10", "50"]), r(&["2", "20", "5"])];
        let df = vec![r(&["1", "10", "50"]), r(&["9", "99", "5"])];
        let boundary_pool = vec![r(&["9", "99", "5"]), r(&["2", "20", "5"])];
        assert!(verify_query_rows(30, &[], &bf, &df, Some(&boundary_pool)).is_ok());
        assert!(
            verify_query_rows(30, &[], &bf, &df, None).is_err(),
            "boundary mismatch without reference pool must fail"
        );
        let fabricated_boundary = vec![r(&["1", "10", "50"]), r(&["999", "fabricated", "5"])];
        assert!(
            verify_query_rows(30, &[], &fabricated_boundary, &df, Some(&boundary_pool)).is_err(),
            "fabricated non-sort-key cells at LIMIT boundary must fail"
        );
        let dup_bf = vec![r(&["2", "20", "5"]), r(&["2", "20", "5"])];
        let dup_df = vec![r(&["9", "99", "5"]), r(&["2", "20", "5"])];
        assert!(
            verify_query_rows(30, &[], &dup_bf, &dup_df, Some(&boundary_pool)).is_err(),
            "duplicate boundary row exceeding pool multiplicity must fail"
        );

        // Wrong sort key value hard-fails.
        let bad_key = vec![r(&["1", "10", "50"]), r(&["9", "99", "4"])];
        assert!(verify_query_rows(30, &[], &bf, &bad_key, Some(&boundary_pool)).is_err());

        // Wrong non-tied prefix row hard-fails.
        let bad_prefix = vec![r(&["1", "999", "50"]), r(&["2", "20", "5"])];
        assert!(verify_query_rows(30, &[], &bf, &bad_prefix, Some(&boundary_pool)).is_err());

        // Reversed ordered results MUST be rejected even when the
        // unordered multiset matches (checked before multiset comparison).
        let ordered_df = vec![r(&["1", "10", "50"]), r(&["2", "20", "5"])];
        let reversed_bf = vec![r(&["2", "20", "5"]), r(&["1", "10", "50"])];
        assert!(
            verify_query_rows(30, &[], &reversed_bf, &ordered_df, None).is_err(),
            "reversed ORDER BY ... LIMIT result must fail"
        );
        let q7_df = vec![r(&["2", "500"]), r(&["3", "100"])];
        let q7_reversed = vec![r(&["3", "100"]), r(&["2", "500"])];
        assert!(
            verify_query_rows(7, &[], &q7_reversed, &q7_df, None).is_err(),
            "reversed Q7 (ORDER BY without LIMIT) must fail"
        );

        // Fabricated or reordered Q26 values MUST be rejected.
        let q26_df = vec![r(&["alpha"]), r(&["beta"])];
        let q26_fabricated = vec![r(&["fabricated_1"]), r(&["fabricated_2"])];
        assert!(
            verify_query_rows(26, &[], &q26_fabricated, &q26_df, None).is_err(),
            "fabricated Q26 values must fail"
        );
        let q26_reversed = vec![r(&["beta"]), r(&["alpha"])];
        assert!(
            verify_query_rows(26, &[], &q26_reversed, &q26_df, None).is_err(),
            "reordered Q26 values must fail"
        );
        assert!(verify_query_rows(26, &[], &q26_df, &q26_df, None).is_ok());

        // Changed warm-run values with unchanged row counts MUST fail.
        let runs = vec![
            Some(vec![r(&["42"])]),
            Some(vec![r(&["99"])]),
            Some(vec![r(&["42"])]),
        ];
        let err = verify_all_runs(0, &[], &[], &runs, &[r(&["42"])], None)
            .expect_err("corrupted warm run 2 must fail verification");
        assert!(
            err.contains("run 2"),
            "error should identify failing warm run: {err}"
        );
    }

    /// Q17 membership and Q24 ordered-boundary verification
    /// accept valid nondeterministic selections and reject fabricated values,
    /// wrong counts, duplicates, and out-of-order groups.
    #[test]
    fn verify_q17_and_q24_reject_fabricated_and_out_of_order_values() {
        let r = |vals: &[&str]| -> Vec<String> { vals.iter().map(|s| (*s).to_owned()).collect() };

        // Q17: valid distinct groups with exact counts pass.
        let ref_groups = std::collections::HashMap::from([
            (("10".to_owned(), "cat".to_owned()), "3".to_owned()),
            (("20".to_owned(), "dog".to_owned()), "5".to_owned()),
        ]);
        assert!(
            verify_q17_membership(
                &[r(&["10", "cat", "3"]), r(&["20", "dog", "5"])],
                &ref_groups,
                2
            )
            .is_ok()
        );
        // Fabricated group fails.
        assert!(
            verify_q17_membership(
                &[r(&["10", "cat", "3"]), r(&["99", "fake", "1"])],
                &ref_groups,
                2
            )
            .is_err()
        );
        // Wrong aggregate count fails.
        assert!(
            verify_q17_membership(
                &[r(&["10", "cat", "4"]), r(&["20", "dog", "5"])],
                &ref_groups,
                2
            )
            .is_err()
        );
        // Duplicate group fails.
        assert!(
            verify_q17_membership(
                &[r(&["10", "cat", "3"]), r(&["10", "cat", "3"])],
                &ref_groups,
                2
            )
            .is_err()
        );

        // Q24: EventTime=100 has ("a"), EventTime=200 (boundary) has ("b", "c").
        let ref_timed = vec![
            ("100".to_owned(), "a".to_owned()),
            ("200".to_owned(), "b".to_owned()),
            ("200".to_owned(), "c".to_owned()),
        ];
        assert!(verify_q24_ordered_boundary(&[r(&["a"]), r(&["c"])], &ref_timed, 2).is_ok());
        // Fabricated boundary value fails.
        assert!(verify_q24_ordered_boundary(&[r(&["a"]), r(&["fake"])], &ref_timed, 2).is_err());
        // Reversed EventTime order fails.
        assert!(verify_q24_ordered_boundary(&[r(&["b"]), r(&["a"])], &ref_timed, 2).is_err());
    }

    /// Forge compaction settlement requires `small_files` task
    /// completion, zero active tasks, snapshot advancement, and rewritten
    /// file evidence rather than any arbitrary snapshot ID change.
    #[test]
    fn evaluate_compaction_progress_requires_intended_forge_task_completion() {
        let before = CompactionObservation {
            snapshot_id: Some(10),
            data_files: Some(8),
            succeeded_tasks: 0,
            failed_tasks: 0,
            active_tasks: 0,
            input_files: 0,
            output_files: 0,
        };

        // Snapshot changed alone (e.g., unrelated commit) without small_files completion -> NOT settled.
        let spurious_snapshot = CompactionObservation {
            snapshot_id: Some(11),
            ..before.clone()
        };
        assert!(!evaluate_compaction_progress(&before, &spurious_snapshot).expect("not error"));

        // Task still active -> NOT settled.
        let in_flight = CompactionObservation {
            snapshot_id: Some(11),
            data_files: Some(2),
            succeeded_tasks: 1,
            active_tasks: 1,
            input_files: 8,
            output_files: 2,
            ..before.clone()
        };
        assert!(!evaluate_compaction_progress(&before, &in_flight).expect("not error"));

        // Task failed with no active/succeeded tasks -> hard error.
        let failed = CompactionObservation {
            failed_tasks: 1,
            ..before.clone()
        };
        assert!(evaluate_compaction_progress(&before, &failed).is_err());

        // Intended small_files task succeeded, active == 0, snapshot changed,
        // input/output files advanced, and active data files compacted -> settled.
        let settled = CompactionObservation {
            snapshot_id: Some(11),
            data_files: Some(2),
            succeeded_tasks: 1,
            failed_tasks: 0,
            active_tasks: 0,
            input_files: 8,
            output_files: 2,
        };
        assert!(evaluate_compaction_progress(&before, &settled).expect("settled"));
    }

    /// Without Iceberg metadata on disk, `measure_published_storage` falls back
    /// to summing `.vortex` and `.parquet` files directly while still reporting
    /// total on-disk bytes including non-data files.
    #[test]
    fn measure_published_storage_counts_vortex_and_parquet_objects() {
        let root = tempfile::tempdir().expect("tempdir");
        let nested = root.path().join("tenant/hits/data");
        fs::create_dir_all(&nested).expect("create nested dir");
        fs::write(nested.join("part-000.vortex"), vec![1_u8; 512]).expect("write vortex 1");
        fs::write(nested.join("part-001.vortex"), vec![2_u8; 256]).expect("write vortex 2");
        fs::write(nested.join("manifest.avro"), vec![3_u8; 1024]).expect("write metadata");

        let vortex_only = measure_published_storage(root.path()).expect("measure vortex");
        assert_eq!(vortex_only.live_data_bytes(), 768);
        assert_eq!(vortex_only.live_data_objects(), 2);
        assert_eq!(vortex_only.live_vortex_bytes, 768);
        assert_eq!(vortex_only.live_vortex_objects, 2);
        assert_eq!(vortex_only.total_vortex_bytes, 768);
        assert_eq!(vortex_only.total_vortex_objects, 2);
        assert_eq!(vortex_only.total_disk_bytes, 768 + 1024);
        assert_eq!(vortex_only.format, "vortex");

        fs::write(nested.join("part-002.parquet"), vec![4_u8; 128]).expect("write parquet");
        let mixed = measure_published_storage(root.path()).expect("measure mixed");
        assert_eq!(mixed.live_data_bytes(), 896);
        assert_eq!(mixed.live_data_objects(), 3);
        assert_eq!(mixed.total_disk_bytes, 896 + 1024);
        assert_eq!(mixed.format, "mixed");
    }

    /// `measure_published_storage` parses the latest Iceberg metadata JSON and
    /// its current snapshot's Avro manifest list / manifests so that only
    /// `ADDED` and `EXISTING` (`status != 2`) data files are counted as live,
    /// while `DELETED` manifest entries and unreferenced superseded `.vortex`
    /// files on disk remain visible in `total_disk_bytes` and
    /// `total_vortex_objects`.
    #[tokio::test]
    async fn measure_published_storage_separates_live_snapshot_files_from_dead_disk_files() {
        use iceberg::io::FileIO;
        use iceberg::spec::{
            DataContentType, DataFileBuilder, DataFileFormat, FormatVersion, ManifestListWriter,
            ManifestWriterBuilder, NestedField, Operation, PartitionSpec, PrimitiveType, Schema,
            Snapshot, Summary, TableMetadataBuilder, Type, UnboundPartitionSpec,
        };

        let root = tempfile::tempdir().expect("tempdir");
        let table_dir = root.path().join("tenant-1/datasets/hits");
        let data_dir = table_dir.join("data");
        let metadata_dir = table_dir.join("metadata");
        fs::create_dir_all(&data_dir).expect("create data dir");
        fs::create_dir_all(&metadata_dir).expect("create metadata dir");

        // Write two live compacted Vortex files and two dead superseded Scribe Vortex files on disk.
        let live_added_path = data_dir.join("compacted-0.vortex");
        let live_existing_path = data_dir.join("compacted-1.vortex");
        let deleted_scribe_path = data_dir.join("scribe-deleted.vortex");
        let orphan_scribe_path = data_dir.join("scribe-superseded.vortex");
        fs::write(&live_added_path, vec![1_u8; 1000]).expect("write live added");
        fs::write(&live_existing_path, vec![2_u8; 2000]).expect("write live existing");
        fs::write(&deleted_scribe_path, vec![3_u8; 4000]).expect("write deleted scribe");
        fs::write(&orphan_scribe_path, vec![4_u8; 8000]).expect("write orphan scribe");

        let file_io = FileIO::new_with_fs();
        let schema = Arc::new(
            Schema::builder()
                .with_schema_id(0)
                .with_fields(vec![
                    NestedField::required(1, "id", Type::Primitive(PrimitiveType::Long)).into(),
                ])
                .build()
                .expect("build schema"),
        );
        let partition_spec = PartitionSpec::builder(Arc::clone(&schema))
            .with_spec_id(0)
            .build()
            .expect("build partition spec");

        let build_file = |path: &Path, size: u64| {
            DataFileBuilder::default()
                .content(DataContentType::Data)
                .file_path(format!("file://{}", path.display()))
                .file_format(DataFileFormat::Parquet)
                .file_size_in_bytes(size)
                .record_count(10)
                .partition_spec_id(0)
                .partition(iceberg::spec::Struct::empty())
                .build()
                .expect("build data file")
        };

        // Write an Avro data manifest with 1 ADDED, 1 EXISTING, and 1 DELETED (status=2) entry.
        let manifest_path = metadata_dir.join("snap-2-manifest.avro");
        let manifest_uri = format!("file://{}", manifest_path.display());
        let output = file_io
            .new_output(&manifest_uri)
            .expect("manifest output file");
        let mut manifest_writer = ManifestWriterBuilder::new(
            output,
            Some(2),
            Arc::clone(&schema),
            partition_spec.clone(),
        )
        .build_v2_data();
        manifest_writer
            .add_file(build_file(&live_added_path, 1000), 2)
            .expect("add live added");
        manifest_writer
            .add_existing_file(build_file(&live_existing_path, 2000), 1, 1, Some(1))
            .expect("add live existing");
        manifest_writer
            .add_delete_file(build_file(&deleted_scribe_path, 4000), 1, Some(1))
            .expect("add deleted");
        let manifest_file = manifest_writer
            .write_manifest_file()
            .await
            .expect("write manifest");

        // Write the Avro manifest list referencing that manifest.
        let manifest_list_path = metadata_dir.join("snap-2-list.avro");
        let manifest_list_uri = format!("file://{}", manifest_list_path.display());
        let list_output = file_io
            .new_output(&manifest_list_uri)
            .expect("manifest list output");
        let mut list_writer = ManifestListWriter::v2(
            list_output.writer().await.expect("open list writer"),
            2,
            Some(1),
            2,
        );
        list_writer
            .add_manifests(vec![manifest_file].into_iter())
            .expect("add manifests");
        list_writer.close().await.expect("close manifest list");

        // Write an older v1 metadata JSON (should be ignored in favor of v2) and latest v2 metadata JSON.
        let table_location = format!("file://{}", table_dir.display());
        let base_meta = TableMetadataBuilder::new(
            (*schema).clone(),
            UnboundPartitionSpec::builder().with_spec_id(0).build(),
            iceberg::spec::SortOrder::unsorted_order(),
            table_location,
            FormatVersion::V2,
            std::collections::HashMap::new(),
        )
        .expect("init metadata builder")
        .build()
        .expect("build base metadata")
        .metadata;

        let v1_path = metadata_dir.join("1-old.metadata.json");
        fs::write(
            &v1_path,
            serde_json::to_vec(&base_meta).expect("serialize v1"),
        )
        .expect("write v1 metadata");

        let snap2 = Snapshot::builder()
            .with_snapshot_id(2)
            .with_sequence_number(2)
            .with_timestamp_ms(base_meta.last_updated_ms() + 1_000)
            .with_manifest_list(manifest_list_uri)
            .with_summary(Summary {
                operation: Operation::Replace,
                additional_properties: std::collections::HashMap::new(),
            })
            .with_schema_id(0)
            .build();
        let v2_meta = TableMetadataBuilder::new_from_metadata(base_meta, None)
            .set_branch_snapshot(snap2, "main")
            .expect("set branch snapshot")
            .build()
            .expect("build v2 metadata")
            .metadata;
        let v2_path = metadata_dir.join("2-latest.metadata.json");
        fs::write(
            &v2_path,
            serde_json::to_vec(&v2_meta).expect("serialize v2"),
        )
        .expect("write v2 metadata");

        let measured = measure_published_storage(root.path()).expect("measure storage");
        assert_eq!(measured.live_vortex_bytes, 3000);
        assert_eq!(measured.live_vortex_objects, 2);
        assert_eq!(measured.live_data_bytes(), 3000);
        assert_eq!(measured.live_data_objects(), 2);
        assert_eq!(measured.total_vortex_bytes, 15_000);
        assert_eq!(measured.total_vortex_objects, 4);
        assert!(
            measured.total_disk_bytes > 15_000,
            "total_disk_bytes must include metadata and Avro files in addition to Vortex files"
        );
        assert_eq!(measured.format, "vortex");
    }

    /// `build_result_json` and `render_summary_markdown` expose both live
    /// snapshot size and total on-disk footprint so un-GC'd bloat is never
    /// hidden, while ClickBench's top-level `data_size` reports
    /// `total_disk_bytes` (matching `du -sb`) and `wyrd.live_data_bytes`
    /// preserves live snapshot bytes.
    #[test]
    fn result_json_and_summary_report_live_and_total_disk_footprint() {
        let load = LoadMetrics {
            load_time_secs: 42.5,
            rows_loaded: 1_000_000,
            rows_per_sec: 23_529.4,
            data_size_bytes: 12 * (1 << 30),
            published_objects: 6,
            live_vortex_bytes: 12 * (1 << 30),
            live_vortex_objects: 6,
            live_parquet_bytes: 0,
            live_parquet_objects: 0,
            total_disk_bytes: 23 * (1 << 30),
            total_vortex_bytes: 22 * (1 << 30),
            total_vortex_objects: 235,
            storage_format: "vortex".to_owned(),
        };
        let config = ClickBenchConfig {
            files: 100,
            queries: None,
            runs: 3,
            data_dir: PathBuf::from("/tmp/hits"),
            keep_state: None,
            reuse_state: None,
            run_mode: ClickBenchRunMode::Full,
            verify: true,
            tuned: true,
            allow_dirty: false,
            profile: None,
            diagnostics: WorkDiagnosticsMode::Disabled,
        };
        let host = Host {
            cpu_model: "Test CPU".to_owned(),
            cpus: 16,
            memory_bytes: 32 * (1 << 30),
            os: "Linux",
            os_version: "6.0".to_owned(),
            arch: "x86_64",
        };
        let profile_note = ProfileNote::default();
        let ctx = ReportContext {
            config: &config,
            commit: "deadbeef",
            dirty: false,
            host: &host,
            load: &load,
            timings: &[],
            verified: true,
            profile_note: &profile_note,
            failures: &[],
        };

        let result = build_result_json(&ctx);
        assert_eq!(result.data_size, 23 * (1 << 30));
        assert_eq!(result.wyrd.live_data_bytes, 12 * (1 << 30));
        assert_eq!(result.wyrd.live_vortex_bytes, 12 * (1 << 30));
        assert_eq!(result.wyrd.live_vortex_objects, 6);
        assert_eq!(result.wyrd.live_parquet_bytes, 0);
        assert_eq!(result.wyrd.live_parquet_objects, 0);
        assert_eq!(result.wyrd.total_disk_bytes, 23 * (1 << 30));
        assert_eq!(result.wyrd.total_vortex_bytes, 22 * (1 << 30));
        assert_eq!(result.wyrd.total_vortex_objects, 235);

        let md = render_summary_markdown(&ctx);
        assert!(md.contains("Live vortex size:"));
        assert!(md.contains("12.00 GiB (6 objects"));
        assert!(md.contains("live Parquet: 0.00 GiB / 0 objects"));
        assert!(md.contains("Total disk footprint:"));
        assert!(md.contains("23.00 GiB"));
        assert!(md.contains("235 objects"));
    }

    /// Normal (un-tuned, non-heap-profiled) ClickBench runs must not set
    /// `WYRD_METRICS_BENCHMARK_SNAPSHOT` so official runs work with a vanilla
    /// production `wyrd-server` binary built without `--features bench`.
    #[test]
    fn clickbench_server_env_omits_benchmark_snapshot_on_normal_runs() {
        assert!(clickbench_server_env(false, None, false).is_empty());
        assert_eq!(
            clickbench_server_env(false, None, true),
            vec![(ORACLE_WORK_DIAGNOSTICS_ENV, "1")]
        );
        assert_eq!(
            clickbench_server_env(false, Some(ProfileMode::Cpu), false),
            vec![(ORACLE_WORK_DIAGNOSTICS_ENV, "1")]
        );
        assert_eq!(
            clickbench_server_env(false, Some(ProfileMode::Heap), false),
            vec![("WYRD_METRICS_BENCHMARK_SNAPSHOT", "1")]
        );
        assert_eq!(
            clickbench_server_env(false, Some(ProfileMode::Heap), true),
            vec![
                ("WYRD_METRICS_BENCHMARK_SNAPSHOT", "1"),
                (ORACLE_WORK_DIAGNOSTICS_ENV, "1"),
            ]
        );
        assert_eq!(
            clickbench_server_env(false, Some(ProfileMode::Both), false),
            vec![
                ("WYRD_METRICS_BENCHMARK_SNAPSHOT", "1"),
                (ORACLE_WORK_DIAGNOSTICS_ENV, "1"),
            ]
        );
        let tuned_env = clickbench_server_env(true, None, false);
        assert!(tuned_env.contains(&("WYRD_METRICS_BENCHMARK_SNAPSHOT", "1")));
        assert!(tuned_env.contains(&("WYRD_BIFROST_PARQUET_COMPRESSION", "lz4_raw")));
        assert!(tuned_env.contains(&("WYRD_BIFROST_VORTEX_COMPRESSION", "balanced")));
        assert!(!tuned_env.contains(&(ORACLE_WORK_DIAGNOSTICS_ENV, "1")));
    }

    /// Verifies that [`stream_bulk_partitions_sequential`] emits batches
    /// strictly file-by-file without interleaving rows from later files before
    /// earlier files finish.
    ///
    /// # Panics
    ///
    /// Panics if writing temporary Parquet fixtures or reading emitted batches
    /// fails.
    #[test]
    fn stream_bulk_partitions_sequential_emits_strictly_file_by_file() {
        use arrow::array::Int64Array;
        use arrow::datatypes::{DataType, Field, Schema};
        use parquet::arrow::ArrowWriter;

        let dir = tempfile::tempdir().expect("tempdir");
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let mut paths = Vec::new();
        for file_idx in 0_i64..3 {
            let path = dir.path().join(format!("part_{file_idx}.parquet"));
            let file = File::create(&path).expect("create parquet");
            let mut writer = ArrowWriter::try_new(file, Arc::clone(&schema), None).expect("writer");
            let values: Vec<i64> = (0..64).map(|r| file_idx * 1000 + r).collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(Int64Array::from(values))],
            )
            .expect("batch");
            writer.write(&batch).expect("write");
            writer.close().expect("close");
            paths.push(path);
        }

        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let rows = stream_bulk_partitions_sequential(&paths, &schema, &tx, Instant::now())
            .expect("sequential stream succeeds");
        drop(tx);
        assert_eq!(rows, 3 * 64);

        let mut emitted: Vec<i64> = Vec::new();
        while let Ok(item) = rx.try_recv() {
            let batch = item.expect("batch ok");
            let col = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("Int64Array");
            emitted.extend(col.values().iter().copied());
        }
        let expected: Vec<i64> = (0_i64..3)
            .flat_map(|f| (0..64).map(move |r| f * 1000 + r))
            .collect();
        assert_eq!(
            emitted, expected,
            "bulk partitions must emit strictly file-by-file in order"
        );
    }

    /// Verifies that [`bulk_prefetch_concurrency_for_cpus`] scales
    /// proportionally with configured CPU count without an arbitrary upper cap
    /// while respecting the minimum floor of 4 and `total_files` bound.
    #[test]
    fn bulk_prefetch_concurrency_scales_proportionally_with_cpu() {
        assert_eq!(bulk_prefetch_concurrency_for_cpus(4, 100), 4);
        assert_eq!(bulk_prefetch_concurrency_for_cpus(8, 100), 4);
        assert_eq!(bulk_prefetch_concurrency_for_cpus(16, 100), 8);
        assert_eq!(bulk_prefetch_concurrency_for_cpus(32, 100), 16);
        assert_eq!(bulk_prefetch_concurrency_for_cpus(64, 100), 32);
        assert_eq!(bulk_prefetch_concurrency_for_cpus(32, 3), 3);
        assert_eq!(bulk_prefetch_concurrency_for_cpus(32, 0), 1);
        assert_eq!(MAX_BULK_BATCH_BYTES, 64 * 1024 * 1024);
    }
}
