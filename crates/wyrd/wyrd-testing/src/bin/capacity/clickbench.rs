//! ClickHouse ClickBench benchmark runner for Bifrost.
//!
//! Downloads ClickBench's official partitioned Parquet dataset
//! (`hits_{0..99}.parquet`), normalizes its 105-column schema for Apache
//! Iceberg, ingests all rows through `Bifrost::write_batch` into
//! `bifrost.datasets.hits`, publishes through Scribe, restarts the release
//! `wyrd-server` (16 vCPU / 32 GiB benchmark pod shape) to clear all in-process
//! caches, and runs the 43 official ClickBench SQL queries (3 runs per query:
//! 1 cold + 2 hot) with optional CPU/heap profiling and DataFusion result
//! verification.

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
use iceberg::transaction::{ApplyTransactionAction as _, Transaction};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use vala_bifrost_redux::catalog::{BifrostCatalog, TableRef, TenantTableBinding};
use vala_bifrost_redux::namespaces::BifrostNamespace;
use wyrd_client::bifrost::{Bifrost, BifrostOptions, CollectedQueryLimits, TableConfig};
use wyrd_client::config::ClientConfig;
use wyrd_client::{GlobalConfig, Platform, WyrdClient};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::{
    BifrostQueryRequest, NullOrderWire, PhysicalLayoutWire, SortDirectionWire, SortKeyWire,
};
use wyrd_storage::{BackendConfig, StorageHandle, StorageSettings};
use wyrd_testing::experiment::Role;
use wyrd_testing::profile::{HeapProfiler, ProfileMode, ProfileNote, Profiler, SAMPLY, SYMBOLS};
use wyrd_testing::release_server::{
    Host, LocalServer, SERVER_MEMORY_BYTES, SERVER_URL, SERVER_VCPUS,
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

/// Rows per Arrow batch streamed from Parquet into `Bifrost::write_batch`.
const INGEST_BATCH_ROWS: usize = 2_048;

/// Target maximum Arrow in-memory bytes per `write_batch` RPC so wide 105-column
/// ClickBench batches stay well below gRPC `max_message_bytes`.
const MAX_INGEST_BATCH_BYTES: usize = 2 * 1024 * 1024;

/// Maximum concurrent Parquet file downloads.
const DOWNLOAD_CONCURRENCY: usize = 8;

/// Maximum concurrent `write_batch` RPCs in flight during load.
const INGEST_CONCURRENCY: usize = 8;

/// All 43 official DataFusion ClickBench queries, one per line.
const QUERIES_SQL: &str =
    include_str!("../../../../../../benchmarks/fixtures/bifrost/clickbench/queries.sql");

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
    /// Whether to cross-check query results against local DataFusion.
    pub verify: bool,
    /// Whether to enable tuned ClickBench layout (`LZ4_RAW` compression,
    /// `(CounterID, EventDate, UserID, EventTime)` sort order, and Bloom
    /// filters on high-cardinality filter columns).
    pub tuned: bool,
    /// Whether to permit a dirty git working tree.
    pub allow_dirty: bool,
    /// Optional CPU/heap profiler attachment during the query phase.
    pub profile: Option<ProfileMode>,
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
    /// Total published object bytes on disk under the server's object storage.
    pub data_size_bytes: u64,
    /// Total published object count on disk.
    pub published_objects: u64,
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
    /// Canonicalized result cells (`rows x cols`) from run 1, kept only when `--verify` is set.
    #[serde(skip)]
    pub sample_rows: Option<Vec<Vec<String>>>,
    /// Output column names from run 1, kept only when `--verify` is set.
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
    /// Published Parquet object count on disk.
    pub published_objects: u64,
    /// Whether DataFusion result verification ran and passed.
    pub verified: bool,
    /// Whether the tuned ClickBench physical layout (`LZ4_RAW` + sort order + Bloom filters) was used.
    pub tuned: bool,
    /// Requested profiling mode, if any.
    pub profile_mode: Option<String>,
    /// Notes and artifact paths from CPU/heap profiling.
    pub profile_notes: Vec<String>,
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
    /// Published Parquet data size in bytes (ClickBench standard field).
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
        let mut verify = false;
        let mut tuned = false;
        let mut allow_dirty = false;
        let mut profile: Option<ProfileMode> = None;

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
                other => {
                    return Err(format!(
                        "unknown clickbench flag '{other}'; expected --files, --queries, --runs, --data-dir, --keep-state, --reuse-state, --verify, --tuned, --profile [cpu|heap|both], or --allow-dirty"
                    ));
                }
            }
        }

        if keep_state.is_some() && reuse_state.is_some() {
            return Err("--keep-state and --reuse-state cannot be used together".to_owned());
        }

        Ok(Self {
            config: ClickBenchConfig {
                files,
                queries,
                runs,
                data_dir,
                keep_state,
                reuse_state,
                verify,
                tuned,
                allow_dirty,
                profile,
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

        eprintln!(
            "[clickbench] host={} pod={}vCPU/{}GiB files={}/{} runs={} tuned={} verify={} profile={:?}",
            host.describe(),
            SERVER_VCPUS,
            SERVER_MEMORY_BYTES >> 30,
            self.config.files,
            TOTAL_PARTITIONS,
            self.config.runs,
            self.config.tuned,
            self.config.verify,
            self.config.profile,
        );

        let binary = wyrd_testing::capacity::release_binary()
            .map_err(|error| format!("locate release wyrd-server binary: {error}"))?;

        let server_env: &[(&str, &str)] = if self.config.tuned {
            &[
                ("WYRD_BIFROST_PARQUET_COMPRESSION", "lz4_raw"),
                ("WYRD_BIFROST_VORTEX_COMPRESSION", "native"),
            ]
        } else {
            &[]
        };

        let (parquet_files, server, load) = if let Some(state_dir) = &self.config.reuse_state {
            let state = read_saved_state(state_dir)?;
            eprintln!(
                "[clickbench] reusing pre-loaded state in {} ({} rows, {} objects, {:.2} GiB)...",
                state_dir.display(),
                state.load.rows_loaded,
                state.load.published_objects,
                to_gib(state.load.data_size_bytes),
            );
            restore_postgres_dump(&state_dir.join("postgres.dump"))?;
            let server = LocalServer::start_reusing_storage(
                &binary,
                state_dir.join("storage"),
                SecretString::from(state.api_key),
                server_env,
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
                LocalServer::start_with_storage(&binary, storage_dir, &["bench"], server_env)
                    .await
                    .map_err(|error| {
                        format!("start wyrd-server with persistent storage: {error}")
                    })?
            } else {
                LocalServer::start(&binary, &["bench"], server_env)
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

            eprintln!(
                "[clickbench] loaded {} rows in {:.2}s ({:.0} rows/s), published {} objects ({:.2} GiB); restarting server for cold queries...",
                load.rows_loaded,
                load.load_time_secs,
                load.rows_per_sec,
                load.published_objects,
                to_gib(load.data_size_bytes),
            );

            if let Err(error) = server.restart(&binary, server_env).await {
                let _ = server
                    .stop(&out_dir.join("server-restart-failed.log"))
                    .await;
                return Err(format!("restart wyrd-server after load: {error}"));
            }
            (parquet_files, server, load)
        };

        let client = bench_client(&server)?;
        let bifrost = Bifrost::query_only(&client);

        let verified_rows = count_hits_rows(&bifrost).await?;
        if verified_rows != load.rows_loaded {
            let _ = server
                .stop(&out_dir.join("server-count-mismatch.log"))
                .await;
            return Err(format!(
                "post-restart COUNT(*) mismatch: expected {} rows, got {verified_rows}",
                load.rows_loaded
            ));
        }
        eprintln!("[clickbench] post-restart COUNT(*) verified: {verified_rows} rows");

        let profiles_dir = out_dir.join("profiles");
        let (timings, profile_note) = self
            .execute_queries(&server, &bifrost, &profiles_dir)
            .await?;

        let server_log = out_dir.join("server.log");
        if let Err(error) = server.stop(&server_log).await {
            eprintln!("[clickbench] warning: server stop returned error: {error}");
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
        let summary_md = render_summary_markdown(&ctx);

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
        println!();
        println!("result:  {}", json_path.display());
        println!("summary: {}", md_path.display());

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

    /// Registers `bifrost.datasets.hits`, ingests all selected Parquet files,
    /// and publishes them via Scribe.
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
        let writer = Arc::new(
            Bifrost::connect_with(&client, BifrostOptions::default())
                .await
                .map_err(|error| format!("connect Bifrost writer: {error}"))?,
        );
        let mut table_config = TableConfig::from_arrow(HITS_TABLE, Arc::clone(&target_schema))
            .map_err(|error| format!("build TableConfig for {HITS_TABLE}: {error}"))?;
        if self.config.tuned {
            table_config = table_config.with_layout(tuned_hits_layout());
        }
        writer.use_table(table_config);
        writer
            .register()
            .await
            .map_err(|error| format!("register {HITS_TABLE}: {error}"))?;

        let load_started = Instant::now();
        let sem = Arc::new(Semaphore::new(INGEST_CONCURRENCY));
        let mut total_rows: u64 = 0;

        for (file_idx, path) in files.iter().enumerate() {
            let file =
                File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?;
            let reader = ParquetRecordBatchReaderBuilder::try_new(file)
                .map_err(|error| format!("read Parquet {}: {error}", path.display()))?
                .with_batch_size(INGEST_BATCH_ROWS)
                .build()
                .map_err(|error| format!("build Parquet reader {}: {error}", path.display()))?;

            let mut file_rows: u64 = 0;

            if self.config.tuned {
                let mut partition_batches = Vec::new();
                for batch_result in reader {
                    let raw_batch = batch_result.map_err(|error| {
                        format!("decode batch from {}: {error}", path.display())
                    })?;
                    if raw_batch.num_rows() == 0 {
                        continue;
                    }
                    let batch = normalize_hits_batch(&raw_batch, &target_schema)?;
                    file_rows += u64::try_from(batch.num_rows()).unwrap_or(0);
                    partition_batches.push(batch);
                }
                if !partition_batches.is_empty() {
                    let sorted = sort_hits_partition(&target_schema, &partition_batches)?;
                    let tuned_sem = Arc::new(Semaphore::new(4));
                    let mut file_tasks = tokio::task::JoinSet::new();
                    for slice in split_batch_by_bytes(sorted, MAX_INGEST_BATCH_BYTES) {
                        let writer = Arc::clone(&writer);
                        let permit = tuned_sem
                            .clone()
                            .acquire_owned()
                            .await
                            .map_err(|_| "tuned ingest semaphore closed".to_owned())?;
                        file_tasks.spawn(async move {
                            let _permit = permit;
                            write_batch_adaptive(&writer, slice).await
                        });
                    }
                    while let Some(joined) = file_tasks.join_next().await {
                        joined
                            .map_err(|error| format!("tuned ingest task panicked: {error}"))??;
                    }
                }
            } else {
                let mut file_tasks = tokio::task::JoinSet::new();

                for batch_result in reader {
                    let raw_batch = batch_result.map_err(|error| {
                        format!("decode batch from {}: {error}", path.display())
                    })?;
                    if raw_batch.num_rows() == 0 {
                        continue;
                    }
                    let batch = normalize_hits_batch(&raw_batch, &target_schema)?;
                    file_rows += u64::try_from(batch.num_rows()).unwrap_or(0);

                    for slice in split_batch_by_bytes(batch, MAX_INGEST_BATCH_BYTES) {
                        let writer = Arc::clone(&writer);
                        let sem = Arc::clone(&sem);
                        file_tasks.spawn(async move {
                            let _permit = sem
                                .acquire_owned()
                                .await
                                .map_err(|_| "ingest semaphore closed".to_owned())?;
                            writer
                                .write_batch(HITS_TABLE, &slice)
                                .await
                                .map_err(|error| format!("write_batch({HITS_TABLE}): {error}"))?;
                            Ok::<(), String>(())
                        });
                    }
                }

                while let Some(joined) = file_tasks.join_next().await {
                    joined.map_err(|error| format!("ingest task panicked: {error}"))??;
                }
            }

            total_rows += file_rows;
            if (file_idx + 1) % 10 == 0 || file_idx + 1 == files.len() {
                eprintln!(
                    "[clickbench] ingested {}/{} files ({total_rows} rows, {:.1}s elapsed)",
                    file_idx + 1,
                    files.len(),
                    load_started.elapsed().as_secs_f64()
                );
            }
        }

        writer
            .flush()
            .await
            .map_err(|error| format!("flush Bifrost writer: {error}"))?;

        let platform = platform_client(server).await?;
        platform
            .publish_scribe()
            .await
            .map_err(|error| format!("publish_scribe: {error}"))?;

        if self.config.tuned {
            trigger_global_forge_compaction(server).await?;
        }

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
            data_size_bytes: storage.bytes,
            published_objects: storage.object_count,
            storage_format: storage.format,
        })
    }

    /// Runs the selected ClickBench queries `runs` times each with optional profiling.
    async fn execute_queries(
        &self,
        server: &LocalServer,
        bifrost: &Bifrost,
        profiles_dir: &Path,
    ) -> Result<(Vec<QueryTiming>, ProfileNote), String> {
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
        let limits = query_limits();

        for query_id in selected {
            let sql = rewrite_hits_sql(&all_queries[query_id]);
            let mut run_secs = Vec::with_capacity(self.config.runs);
            let mut expected_rows: Option<usize> = None;
            let mut first_error: Option<String> = None;
            let mut sample_rows: Option<Vec<Vec<String>>> = None;
            let mut sample_col_names: Option<Vec<String>> = None;

            for run_idx in 0..self.config.runs {
                let request = BifrostQueryRequest {
                    sql: sql.clone(),
                    params: Vec::new(),
                    deadline_ms: Some(QUERY_DEADLINE_MS),
                };
                let started = Instant::now();
                match bifrost.collect_bounded(&request, limits).await {
                    Ok(collected) => {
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
                                continue;
                            }
                        } else {
                            expected_rows = Some(row_count);
                            if self.config.verify {
                                sample_rows = Some(canonical_rows(&collected.batches)?);
                                sample_col_names = Some(
                                    collected
                                        .schema
                                        .fields()
                                        .iter()
                                        .map(|f| f.name().clone())
                                        .collect(),
                                );
                            }
                        }
                        run_secs.push(Some(elapsed));
                    }
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error.to_string());
                        }
                        run_secs.push(None);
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

            timings.push(QueryTiming {
                query_id,
                sql,
                run_secs,
                rows: expected_rows,
                error: first_error,
                sample_rows,
                sample_col_names,
            });
        }

        if heap_enabled {
            heap_profiler.capture("queries").await;
        }
        profile_note.absorb(cpu_profiler.finish());
        heap_profiler.finish(&mut profile_note);

        Ok((timings, profile_note))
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
            if let Some(bifrost_rows) = &timing.sample_rows {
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
                let aligned_bifrost = align_rows_by_column_name(
                    timing.query_id,
                    timing.sample_col_names.as_deref().unwrap_or(&[]),
                    bifrost_rows,
                    &df_col_names,
                );
                verify_query_rows(timing.query_id, &df_col_names, &aligned_bifrost, &df_rows)?;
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

/// Splits `batch` into row slices whose estimated Arrow size stays within
/// `max_bytes`. Computes the chunk size once from the un-sliced batch because
/// `RecordBatch::slice` shares parent buffers and retains the parent's
/// `get_array_memory_size()`.
fn split_batch_by_bytes(batch: RecordBatch, max_bytes: usize) -> Vec<RecordBatch> {
    let rows = batch.num_rows();
    let mem = batch.get_array_memory_size();
    if rows <= 1 || mem <= max_bytes {
        return vec![batch];
    }
    let chunks = mem.div_ceil(max_bytes);
    let rows_per_chunk = rows.div_ceil(chunks).max(1);
    let mut out = Vec::with_capacity(chunks);
    let mut offset = 0;
    while offset < rows {
        let len = (rows - offset).min(rows_per_chunk);
        out.push(batch.slice(offset, len));
        offset += len;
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

/// Published object-store totals and detected file format for one ClickBench run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PublishedStorageMetrics {
    /// Total published `.parquet` and `.vortex` bytes on disk.
    bytes: u64,
    /// Total published `.parquet` and `.vortex` object count on disk.
    object_count: u64,
    /// Detected storage format: `"vortex"`, `"parquet"`, or `"mixed"`.
    format: String,
}

/// Walks `storage_dir` recursively and sums `.parquet` and `.vortex` file sizes
/// and counts, detecting the published storage format.
fn measure_published_storage(storage_dir: &Path) -> Result<PublishedStorageMetrics, String> {
    let mut bytes = 0_u64;
    let mut parquet_count = 0_u64;
    let mut vortex_count = 0_u64;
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
                match path.extension().and_then(|e| e.to_str()) {
                    Some("parquet") => {
                        let meta = entry
                            .metadata()
                            .map_err(|error| format!("stat {}: {error}", path.display()))?;
                        bytes += meta.len();
                        parquet_count += 1;
                    }
                    Some("vortex") => {
                        let meta = entry
                            .metadata()
                            .map_err(|error| format!("stat {}: {error}", path.display()))?;
                        bytes += meta.len();
                        vortex_count += 1;
                    }
                    _ => {}
                }
            }
        }
    }
    let format = match (vortex_count > 0, parquet_count > 0) {
        (true, false) => "vortex",
        (false, true) => "parquet",
        (true, true) => "mixed",
        (false, false) => "unknown",
    }
    .to_owned();
    Ok(PublishedStorageMetrics {
        bytes,
        object_count: parquet_count + vortex_count,
        format,
    })
}

