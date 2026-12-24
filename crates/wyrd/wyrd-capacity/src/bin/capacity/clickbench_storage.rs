//! ClickBench storage measurement, server environment, Forge compaction,
//! and `--keep-state` persistence.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arrow::array::{
    Array as _, ArrayRef, BinaryArray, LargeBinaryArray, RecordBatch, StringBuilder,
};
use arrow::datatypes::SchemaRef;
use iceberg::spec::{DataFileFormat, Manifest, ManifestContentType, ManifestList, TableMetadata};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use secrecy::{ExposeSecret as _, SecretString};
use wyrd_capacity::release_server::{LocalServer, server_url};
use wyrd_client::bifrost::Bifrost;
use wyrd_client::config::ClientConfig;
use wyrd_client::{GlobalConfig, WyrdClient};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::BifrostQueryRequest;

use super::modes::ClickBenchMode;
use super::state::{
    SavedClickBenchState, StateManifestInput, build_state_manifest,
    compute_arrow_schema_fingerprint, compute_dataset_checksum, inspect_storage_state,
    storage_config_from_process_env, write_saved_state,
};
use super::work_diagnostics::ORACLE_WORK_DIAGNOSTICS_ENV;
use super::{
    HITS_TABLE, INGEST_BATCH_ROWS, LoadMetrics, LoadedTableContext, MAX_BULK_BATCH_BYTES,
    QUERY_DEADLINE_MS, StartupBreakdown, bulk_prefetch_concurrency, count_hits_rows,
    normalize_hits_batch, query_limits, split_batch_by_bytes, to_gib,
};

/// Returns the default persistent ClickBench download cache directory
/// (official monolithic `hits.parquet` cache).
pub(super) fn default_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("WYRD_CLICKBENCH_DATA_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    PathBuf::from(home).join(".cache/wyrd/clickbench/hits_single")
}

/// Downloads ClickBench's official monolithic `hits.parquet` from `url` into
/// `dest` atomically via a `.parquet.part` staging file, validates its Parquet
/// footer, and flushes dirty pages via `sync`.
///
/// # Errors
///
/// Returns an error if the HTTP request, file write, footer validation, or
/// atomic rename fails.
pub(super) async fn download_single_hits_parquet(
    url: &str,
    dest: &Path,
) -> Result<PathBuf, String> {
    use futures_util::StreamExt as _;

    eprintln!(
        "[clickbench] downloading official monolithic hits.parquet from {url} into {}...",
        dest.display()
    );
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| format!("build HTTP client: {error}"))?;
    let part = dest.with_extension("parquet.part");
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| format!("GET {url}: {error}"))?
        .error_for_status()
        .map_err(|error| format!("GET {url} status: {error}"))?;
    let mut out =
        File::create(&part).map_err(|error| format!("create {}: {error}", part.display()))?;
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
        return Err("downloaded hits.parquet failed Parquet footer check".to_owned());
    }
    fs::rename(&part, dest)
        .map_err(|error| format!("rename {} -> {}: {error}", part.display(), dest.display()))?;
    sync_filesystem()?;
    Ok(dest.to_path_buf())
}

/// Flushes dirty kernel buffers to durable storage via `sync(1)`, failing
/// closed if `sync` cannot be executed or exits non-zero.
///
/// # Errors
///
/// Returns an error if `sync` fails to spawn or exits with a non-zero status.
pub(super) fn sync_filesystem() -> Result<(), String> {
    let status = std::process::Command::new("sync")
        .status()
        .map_err(|error| format!("spawn sync: {error}"))?;
    if !status.success() {
        return Err(format!("sync exited with status {status}"));
    }
    Ok(())
}

/// Fsyncs every regular file under `dir` and issues a global `sync`, ensuring
/// all loaded bytes have reached durable storage before stopping the load
/// timer.
///
/// # Errors
///
/// Returns an error if `dir` cannot be walked, any file cannot be opened or
/// synced, or global `sync` fails.
pub(super) fn sync_directory_and_fs(dir: &Path) -> Result<(), String> {
    if dir.exists() {
        walk_storage_files(dir, |_entry, path| {
            let file = File::open(&path)
                .map_err(|error| format!("open {} for fsync: {error}", path.display()))?;
            file.sync_all()
                .map_err(|error| format!("fsync {}: {error}", path.display()))?;
            Ok(())
        })?;
    }
    sync_filesystem()
}