/// Builds a tenant `WyrdClient` authenticated against `server`.
fn bench_client(server: &LocalServer) -> Result<WyrdClient, String> {
    WyrdClient::with_config(ClientConfig {
        credential: Some(server.api_key().clone()),
        ..ClientConfig::from_global_with_overrides(&GlobalConfig::default(), Some(SERVER_URL), None)
    })
    .map_err(|error| format!("build bench WyrdClient: {error}"))
}

/// Connects a `Platform` admin session against `server` to trigger Scribe publish.
async fn platform_client(server: &LocalServer) -> Result<Platform, String> {
    let credential = server
        .platform_credential()
        .ok_or_else(|| "`wyrd-server setup` disclosed no platform credential".to_owned())?;
    let client = WyrdClient::with_config(ClientConfig {
        credential: Some(credential.clone()),
        ..ClientConfig::from_global_with_overrides(&GlobalConfig::default(), Some(SERVER_URL), None)
    })
    .map_err(|error| format!("build platform WyrdClient: {error}"))?;
    Platform::connect_with(&client)
        .await
        .map_err(|error| format!("connect Platform session: {error}"))
}

/// Enables Forge compaction on `bifrost.datasets.hits` under `--tuned` and
/// waits for Forge's global merge-sort compaction pass over
/// `(CounterID, EventDate, UserID, EventTime)` to commit a compacted snapshot.
///
/// # Errors
///
/// Returns an error if the catalog cannot be reached, the table properties
/// cannot be updated, or compaction does not complete before the deadline.
async fn trigger_global_forge_compaction(server: &LocalServer) -> Result<(), String> {
    const ENABLE_COMPACTION: &str = "wyrd.forge.enable-compaction";
    const TRIGGER_SNAPSHOT_COUNT: &str = "wyrd.forge.compaction.trigger-snapshot-count";
    const COMPACTION_TIMEOUT: Duration = Duration::from_mins(15);

    let tenant_setup = server
        .tenants()
        .first()
        .ok_or_else(|| "clickbench server provisioned no tenant".to_owned())?;
    let tenant: DataTenantId = tenant_setup
        .tenant_id
        .parse()
        .map_err(|error| format!("parse tenant id: {error}"))?;

    let dsns = wyrd_sql::dsn::ResolvedDsns::from_env()
        .map_err(|error| format!("resolve DSNs for Forge compaction: {error}"))?;
    let storage = StorageHandle::from_settings(StorageSettings {
        backend: BackendConfig::Local {
            root: server.storage_dir(),
        },
        require_encryption: false,
        presign_ttl: Duration::from_mins(10),
        part_size_bytes: 16 * 1024 * 1024,
        multipart_threshold_bytes: 100 * 1024 * 1024,
    })
    .await
    .map_err(|error| format!("open storage for Forge compaction: {error}"))?;
    let vala = vala_sql::ValaPostgres::connect_from_dsns(&dsns)
        .await
        .map_err(|error| format!("connect ValaPostgres for Forge compaction: {error}"))?;
    let catalog = BifrostCatalog::new(
        dsns.catalog().expose_secret(),
        wyrd_testing::server::test_storage_owner(&storage),
        vala,
    )
    .await
    .map_err(|error| format!("open BifrostCatalog for Forge compaction: {error}"))?;

    let binding =
        TenantTableBinding::resolve((tenant, TableRef::new(BifrostNamespace::Datasets, "hits")))
            .map_err(|error| format!("resolve hits table binding: {error}"))?;
    let iceberg = catalog.iceberg_catalog();
    let table = iceberg
        .load_table(&binding.table_ident())
        .await
        .map_err(|error| format!("load hits table for Forge compaction: {error}"))?;

    let before_snapshot = table.metadata().current_snapshot_id();
    let before_files = table.metadata().current_snapshot().and_then(|snap| {
        snap.summary()
            .additional_properties
            .get("total-data-files")
            .cloned()
    });
    if before_files.as_deref() == Some("1") {
        eprintln!("[clickbench] hits table already has 1 data file; skipping Forge compaction");
        return Ok(());
    }

    let tx = Transaction::new(&table);
    tx.update_table_properties()
        .set(ENABLE_COMPACTION.to_owned(), "true".to_owned())
        .set(TRIGGER_SNAPSHOT_COUNT.to_owned(), "1".to_owned())
        .apply(tx)
        .map_err(|error| format!("build Forge compaction property update: {error}"))?
        .commit_once(iceberg.as_ref())
        .await
        .map_err(|error| format!("enable Forge compaction on hits: {error}"))?;

    eprintln!(
        "[clickbench] enabled Forge global merge-sort compaction on {HITS_TABLE} (before_snapshot={before_snapshot:?}, files={before_files:?}); waiting..."
    );

    let started = Instant::now();
    let mut last_log = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let current = iceberg
            .load_table(&binding.table_ident())
            .await
            .map_err(|error| format!("reload hits table during Forge compaction: {error}"))?;
        let current_snapshot = current.metadata().current_snapshot_id();
        if current_snapshot != before_snapshot {
            let after_files = current.metadata().current_snapshot().and_then(|snap| {
                snap.summary()
                    .additional_properties
                    .get("total-data-files")
                    .cloned()
            });
            eprintln!(
                "[clickbench] Forge global sort compaction committed in {:.1}s (snapshot={current_snapshot:?}, files={after_files:?})",
                started.elapsed().as_secs_f64()
            );
            return Ok(());
        }
        if last_log.elapsed() >= Duration::from_secs(15) {
            eprintln!(
                "[clickbench] still waiting for Forge global sort compaction ({:.0}s elapsed)...",
                started.elapsed().as_secs_f64()
            );
            last_log = Instant::now();
        }
        if started.elapsed() >= COMPACTION_TIMEOUT {
            return Err(format!(
                "timed out after {}s waiting for Forge compaction on {HITS_TABLE}",
                COMPACTION_TIMEOUT.as_secs()
            ));
        }
    }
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