/// Invokes the configured OS page-cache flush helper
/// (`WYRD_CLICKBENCH_FLUSH_CACHES_CMD`, defaulting to
/// `<repo_root>/benchmarks/clickbench/flush-caches.sh`) against `dirs` while
/// `wyrd-server` is completely stopped.
///
/// Fails closed if the helper is missing, cannot be spawned, or exits non-zero.
/// Only explicit `WYRD_CLICKBENCH_FLUSH_CACHES_CMD=none` or `0` disables
/// flushing (non-official diagnostic use only).
///
/// # Errors
///
/// Returns an error if the flush helper is absent, cannot spawn, or exits
/// non-zero.
pub(super) fn flush_os_page_cache_for_dirs(dirs: &[&Path], repo_root: &Path) -> Result<(), String> {
    let cmd = match std::env::var("WYRD_CLICKBENCH_FLUSH_CACHES_CMD") {
        Ok(val) if val == "0" || val.eq_ignore_ascii_case("none") => {
            return Ok(());
        }
        Ok(val) if !val.trim().is_empty() => PathBuf::from(val),
        _ => {
            let fallback = repo_root.join("benchmarks/clickbench/flush-caches.sh");
            if fallback.is_file() {
                fallback
            } else {
                return Err(format!(
                    "OS cache flush helper not found at {} and WYRD_CLICKBENCH_FLUSH_CACHES_CMD is unset",
                    fallback.display()
                ));
            }
        }
    };
    let mut command = std::process::Command::new(&cmd);
    for dir in dirs {
        if !dir.is_dir() {
            return Err(format!(
                "OS cache flush target is not an accessible directory: {}",
                dir.display()
            ));
        }
        command.arg(dir);
    }
    let output = command
        .output()
        .map_err(|error| format!("spawn OS cache flush helper {}: {error}", cmd.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "OS cache flush helper {} failed (status={}): {}",
            cmd.display(),
            output.status,
            stderr.trim()
        ));
    }
    Ok(())
}

/// Polls a spawned server on `poll_interval` until `probe` succeeds,
/// returning `(last_attempt_start, ready_instant)` so callers can subtract
/// half the polling gap from total startup time.
///
/// Fails immediately on early server exit (`check_exit` returns `Some`),
/// server rejection (`WYRD_VALA_400_` or `WYRD_VALA_403_`), or reaching
/// `deadline` (reporting the current failed probe's error).
///
/// # Errors
///
/// Returns an error string naming the exit status, rejection, or timeout
/// cause.
async fn poll_startup_probe<ExitFn, ProbeFn, ProbeFut>(
    t0: Instant,
    deadline: Instant,
    poll_interval: Duration,
    mut check_exit: ExitFn,
    mut probe: ProbeFn,
) -> Result<(Instant, Instant, Instant), String>
where
    ExitFn: FnMut() -> Result<Option<String>, String>,
    ProbeFn: FnMut() -> ProbeFut,
    ProbeFut: std::future::Future<Output = Result<(), String>>,
{
    let mut prev_s = t0;
    loop {
        if let Some(status) = check_exit()? {
            return Err(format!(
                "wyrd-server exited during startup_time probe with {status}"
            ));
        }
        let s_now = Instant::now();
        match probe().await {
            Ok(()) => return Ok((prev_s, s_now, Instant::now())),
            Err(msg) => {
                if msg.contains("WYRD_VALA_400_") || msg.contains("WYRD_VALA_403_") {
                    return Err(format!("startup_time probe rejected by server: {msg}"));
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "wyrd-server did not answer startup probe within 300s (last error: {msg})"
                    ));
                }
            }
        }
        prev_s = s_now;
        tokio::time::sleep(poll_interval).await;
    }
}

/// Measures official ClickBench cold server `startup_time` matching
/// `ClickHouse/ClickBench/lib/benchmark-common.sh::bench_startup_server_try`:
/// runs three `stop -> flush OS page cache -> spawn -> 10 ms SELECT 1 poll`
/// cycles, subtracts the fastest of three warm `SELECT 1` probes plus half the
/// polling gap, and returns the median adjusted startup duration in seconds.
///
/// Also returns each sample's [`StartupBreakdown`], in run order. It sends
/// nothing beyond the official probes, so it cannot change them.
///
/// # Errors
///
/// Returns an error if any restart, cache flush, server process, or `SELECT 1`
/// probe fails.
pub(super) async fn measure_cold_startup_time(
    server: &mut LocalServer,
    binary: &Path,
    server_env: &[(&'static str, &'static str)],
    repo_root: &Path,
) -> Result<(f64, Vec<StartupBreakdown>), String> {
    let probe_req = BifrostQueryRequest {
        sql: format!("SELECT 1 FROM {HITS_TABLE} LIMIT 0"),
        params: Vec::new(),
        deadline_ms: Some(QUERY_DEADLINE_MS),
        row_limit: None,
        profile: false,
    };
    let limits = query_limits();
    let mut breakdown = Vec::with_capacity(3);
    let mut samples = [0.0_f64; 3];
    for slot in &mut samples {
        let root = repo_root.to_path_buf();
        let t0 = server
            .respawn_unready_after(binary, server_env, move |storage_dir, workdir| {
                flush_os_page_cache_for_dirs(&[storage_dir, workdir], &root)
            })
            .await
            .map_err(|error| format!("respawn for startup_time probe: {error}"))?;
        let client = bench_client(server)?;
        let bifrost = Bifrost::query_only(&client);
        let deadline = t0 + Duration::from_secs(300);
        let (prev_s, s, e) = poll_startup_probe(
            t0,
            deadline,
            Duration::from_millis(10),
            || {
                server
                    .try_wait_exit()
                    .map(|opt| opt.map(|status| status.to_string()))
                    .map_err(|error| format!("check server exit during startup_time: {error}"))
            },
            || async {
                bifrost
                    .collect_bounded(&probe_req, limits)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            },
        )
        .await?;
        let mut fastest_warm: Option<Duration> = None;
        for _ in 0..3 {
            let a = Instant::now();
            bifrost
                .collect_bounded(&probe_req, limits)
                .await
                .map_err(|error| {
                    format!("warm SELECT 1 check failed during startup_time: {error}")
                })?;
            let dt = a.elapsed();
            fastest_warm = Some(fastest_warm.map_or(dt, |cur| cur.min(dt)));
        }
        let warm = fastest_warm.unwrap_or(Duration::ZERO);
        let gap = s.saturating_duration_since(prev_s);
        let adjusted = e
            .saturating_duration_since(t0)
            .saturating_sub(warm)
            .saturating_sub(gap / 2);
        *slot = adjusted.as_secs_f64();
        let sample = StartupBreakdown::new(
            s.saturating_duration_since(t0),
            e.saturating_duration_since(s),
            warm,
        );
        eprintln!(
            "[clickbench] startup sample: ready={:.0}ms probe={:.0}ms (estimated table resolution {:.0}ms)",
            sample.ready_ms, sample.probe_ms, sample.table_resolution_ms_estimate
        );
        breakdown.push(sample);
    }
    samples.sort_by(f64::total_cmp);
    eprintln!(
        "[clickbench] startup_time median={:.3}s (adjusted samples: {:.3}s, {:.3}s, {:.3}s)",
        samples[1], samples[0], samples[1], samples[2]
    );
    Ok((samples[1], breakdown))
}

impl StartupBreakdown {
    /// Reports one sample's measured intervals and the estimate they imply.
    fn new(ready: Duration, probe: Duration, warm_probe: Duration) -> Self {
        let ms = |interval: Duration| interval.as_secs_f64() * 1e3;
        Self {
            ready_ms: ms(ready),
            probe_ms: ms(probe),
            warm_probe_ms: ms(warm_probe),
            table_resolution_ms_estimate: ms(probe.saturating_sub(warm_probe)),
        }
    }
}

/// Checks whether `path` has a readable Parquet footer.
pub(super) fn parquet_footer_valid(path: &Path) -> bool {
    File::open(path)
        .ok()
        .and_then(|file| ParquetRecordBatchReaderBuilder::try_new(file).ok())
        .is_some()
}