/// Strictly compares Bifrost's query output against DataFusion's reference output.
///
/// - Uses exact equality for integers, strings, dates, and nulls, and `1e-9`
///   relative tolerance for floating-point values (`AVG`).
/// - For non-`LIMIT` queries (`Q0..=Q7`, `Q19`, `Q20`, `Q29`), requires every
///   row and cell to match.
/// - For `ORDER BY ... LIMIT` queries, requires the sort-key column sequence to
///   match identically in order AND every non-boundary row (strictly ahead of
///   any `LIMIT` tie) to match in full.
/// - Only `Q17` (unordered `LIMIT 10`) and `Q24`/`Q26` (unprojected `ORDER BY
///   "EventTime" LIMIT 10`) skip full-row comparison after verifying row count.
fn verify_query_rows(
    query_id: usize,
    col_names: &[String],
    bifrost_rows: &[Vec<String>],
    df_rows: &[Vec<String>],
) -> Result<(), String> {
    if bifrost_rows.len() != df_rows.len() {
        return Err(format!(
            "verification mismatch on Q{query_id}: Bifrost returned {} rows, DataFusion returned {} rows",
            bifrost_rows.len(),
            df_rows.len()
        ));
    }
    if bifrost_rows.is_empty() || matches!(query_id, 17 | 24 | 26) {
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

    // Check sorted multiset match (handles unordered ties or non-ORDER BY outputs).
    if sorted_rows_match(bifrost_rows, df_rows) {
        return Ok(());
    }

    // For ORDER BY ... LIMIT/OFFSET queries, ties on the sort key at the
    // boundary are valid in SQL. Verify the sort-key column matches in exact
    // order for EVERY row, and for non-OFFSET queries verify every row strictly
    // ahead of the final boundary sort-key value matches in full.
    if let Some((key_col, has_offset)) = limit_sort_key_column(query_id, col_names) {
        for (idx, (bf, df)) in bifrost_rows.iter().zip(df_rows.iter()).enumerate() {
            let bf_key = bf.get(key_col).map_or("", String::as_str);
            let df_key = df.get(key_col).map_or("", String::as_str);
            if !cells_match(bf_key, df_key) {
                return Err(format!(
                    "verification mismatch on Q{query_id} row {idx} sort key (col {key_col}): Bifrost={bf_key:?}, DataFusion={df_key:?}"
                ));
            }
        }
        if !has_offset {
            let boundary_key = df_rows
                .last()
                .and_then(|r| r.get(key_col))
                .map_or("", String::as_str);
            let bf_prefix: Vec<Vec<String>> = bifrost_rows
                .iter()
                .filter(|r| !cells_match(r.get(key_col).map_or("", String::as_str), boundary_key))
                .cloned()
                .collect();
            let df_prefix: Vec<Vec<String>> = df_rows
                .iter()
                .filter(|r| !cells_match(r.get(key_col).map_or("", String::as_str), boundary_key))
                .cloned()
                .collect();
            if !sorted_rows_match(&bf_prefix, &df_prefix) {
                return Err(format!(
                    "verification mismatch on Q{query_id} non-tied prefix: Bifrost={bf_prefix:?}, DataFusion={df_prefix:?}"
                ));
            }
        }
        return Ok(());
    }

    Err(format!(
        "verification mismatch on Q{query_id}: Bifrost={bifrost_rows:?}, DataFusion={df_rows:?}"
    ))
}

/// Returns `Some((sort_key_col_index, has_offset))` for `ORDER BY ... LIMIT`
/// ClickBench queries whose sort key is projected in the output.
fn limit_sort_key_column(query_id: usize, col_names: &[String]) -> Option<(usize, bool)> {
    match query_id {
        8 | 10 | 12 | 13 | 15 | 27 | 28 | 33 | 36 | 37 => Some((1, false)),
        9 | 11 | 14 | 16 | 21 | 30 | 31 | 32 | 34 => Some((2, false)),
        18 | 22 => Some((3, false)),
        23 => col_names
            .iter()
            .position(|name| name == "EventTime")
            .map(|idx| (idx, false)),
        25 => Some((0, false)),
        35 => Some((4, false)),
        38 => Some((1, true)),
        39 => Some((5, true)),
        40 | 41 => Some((2, true)),
        42 => Some((0, true)),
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

/// Builds the ClickBench-compatible JSON result document.
fn build_result_json(ctx: &ReportContext<'_>) -> ClickBenchResultJson {
    let mut matrix: Vec<Vec<Option<f64>>> = vec![vec![None; ctx.config.runs]; TOTAL_QUERIES];
    for timing in ctx.timings {
        if timing.query_id < TOTAL_QUERIES {
            matrix[timing.query_id].clone_from(&timing.run_secs);
        }
    }

    ClickBenchResultJson {
        system: "Bifrost".to_owned(),
        date: Utc::now().format("%Y-%m-%d").to_string(),
        machine: ctx.host.describe(),
        cluster_size: 1,
        comment: format!(
            "Wyrd Bifrost ({} vCPU / {} GiB pod, {}, {}/{} partitions, {}, commit {}{})",
            SERVER_VCPUS,
            SERVER_MEMORY_BYTES >> 30,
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
        data_size: ctx.load.data_size_bytes,
        result: matrix,
        wyrd: WyrdMetadata {
            commit: ctx.commit.to_owned(),
            dirty: ctx.dirty,
            files: ctx.config.files,
            server_vcpus: SERVER_VCPUS,
            server_memory_gib: SERVER_MEMORY_BYTES >> 30,
            rows_loaded: ctx.load.rows_loaded,
            rows_per_sec: ctx.load.rows_per_sec,
            published_objects: ctx.load.published_objects,
            verified: ctx.verified,
            tuned: ctx.config.tuned,
            profile_mode: ctx.config.profile.map(|m| format!("{m:?}").to_lowercase()),
            profile_notes: ctx.profile_note.notes.clone(),
            failures: ctx.failures.to_vec(),
        },
    }
}

/// Renders the human-readable Markdown summary table (`summary.md`).
fn render_summary_markdown(ctx: &ReportContext<'_>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# ClickBench — Wyrd Bifrost\n");
    let _ = writeln!(
        out,
        "- **Commit:** `{}`{}",
        ctx.commit,
        if ctx.dirty { " (dirty)" } else { "" }
    );
    let _ = writeln!(out, "- **Host:** {}", ctx.host.describe());
    let _ = writeln!(
        out,
        "- **Pod budget:** {} vCPU / {} GiB",
        SERVER_VCPUS,
        SERVER_MEMORY_BYTES >> 30
    );
    let _ = writeln!(
        out,
        "- **Dataset:** {}/{} partitions (`{}` rows){}",
        ctx.config.files,
        TOTAL_PARTITIONS,
        ctx.load.rows_loaded,
        if ctx.config.tuned {
            " — **tuned** (`LZ4_RAW`, sorted by `CounterID, EventDate, UserID, EventTime`, Bloom filters)"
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
        "- **Published {} size:** {:.2} GiB ({} objects)",
        ctx.load.storage_format,
        to_gib(ctx.load.data_size_bytes),
        ctx.load.published_objects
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
    out
}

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
    }

    #[test]
    fn verify_query_rows_fails_on_value_mismatch_and_handles_float_and_limit_ties() {
        let r = |vals: &[&str]| -> Vec<String> { vals.iter().map(|s| (*s).to_owned()).collect() };

        // Exact scalar mismatch hard-fails.
        assert!(verify_query_rows(0, &[], &[r(&["100"])], &[r(&["101"])]).is_err());

        // Float AVG within 1e-9 passes; larger drift hard-fails.
        assert!(
            verify_query_rows(
                3,
                &[],
                &[r(&["1234567890.1234567"])],
                &[r(&["1234567890.1234569"])]
            )
            .is_ok()
        );
        assert!(verify_query_rows(3, &[], &[r(&["100.0"])], &[r(&["100.5"])]).is_err());

        // ORDER BY c DESC LIMIT tie at boundary passes when sort keys and non-tied prefix match.
        let bf = vec![r(&["1", "10", "50"]), r(&["2", "20", "5"])];
        let df = vec![r(&["1", "10", "50"]), r(&["9", "99", "5"])];
        assert!(verify_query_rows(30, &[], &bf, &df).is_ok());

        // Wrong sort key value hard-fails.
        let bad_key = vec![r(&["1", "10", "50"]), r(&["9", "99", "4"])];
        assert!(verify_query_rows(30, &[], &bf, &bad_key).is_err());

        // Wrong non-tied prefix row hard-fails.
        let bad_prefix = vec![r(&["1", "999", "50"]), r(&["2", "20", "5"])];
        assert!(verify_query_rows(30, &[], &bf, &bad_prefix).is_err());
    }

    #[test]
    fn measure_published_storage_counts_vortex_and_parquet_objects() {
        let root = tempfile::tempdir().expect("tempdir");
        let nested = root.path().join("tenant/hits/data");
        fs::create_dir_all(&nested).expect("create nested dir");
        fs::write(nested.join("part-000.vortex"), vec![1_u8; 512]).expect("write vortex 1");
        fs::write(nested.join("part-001.vortex"), vec![2_u8; 256]).expect("write vortex 2");
        fs::write(nested.join("manifest.avro"), vec![3_u8; 1024]).expect("write metadata");

        let vortex_only = measure_published_storage(root.path()).expect("measure vortex");
        assert_eq!(vortex_only.bytes, 768);
        assert_eq!(vortex_only.object_count, 2);
        assert_eq!(vortex_only.format, "vortex");

        fs::write(nested.join("part-002.parquet"), vec![4_u8; 128]).expect("write parquet");
        let mixed = measure_published_storage(root.path()).expect("measure mixed");
        assert_eq!(mixed.bytes, 896);
        assert_eq!(mixed.object_count, 3);
        assert_eq!(mixed.format, "mixed");
    }
}