/// Reads the Arrow schema of a Parquet file.
pub(super) fn read_parquet_schema(path: &Path) -> Result<SchemaRef, String> {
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
pub(super) struct PublishedStorageMetrics {
    /// Live `.vortex` data-file bytes referenced by the current Iceberg snapshot (`status != Deleted`).
    pub(super) live_vortex_bytes: u64,
    /// Live `.vortex` data-file count referenced by the current Iceberg snapshot (`status != Deleted`).
    pub(super) live_vortex_objects: u64,
    /// Live `.parquet` data-file bytes referenced by the current Iceberg snapshot (`status != Deleted`).
    pub(super) live_parquet_bytes: u64,
    /// Live `.parquet` data-file count referenced by the current Iceberg snapshot (`status != Deleted`).
    pub(super) live_parquet_objects: u64,
    /// Total bytes of all files on disk under `storage_dir` (data files, metadata, and superseded files).
    pub(super) total_disk_bytes: u64,
    /// Total `.vortex` file bytes on disk under `storage_dir` (live + superseded).
    pub(super) total_vortex_bytes: u64,
    /// Total `.vortex` file count on disk under `storage_dir` (live + superseded).
    pub(super) total_vortex_objects: u64,
    /// Total `.parquet` file bytes on disk under `storage_dir` (live + superseded).
    pub(super) total_parquet_bytes: u64,
    /// Total `.parquet` file count on disk under `storage_dir` (live + superseded).
    pub(super) total_parquet_objects: u64,
    /// Detected live storage format: `"vortex"`, `"parquet"`, `"mixed"`, or `"unknown"`.
    pub(super) format: String,
}

impl PublishedStorageMetrics {
    /// Returns total live data-file bytes (`.vortex` + `.parquet`) referenced by the current snapshot.
    pub(super) const fn live_data_bytes(&self) -> u64 {
        self.live_vortex_bytes + self.live_parquet_bytes
    }

    /// Returns total live data-file object count (`.vortex` + `.parquet`) referenced by the current snapshot.
    pub(super) const fn live_data_objects(&self) -> u64 {
        self.live_vortex_objects + self.live_parquet_objects
    }
}

/// Updates `load` with a freshly measured [`PublishedStorageMetrics`] snapshot.
pub(super) fn apply_storage_metrics(load: &mut LoadMetrics, storage: PublishedStorageMetrics) {
    load.data_size_bytes = storage.live_data_bytes();
    load.published_objects = storage.live_data_objects();
    load.live_vortex_bytes = storage.live_vortex_bytes;
    load.live_vortex_objects = storage.live_vortex_objects;
    load.live_parquet_bytes = storage.live_parquet_bytes;
    load.live_parquet_objects = storage.live_parquet_objects;
    load.total_disk_bytes = storage.total_disk_bytes;
    load.total_vortex_bytes = storage.total_vortex_bytes;
    load.total_vortex_objects = storage.total_vortex_objects;
    load.storage_format = storage.format;
}

/// Lossily converts a `Binary` or `LargeBinary` column to `Utf8`.
pub(super) fn lossy_binary_to_utf8(array: &ArrayRef) -> Result<ArrayRef, String> {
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

/// Live data-file totals parsed from one Iceberg snapshot's manifests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct LiveSnapshotTotals {
    /// Live `.vortex` data-file bytes (`status != Deleted`).
    pub(super) vortex_bytes: u64,
    /// Live `.vortex` data-file count (`status != Deleted`).
    pub(super) vortex_objects: u64,
    /// Live `.parquet` data-file bytes (`status != Deleted`).
    pub(super) parquet_bytes: u64,
    /// Live `.parquet` data-file count (`status != Deleted`).
    pub(super) parquet_objects: u64,
}

/// Returns true when `path` is inside a `datasets/hits/metadata` directory.
pub(super) fn is_hits_metadata_path(path: &Path) -> bool {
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

/// Filename suffix identifying Iceberg table metadata JSON files.
const METADATA_JSON_SUFFIX: &str = ".metadata.json";

/// Returns `true` when `path`'s filename ends with `.metadata.json`.
fn is_metadata_json_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(METADATA_JSON_SUFFIX))
}

/// Walks `storage_dir` recursively and invokes `visit` for every file entry.
///
/// # Errors
///
/// Returns an error if any directory or entry under `storage_dir` cannot be read.
fn walk_storage_files(
    storage_dir: &Path,
    mut visit: impl FnMut(&fs::DirEntry, PathBuf) -> Result<(), String>,
) -> Result<(), String> {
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
                visit(&entry, path)?;
            }
        }
    }
    Ok(())
}

/// Extracts the leading numeric metadata version prefix from `<version>-<uuid>.metadata.json`
/// or `v<version>.metadata.json`, returning `0` when absent.
pub(super) fn metadata_version_prefix(path: &Path) -> u64 {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return 0;
    };
    let stem = name.strip_suffix(METADATA_JSON_SUFFIX).unwrap_or(name);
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
pub(super) fn resolve_iceberg_local_path(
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

/// Selects and parses the latest Iceberg `*.metadata.json` file for `hits`
/// (falling back to all `metadata_files` when no `datasets/hits/metadata` path
/// matches).
///
/// # Errors
///
/// Returns an error if any candidate metadata JSON file cannot be read or parsed.
pub(super) fn load_latest_table_metadata(
    metadata_files: &[PathBuf],
) -> Result<Option<(PathBuf, TableMetadata)>, String> {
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

    Ok(latest.map(|(_, _, _, path, metadata)| (path, metadata)))
}

/// Walks `storage_dir` recursively and returns all `*.metadata.json` paths.
///
/// # Errors
///
/// Returns an error if any directory under `storage_dir` cannot be read.
pub(super) fn collect_metadata_files(storage_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut metadata_files = Vec::new();
    walk_storage_files(storage_dir, |_entry, path| {
        if is_metadata_json_path(&path) {
            metadata_files.push(path);
        }
        Ok(())
    })?;
    Ok(metadata_files)
}

/// Parses the latest Iceberg table metadata JSON and its current snapshot's Avro
/// manifest list and data manifests, summing only live (`status != Deleted`)
/// `.vortex` and `.parquet` data files.
///
/// # Errors
///
/// Returns an error if any metadata JSON, manifest list, or data manifest cannot
/// be read or parsed.
pub(super) fn measure_live_snapshot_from_metadata(
    metadata_files: &[PathBuf],
    storage_dir: &Path,
) -> Result<LiveSnapshotTotals, String> {
    let Some((metadata_path, metadata)) = load_latest_table_metadata(metadata_files)? else {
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
pub(super) fn measure_published_storage(
    storage_dir: &Path,
) -> Result<PublishedStorageMetrics, String> {
    let mut total_disk_bytes = 0_u64;
    let mut total_parquet_bytes = 0_u64;
    let mut total_parquet_objects = 0_u64;
    let mut total_vortex_bytes = 0_u64;
    let mut total_vortex_objects = 0_u64;
    let mut metadata_files = Vec::new();
    walk_storage_files(storage_dir, |entry, path| {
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
            _ if is_metadata_json_path(&path) => metadata_files.push(path),
            _ => {}
        }
        Ok(())
    })?;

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

    let total_disk_bytes = measure_directory_tree_bytes(storage_dir)?;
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
/// Official unprofiled (`ClickBenchMode::Default`, `!tuned`) runs pass an empty
/// slice so they work against a vanilla production `wyrd-server` binary built
/// without `--features bench`. Under `--tuned`, Vortex is pinned to `Balanced`
/// and Parquet to `LZ4_RAW`, and `WYRD_METRICS_BENCHMARK_SNAPSHOT=1` is enabled
/// for Forge compaction metrics (or under `ProfileHeap` / `Allocations`).
/// Continuous live-byte tracking (`WYRD_BENCH_ALLOCATION_TRACKING=1`) is
/// emitted only for `Allocations`, and `WYRD_ORACLE_WORK_DIAGNOSTICS=1` only
/// for `Diagnostics` or `ProfileCpu`.
pub(super) fn clickbench_server_env(
    tuned: bool,
    mode: ClickBenchMode,
) -> Vec<(&'static str, &'static str)> {
    let mut env = Vec::new();
    if tuned {
        env.push(("WYRD_BIFROST_PARQUET_COMPRESSION", "lz4_raw"));
        env.push(("WYRD_BIFROST_VORTEX_COMPRESSION", "balanced"));
    }
    if tuned || mode.heap_profile_enabled() || mode.exact_allocations_enabled() {
        env.push(("WYRD_METRICS_BENCHMARK_SNAPSHOT", "1"));
    }
    if mode.exact_allocations_enabled() {
        env.push((wyrd_benchmark::allocation::TRACKING_ENV, "1"));
    }
    if mode.work_diagnostics_enabled() {
        env.push((ORACLE_WORK_DIAGNOSTICS_ENV, "1"));
    }
    env
}

/// Builds a tenant `WyrdClient` authenticated against `server`.
pub(super) fn bench_client(server: &LocalServer) -> Result<WyrdClient, String> {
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
pub(super) struct CompactionObservation {
    /// Current Iceberg snapshot id of `bifrost.datasets.hits`.
    pub(super) snapshot_id: Option<i64>,
    /// Current `total-data-files` count from the table's snapshot summary.
    pub(super) data_files: Option<u64>,
    /// Cumulative `bifrost_forge_task_attempts_total{task_type="small_files",result="succeeded"}`.
    pub(super) succeeded_tasks: u64,
    /// Cumulative `bifrost_forge_task_failures_total{task_type="small_files"}`.
    pub(super) failed_tasks: u64,
    /// Currently running `bifrost_forge_active_tasks{task_type="small_files"}`.
    pub(super) active_tasks: u64,
    /// Cumulative `bifrost_forge_input_files_total{task_type="small_files"}`.
    pub(super) input_files: u64,
    /// Cumulative `bifrost_forge_output_files_total{task_type="small_files"}`.
    pub(super) output_files: u64,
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
pub(super) fn evaluate_compaction_progress(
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
pub(super) async fn sample_compaction_observation(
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
pub(super) async fn trigger_global_forge_compaction(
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

/// Locates the running Docker Postgres container serving `DATABASE_URL`.
pub(super) fn postgres_container_id() -> Result<String, String> {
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

/// Inputs for saving a versioned ClickBench state directory via `--keep-state`.
pub(super) struct StateSaveRequest<'a> {
    /// Target state directory containing `storage/`.
    pub(super) state_dir: &'a Path,
    /// Exact input Parquet files loaded into the state.
    pub(super) parquet_files: &'a [PathBuf],
    /// Schema, physical layout, and tenant context captured during load.
    pub(super) table: &'a LoadedTableContext,
    /// Load metrics recorded after commit/compaction.
    pub(super) load: &'a LoadMetrics,
    /// Server environment passed to the load server.
    pub(super) server_env: &'a [(&'static str, &'static str)],
    /// Whether `--tuned` was enabled during load.
    pub(super) tuned: bool,
    /// Bench tenant API key to persist for subsequent `--reuse-state` restarts.
    pub(super) api_key: &'a SecretString,
}

/// Dumps the current Postgres database and atomically writes the versioned
/// `state.json` manifest into `request.state_dir`.
///
/// # Errors
///
/// Returns an error if PostgreSQL dump fails, input files cannot be hashed,
/// Iceberg metadata on disk cannot be inspected, or `state.json` cannot be written.
pub(super) fn save_clickbench_state(request: &StateSaveRequest<'_>) -> Result<(), String> {
    let cid = postgres_container_id()?;
    let dump_path = request.state_dir.join("postgres.dump");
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

    let dataset_checksum = compute_dataset_checksum(request.parquet_files)?;
    let arrow_schema_sha256 = compute_arrow_schema_fingerprint(&request.table.target_schema);
    let on_disk = inspect_storage_state(&request.state_dir.join("storage"))?;
    let storage_config = storage_config_from_process_env(
        request.tuned,
        request.server_env,
        on_disk.table_properties.clone(),
    );
    let manifest = build_state_manifest(
        StateManifestInput {
            dataset_checksum,
            arrow_schema_sha256,
            fqn: HITS_TABLE,
            tenant_id: &request.table.tenant_id,
            layout: &request.table.physical_layout,
            storage_config,
            rows_loaded: request.load.rows_loaded,
        },
        &on_disk,
    );
    let state = SavedClickBenchState {
        manifest,
        files: request.parquet_files.len(),
        load: request.load.clone(),
        api_key: request.api_key.expose_secret().to_owned(),
    };
    write_saved_state(request.state_dir, &state)
}

/// Restores `dump_path` into the fresh Postgres database via `docker exec pg_restore`.
pub(super) fn restore_postgres_dump(dump_path: &Path) -> Result<(), String> {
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

/// Sums the total on-disk bytes of a directory tree (files + directory
/// entries, matching `du -bs` semantics) for supplementary server state such
/// as `.wyrd/bifrost` WAL/local files outside the object store.
pub(super) fn measure_directory_tree_bytes(dir: &Path) -> Result<u64, String> {
    let root_meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(format!("stat {}: {error}", dir.display())),
    };
    let mut total = root_meta.len();
    if !root_meta.is_dir() {
        return Ok(total);
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let entries =
            fs::read_dir(&cur).map_err(|error| format!("read dir {}: {error}", cur.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("read dir entry: {error}"))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|error| format!("stat {}: {error}", path.display()))?;
            total += meta.len();
            if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(total)
}

/// Opens `path` as a Parquet reader (optionally restricted to `row_group`),
/// skips empty batches, normalizes each batch to `target_schema`, passes it to
/// `on_batch`, and returns the total decoded row count.
pub(super) fn for_each_normalized_hits_batch_in_group(
    path: &Path,
    row_group: Option<usize>,
    target_schema: &SchemaRef,
    mut on_batch: impl FnMut(RecordBatch) -> Result<(), String>,
) -> Result<u64, String> {
    let file = File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?;
    let mut builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|error| format!("read Parquet {}: {error}", path.display()))?
        .with_batch_size(INGEST_BATCH_ROWS);
    if let Some(rg) = row_group {
        builder = builder.with_row_groups(vec![rg]);
    }
    let reader = builder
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
        on_batch(batch)?;
    }
    Ok(file_rows)
}

/// Decodes one ClickBench Parquet file or row group into a bounded sync
/// channel for ordered prefetch streaming into `Bifrost::bulk_load`.
fn read_parquet_unit_to_sync(
    path: &Path,
    row_group: Option<usize>,
    target_schema: &SchemaRef,
    batch_tx: &std::sync::mpsc::SyncSender<RecordBatch>,
) -> Result<u64, String> {
    for_each_normalized_hits_batch_in_group(path, row_group, target_schema, |batch| {
        for slice in split_batch_by_bytes(batch, MAX_BULK_BATCH_BYTES) {
            if batch_tx.send(slice).is_err() {
                return Err("bulk load prefetch channel closed".to_owned());
            }
        }
        Ok(())
    })
}

/// Reads and streams ClickBench Parquet inputs strictly in order into
/// `batch_tx`, prefetching either partition files (`files.len() > 1`) or row
/// groups of a single monolithic `hits.parquet` concurrently in proportion to
/// configured CPU.
///
/// # Errors
///
/// Returns an error string when any Parquet file cannot be opened or decoded,
/// schema normalization fails, or the bulk-load stream channel closes early.
pub(super) fn stream_bulk_partitions_sequential(
    files: &[PathBuf],
    target_schema: &SchemaRef,
    batch_tx: &tokio::sync::mpsc::Sender<Result<RecordBatch, std::io::Error>>,
    load_started: Instant,
) -> Result<u64, String> {
    struct PrefetchReader {
        idx: usize,
        rx: std::sync::mpsc::Receiver<RecordBatch>,
        handle: std::thread::JoinHandle<Result<u64, String>>,
    }

    let units: Vec<(PathBuf, Option<usize>)> = if let [single] = files {
        let file =
            File::open(single).map_err(|error| format!("open {}: {error}", single.display()))?;
        let num_row_groups = ParquetRecordBatchReaderBuilder::try_new(file)
            .map_err(|error| format!("read Parquet {}: {error}", single.display()))?
            .metadata()
            .num_row_groups();
        if num_row_groups > 1 {
            (0..num_row_groups)
                .map(|rg| (single.clone(), Some(rg)))
                .collect()
        } else {
            vec![(single.clone(), None)]
        }
    } else {
        files.iter().map(|p| (p.clone(), None)).collect()
    };

    let total_units = units.len();
    let unit_label = if files.len() == 1 && total_units > 1 {
        "row groups"
    } else {
        "files"
    };
    let mut total_rows: u64 = 0;
    let prefetch = bulk_prefetch_concurrency(total_units);
    let mut in_flight: std::collections::VecDeque<PrefetchReader> =
        std::collections::VecDeque::with_capacity(prefetch);

    let spawn_reader = |idx: usize, path: PathBuf, rg: Option<usize>, schema: SchemaRef| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<RecordBatch>(8);
        let handle = std::thread::Builder::new()
            .name(format!("clickbench-parquet-{idx}"))
            .spawn(move || read_parquet_unit_to_sync(&path, rg, &schema, &tx))
            .map_err(|error| format!("spawn Parquet reader thread: {error}"))?;
        Ok::<_, String>(PrefetchReader { idx, rx, handle })
    };

    let mut next_to_spawn = 0_usize;
    while next_to_spawn < total_units && in_flight.len() < prefetch {
        let (path, rg) = &units[next_to_spawn];
        in_flight.push_back(spawn_reader(
            next_to_spawn,
            path.clone(),
            *rg,
            Arc::clone(target_schema),
        )?);
        next_to_spawn += 1;
    }

    let progress_step = (total_units / 10).max(1);
    while let Some(PrefetchReader { idx, rx, handle }) = in_flight.pop_front() {
        while let Ok(slice) = rx.recv() {
            batch_tx
                .blocking_send(Ok(slice))
                .map_err(|_| "bulk load batch channel closed".to_owned())?;
        }
        let unit_rows = match handle.join() {
            Ok(Ok(rows)) => rows,
            Ok(Err(error)) => {
                let _ = batch_tx.blocking_send(Err(std::io::Error::other(error.clone())));
                return Err(error);
            }
            Err(_) => {
                let msg = "Parquet reader thread panicked".to_owned();
                let _ = batch_tx.blocking_send(Err(std::io::Error::other(msg.clone())));
                return Err(msg);
            }
        };
        total_rows += unit_rows;
        let done = idx + 1;
        if done.is_multiple_of(progress_step) || done == total_units {
            eprintln!(
                "[clickbench] streamed {done}/{total_units} {unit_label} ({total_rows} rows, {:.1}s elapsed)",
                load_started.elapsed().as_secs_f64()
            );
        }
        if next_to_spawn < total_units {
            let (path, rg) = &units[next_to_spawn];
            in_flight.push_back(spawn_reader(
                next_to_spawn,
                path.clone(),
                *rg,
                Arc::clone(target_schema),
            )?);
            next_to_spawn += 1;
        }
    }
    Ok(total_rows)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(
            vortex_only.total_disk_bytes,
            measure_directory_tree_bytes(root.path()).expect("tree bytes")
        );
        assert!(vortex_only.total_disk_bytes >= 768 + 1024);
        assert_eq!(vortex_only.format, "vortex");

        fs::write(nested.join("part-002.parquet"), vec![4_u8; 128]).expect("write parquet");
        let mixed = measure_published_storage(root.path()).expect("measure mixed");
        assert_eq!(mixed.live_data_bytes(), 896);
        assert_eq!(mixed.live_data_objects(), 3);
        assert_eq!(mixed.total_disk_bytes, vortex_only.total_disk_bytes + 128);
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

    /// Normal (un-tuned, `Default` / `Hardware`) ClickBench runs must not set
    /// `WYRD_METRICS_BENCHMARK_SNAPSHOT` or `WYRD_ORACLE_WORK_DIAGNOSTICS` so
    /// official runs work with a vanilla production `wyrd-server` binary.
    #[test]
    fn clickbench_server_env_omits_benchmark_snapshot_on_normal_runs() {
        assert!(clickbench_server_env(false, ClickBenchMode::Default).is_empty());
        assert!(clickbench_server_env(false, ClickBenchMode::Hardware).is_empty());
        assert_eq!(
            clickbench_server_env(false, ClickBenchMode::Diagnostics),
            vec![(ORACLE_WORK_DIAGNOSTICS_ENV, "1")]
        );
        assert_eq!(
            clickbench_server_env(false, ClickBenchMode::ProfileCpu),
            vec![(ORACLE_WORK_DIAGNOSTICS_ENV, "1")]
        );
        assert_eq!(
            clickbench_server_env(false, ClickBenchMode::ProfileHeap),
            vec![("WYRD_METRICS_BENCHMARK_SNAPSHOT", "1")]
        );
        let tr = wyrd_benchmark::allocation::TRACKING_ENV;
        assert_eq!(
            clickbench_server_env(false, ClickBenchMode::Allocations),
            vec![("WYRD_METRICS_BENCHMARK_SNAPSHOT", "1"), (tr, "1")]
        );
        assert!(clickbench_server_env(true, ClickBenchMode::Allocations).contains(&(tr, "1")));
        for m in [
            ClickBenchMode::Default,
            ClickBenchMode::Hardware,
            ClickBenchMode::Diagnostics,
            ClickBenchMode::ProfileCpu,
            ClickBenchMode::ProfileHeap,
        ] {
            assert!(clickbench_server_env(true, m).iter().all(|(k, _)| *k != tr));
        }
        let tuned_env = clickbench_server_env(true, ClickBenchMode::Default);
        assert!(tuned_env.contains(&("WYRD_METRICS_BENCHMARK_SNAPSHOT", "1")));
        assert!(tuned_env.contains(&("WYRD_BIFROST_PARQUET_COMPRESSION", "lz4_raw")));
        assert!(tuned_env.contains(&("WYRD_BIFROST_VORTEX_COMPRESSION", "balanced")));
        assert!(!tuned_env.contains(&(ORACLE_WORK_DIAGNOSTICS_ENV, "1")));
    }

    /// Measured intervals pass through and the estimate is what a warm probe
    /// does not repeat, never negative.
    ///
    /// # Panics
    /// Panics when a field differs from the interval it reports.
    #[test]
    fn startup_breakdown_keeps_measurements_apart_from_the_estimate() {
        let ms = Duration::from_millis;
        let cold = StartupBreakdown::new(ms(500), ms(80), ms(5));
        assert!((cold.ready_ms - 500.0).abs() < 1e-9);
        assert!((cold.probe_ms - 80.0).abs() < 1e-9);
        assert!((cold.table_resolution_ms_estimate - 75.0).abs() < 1e-9);
        let primed = StartupBreakdown::new(ms(500), ms(4), ms(5));
        assert!(primed.table_resolution_ms_estimate.abs() < 1e-9);
    }

    #[test]
    fn flush_os_page_cache_fails_closed_when_helper_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = flush_os_page_cache_for_dirs(&[dir.path()], dir.path())
            .expect_err("missing flush-caches.sh must fail closed");
        assert!(err.contains("OS cache flush helper not found"), "{err}");
    }

    #[tokio::test]
    async fn poll_startup_probe_covers_success_transient_rejection_exit_and_timeout() {
        let now = Instant::now();
        // Immediate success.
        let (prev_s, s, e) = poll_startup_probe(
            now,
            now + Duration::from_secs(5),
            Duration::from_millis(1),
            || Ok(None),
            || async { Ok(()) },
        )
        .await
        .expect("immediate startup succeeds");
        assert!(s >= prev_s && e >= s);

        // Repeated transient failures followed by success.
        let mut attempts = 0_usize;
        let _ = poll_startup_probe(
            Instant::now(),
            Instant::now() + Duration::from_secs(5),
            Duration::from_millis(1),
            || Ok(None),
            || {
                attempts += 1;
                let n = attempts;
                async move {
                    if n < 3 {
                        Err(format!("connection refused attempt {n}"))
                    } else {
                        Ok(())
                    }
                }
            },
        )
        .await
        .expect("transient failures recover");
        assert_eq!(attempts, 3);

        // Immediate rejection on WYRD_VALA_400_ or WYRD_VALA_403_.
        let mut rej_attempts = 0_usize;
        let rej = poll_startup_probe(
            Instant::now(),
            Instant::now() + Duration::from_secs(5),
            Duration::from_millis(1),
            || Ok(None),
            || {
                rej_attempts += 1;
                async { Err("WYRD_VALA_403_FORBIDDEN: bad token".to_owned()) }
            },
        )
        .await
        .expect_err("403 must reject immediately");
        assert_eq!(rej_attempts, 1);
        assert!(rej.contains("rejected by server"), "{rej}");

        // Early server exit before probe runs.
        let mut exit_probe_calls = 0_usize;
        let exited = poll_startup_probe(
            Instant::now(),
            Instant::now() + Duration::from_secs(5),
            Duration::from_millis(1),
            || Ok(Some("exit status: 1".to_owned())),
            || {
                exit_probe_calls += 1;
                async { Ok(()) }
            },
        )
        .await
        .expect_err("early exit must fail");
        assert_eq!(exit_probe_calls, 0);
        assert!(
            exited.contains("exited during startup_time probe"),
            "{exited}"
        );

        // Timeout reports the current failed probe's error.
        let past = Instant::now();
        let timed_out = poll_startup_probe(
            past,
            past,
            Duration::from_millis(1),
            || Ok(None),
            || async { Err("tcp connect refused".to_owned()) },
        )
        .await
        .expect_err("expired deadline must time out");
        assert!(
            timed_out.contains("did not answer startup probe"),
            "{timed_out}"
        );
        assert!(timed_out.contains("tcp connect refused"), "{timed_out}");
    }
}
