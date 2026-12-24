//! Versioned ClickBench state-reuse metadata manifest and fail-closed validation.
//!
//! `--keep-state` writes a [`ClickBenchStateManifest`] inside `state.json`
//! recording all seven reuse invariants (dataset checksum, schema, table
//! identity, publication cut, storage edition, physical layout, and storage
//! configuration). `--reuse-state` validates that manifest against both the
//! caller's request/local dataset and the actual Iceberg metadata on disk
//! before restoring PostgreSQL or starting `wyrd-server`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use arrow::datatypes::Schema;
use iceberg::spec::TableMetadata;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use wyrd_spec::vala::api::PhysicalLayoutWire;

use super::storage::{
    collect_metadata_files, load_latest_table_metadata, measure_published_storage,
};
use super::{HITS_TABLE, LoadMetrics};

/// Current version of [`ClickBenchStateManifest`].
pub(super) const STATE_MANIFEST_VERSION: u32 = 2;

/// Filename of the persisted ClickBench state descriptor inside `--keep-state`.
pub(super) const STATE_FILE_NAME: &str = "state.json";

/// Iceberg table property storing canonical Bloom-filter column names.
const BLOOM_COLUMNS_PROPERTY: &str = "wyrd.bifrost.bloom-columns";

/// Iceberg table property storing the Bifrost table format version.
const TABLE_VERSION_PROPERTY: &str = "wyrd.bifrost.table-version";

/// Environment variable overriding Parquet compression on `wyrd-server`.
const PARQUET_COMPRESSION_ENV: &str = "WYRD_BIFROST_PARQUET_COMPRESSION";

/// Environment variable overriding Vortex compression on `wyrd-server`.
const VORTEX_COMPRESSION_ENV: &str = "WYRD_BIFROST_VORTEX_COMPRESSION";

/// Streaming buffer size used when hashing dataset Parquet files.
const HASH_BUFFER_BYTES: usize = 64 * 1024;

/// Digest metadata for a single ClickBench Parquet input file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct DatasetFileDigest {
    /// Basename of the partition file (for example `hits_0.parquet`).
    pub(super) file_name: String,
    /// File length in bytes.
    pub(super) size_bytes: u64,
    /// Lowercase hex SHA-256 digest of the file contents.
    pub(super) sha256: String,
}

/// 1. Dataset checksum covering partition count, ordered filenames, sizes, and hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct DatasetChecksum {
    /// Number of input partition files loaded.
    pub(super) file_count: usize,
    /// Sum of byte sizes across all input partition files.
    pub(super) total_bytes: u64,
    /// Lowercase hex SHA-256 digest over the ordered per-file descriptors.
    pub(super) sha256: String,
    /// Ordered per-file digest records.
    pub(super) files: Vec<DatasetFileDigest>,
}

/// 2. Canonical table schema fingerprint spanning normalized Arrow and Iceberg schemas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SchemaFingerprint {
    /// Lowercase hex SHA-256 digest of the normalized Arrow schema.
    pub(super) arrow_sha256: String,
    /// Active Iceberg schema identifier from `TableMetadata`.
    pub(super) iceberg_schema_id: i32,
    /// Lowercase hex SHA-256 digest of the active Iceberg schema.
    pub(super) iceberg_sha256: String,
}

/// 3. Logical and catalog table identity persisted in the state directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TableIdentity {
    /// Fully qualified table name (for example `bifrost.datasets.hits`).
    pub(super) fqn: String,
    /// Owning data tenant id.
    pub(super) tenant_id: String,
    /// Catalog namespace containing the table.
    pub(super) namespace: String,
    /// Table name within the namespace.
    pub(super) table: String,
    /// Iceberg table UUID from `TableMetadata`.
    pub(super) table_uuid: String,
    /// Iceberg table base location URI from `TableMetadata`.
    pub(super) location: String,
}

/// 4. Catalog publication cut for the saved snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PublicationCut {
    /// Active Iceberg snapshot id, if the table has committed a snapshot.
    pub(super) snapshot_id: Option<i64>,
    /// Monotonic Iceberg sequence number from `TableMetadata`.
    pub(super) last_sequence_number: i64,
    /// Manifest list URI referenced by the active snapshot, if present.
    pub(super) manifest_list: Option<String>,
    /// Basename of the latest Iceberg `*.metadata.json` file.
    pub(super) metadata_file: String,
    /// Row count recorded at save time.
    pub(super) rows_loaded: u64,
    /// Live published data object count recorded at save time.
    pub(super) published_objects: u64,
}

/// 5. Storage format and edition descriptor for the saved table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StorageEdition {
    /// Iceberg table format version (for example `V2` or `V3`).
    pub(super) iceberg_format_version: String,
    /// Live published data-file format (`vortex`, `parquet`, `mixed`, or `unknown`).
    pub(super) storage_format: String,
    /// Canonical combined edition string (`iceberg-<ver>:<format>`).
    pub(super) edition: String,
    /// Optional `wyrd.bifrost.table-version` Iceberg table property.
    pub(super) table_version: Option<String>,
}

/// 6. Physical layout descriptor spanning declared layout and Iceberg metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PhysicalLayoutFingerprint {
    /// Lowercase hex SHA-256 digest of the declared `PhysicalLayoutWire`.
    pub(super) layout_sha256: String,
    /// Ordered declared sort keys (`column:direction:null_order`).
    pub(super) sort_keys: Vec<String>,
    /// Canonicalized declared Bloom-filter columns.
    pub(super) bloom_columns: Vec<String>,
    /// Default Iceberg sort order id from `TableMetadata`.
    pub(super) iceberg_sort_order_id: i64,
    /// Ordered Iceberg sort fields (`source_id:transform:direction:null_order`).
    pub(super) iceberg_sort_fields: Vec<String>,
    /// Default Iceberg partition spec id from `TableMetadata`.
    pub(super) iceberg_partition_spec_id: i32,
    /// Ordered Iceberg partition fields (`source_id:field_id:name:transform`).
    pub(super) iceberg_partition_fields: Vec<String>,
    /// Raw `wyrd.bifrost.bloom-columns` Iceberg table property, if present.
    pub(super) iceberg_bloom_property: Option<String>,
}

/// 7. Storage configuration descriptor capturing compression, tuning, and table properties.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StorageConfigFingerprint {
    /// Whether `--tuned` was enabled.
    pub(super) tuned: bool,
    /// Effective `WYRD_BIFROST_PARQUET_COMPRESSION` setting (`default` when unset).
    pub(super) parquet_compression: String,
    /// Effective `WYRD_BIFROST_VORTEX_COMPRESSION` setting (`default` when unset).
    pub(super) vortex_compression: String,
    /// Storage-relevant server environment variables (excluding observability-only flags).
    pub(super) server_env: BTreeMap<String, String>,
    /// Storage-relevant Iceberg table properties (`write.*` and `wyrd.bifrost.*`).
    pub(super) table_properties: BTreeMap<String, String>,
}

/// Versioned state-reuse metadata manifest persisted by `--keep-state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ClickBenchStateManifest {
    /// Manifest format version ([`STATE_MANIFEST_VERSION`]).
    pub(super) version: u32,
    /// 1. Dataset checksum covering exact input files.
    pub(super) dataset_checksum: DatasetChecksum,
    /// 2. Canonical table schema fingerprint.
    pub(super) schema: SchemaFingerprint,
    /// 3. Table identity (tenant, namespace, table, UUID, location).
    pub(super) table_identity: TableIdentity,
    /// 4. Publication cut (snapshot id, sequence number, manifest list).
    pub(super) publication_cut: PublicationCut,
    /// 5. Storage edition (Iceberg format version, live format, table version).
    pub(super) storage_edition: StorageEdition,
    /// 6. Physical layout (sort keys, bloom columns, partition spec).
    pub(super) physical_layout: PhysicalLayoutFingerprint,
    /// 7. Storage configuration (tuning, compression, storage properties).
    pub(super) storage_config: StorageConfigFingerprint,
}

/// Persisted state descriptor written by `--keep-state` and read by `--reuse-state`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SavedClickBenchState {
    /// Versioned manifest validated fail-closed before reuse.
    pub(super) manifest: ClickBenchStateManifest,
    /// Partition count shortcut retained beside the manifest.
    pub(super) files: usize,
    /// Load metrics captured when the state was produced.
    pub(super) load: LoadMetrics,
    /// Bench tenant API key used when restarting `wyrd-server` against saved state.
    pub(super) api_key: String,
}

/// Live storage facts parsed directly from `state_dir/storage` Iceberg metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OnDiskStorageState {
    /// Iceberg schema identifier and canonical digest from disk.
    pub(super) iceberg_schema_id: i32,
    /// Lowercase hex SHA-256 digest of the on-disk Iceberg schema.
    pub(super) iceberg_schema_sha256: String,
    /// Tenant id inferred from `<storage_dir>/<tenant>/datasets/hits/metadata`.
    pub(super) tenant_id: String,
    /// Iceberg table UUID from disk.
    pub(super) table_uuid: String,
    /// Iceberg table location URI from disk.
    pub(super) location: String,
    /// Active Iceberg snapshot id from disk.
    pub(super) snapshot_id: Option<i64>,
    /// Monotonic Iceberg sequence number from disk.
    pub(super) last_sequence_number: i64,
    /// Active snapshot manifest list URI from disk.
    pub(super) manifest_list: Option<String>,
    /// Basename of the latest Iceberg metadata JSON file on disk.
    pub(super) metadata_file: String,
    /// Live published data object count on disk.
    pub(super) published_objects: u64,
    /// Storage edition derived from on-disk Iceberg metadata and live files.
    pub(super) storage_edition: StorageEdition,
    /// Iceberg sort order id from disk.
    pub(super) iceberg_sort_order_id: i64,
    /// Iceberg sort order fields from disk.
    pub(super) iceberg_sort_fields: Vec<String>,
    /// Iceberg partition spec id from disk.
    pub(super) iceberg_partition_spec_id: i32,
    /// Iceberg partition fields from disk.
    pub(super) iceberg_partition_fields: Vec<String>,
    /// Raw `wyrd.bifrost.bloom-columns` property from disk.
    pub(super) iceberg_bloom_property: Option<String>,
    /// Storage-relevant Iceberg table properties from disk.
    pub(super) table_properties: BTreeMap<String, String>,
}

/// Caller-side expectations constructed during `--reuse-state`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExpectedReuseState {
    /// Expected dataset checksum computed from local `data_dir` files.
    pub(super) dataset_checksum: DatasetChecksum,
    /// Expected normalized Arrow schema SHA-256 digest.
    pub(super) arrow_schema_sha256: String,
    /// Expected fully qualified table name.
    pub(super) fqn: String,
    /// Expected catalog namespace.
    pub(super) namespace: String,
    /// Expected table name.
    pub(super) table: String,
    /// Expected declared layout SHA-256 digest.
    pub(super) layout_sha256: String,
    /// Expected declared sort keys.
    pub(super) sort_keys: Vec<String>,
    /// Expected declared Bloom-filter columns.
    pub(super) bloom_columns: Vec<String>,
    /// Expected `tuned` flag.
    pub(super) tuned: bool,
    /// Expected effective Parquet compression setting.
    pub(super) parquet_compression: String,
    /// Expected effective Vortex compression setting.
    pub(super) vortex_compression: String,
    /// Expected storage-relevant server environment variables.
    pub(super) server_env: BTreeMap<String, String>,
}

/// One structured mismatch reported by [`validate_state_reuse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StateFieldMismatch {
    /// Canonical dotted field name (for example `schema.arrow_sha256`).
    pub(super) field: &'static str,
    /// Validation source (`requested` or `on_disk`).
    pub(super) source: &'static str,
    /// Value recorded in the persisted manifest.
    pub(super) expected: String,
    /// Value observed from the caller or state directory on disk.
    pub(super) found: String,
}

/// Structured fail-closed error listing every state-reuse mismatch detected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StateValidationError {
    /// All field mismatches discovered during validation.
    pub(super) mismatches: Vec<StateFieldMismatch>,
}

impl fmt::Display for StateValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "state reuse validation failed ({} mismatch(es)); create a fresh state directory with --keep-state:",
            self.mismatches.len()
        )?;
        for mismatch in &self.mismatches {
            writeln!(
                f,
                "  - {} [{}]: expected={}, found={}",
                mismatch.field, mismatch.source, mismatch.expected, mismatch.found
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for StateValidationError {}

/// Computes the streaming SHA-256 dataset checksum over `paths` in exact order.
///
/// # Errors
///
/// Returns an error if any file cannot be opened, stat'd, or read.
pub(super) fn compute_dataset_checksum(paths: &[PathBuf]) -> Result<DatasetChecksum, String> {
    if paths.is_empty() {
        return Err("dataset_checksum: no input Parquet files provided".to_owned());
    }
    let mut files = Vec::with_capacity(paths.len());
    let mut overall = Sha256::new();
    let mut total_bytes = 0_u64;
    let mut buf = vec![0_u8; HASH_BUFFER_BYTES];

    overall.update(paths.len().to_le_bytes());
    for path in paths {
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                format!(
                    "dataset_checksum: non-UTF-8 file name in path {}",
                    path.display()
                )
            })?
            .to_owned();
        let mut file = File::open(path).map_err(|error| {
            format!(
                "dataset_checksum: missing or unreadable input file {}: {error}",
                path.display()
            )
        })?;
        let mut hasher = Sha256::new();
        let mut size_bytes = 0_u64;
        loop {
            let read = file
                .read(&mut buf)
                .map_err(|error| format!("dataset_checksum: read {}: {error}", path.display()))?;
            if read == 0 {
                break;
            }
            hasher.update(&buf[..read]);
            size_bytes += u64::try_from(read).unwrap_or(0);
        }
        let digest = hex::encode(hasher.finalize());
        total_bytes = total_bytes.saturating_add(size_bytes);
        overall.update(file_name.len().to_le_bytes());
        overall.update(file_name.as_bytes());
        overall.update(size_bytes.to_le_bytes());
        overall.update(digest.as_bytes());
        files.push(DatasetFileDigest {
            file_name,
            size_bytes,
            sha256: digest,
        });
    }

    Ok(DatasetChecksum {
        file_count: files.len(),
        total_bytes,
        sha256: hex::encode(overall.finalize()),
        files,
    })
}

/// Computes a canonical lowercase hex SHA-256 fingerprint for an Arrow schema.
#[must_use]
pub(super) fn compute_arrow_schema_fingerprint(schema: &Schema) -> String {
    let mut hasher = Sha256::new();
    let fields = schema.fields();
    hasher.update(fields.len().to_le_bytes());
    for field in fields {
        let name = field.name();
        let ty = format!("{:?}", field.data_type());
        hasher.update(name.len().to_le_bytes());
        hasher.update(name.as_bytes());
        hasher.update(ty.len().to_le_bytes());
        hasher.update(ty.as_bytes());
        hasher.update([u8::from(field.is_nullable())]);
    }
    hex::encode(hasher.finalize())
}

/// Computes a canonical lowercase hex SHA-256 fingerprint for an Iceberg schema.
///
/// # Errors
///
/// Returns an error if a field type cannot be serialized canonically to JSON.
pub(super) fn compute_iceberg_schema_fingerprint(
    schema: &iceberg::spec::Schema,
) -> Result<String, String> {
    let mut hasher = Sha256::new();
    hasher.update(schema.schema_id().to_le_bytes());
    let fields = schema.as_struct().fields();
    hasher.update(fields.len().to_le_bytes());
    for field in fields {
        let ty_json = serde_json::to_string(&field.field_type)
            .map_err(|error| format!("serialize Iceberg field '{}' type: {error}", field.name))?;
        hasher.update(field.id.to_le_bytes());
        hasher.update(field.name.len().to_le_bytes());
        hasher.update(field.name.as_bytes());
        hasher.update([u8::from(field.required)]);
        hasher.update(ty_json.len().to_le_bytes());
        hasher.update(ty_json.as_bytes());
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Canonicalizes a declared [`PhysicalLayoutWire`] into `(sha256, sort_keys, bloom_columns)`.
#[must_use]
pub(super) fn canonicalize_declared_layout(
    layout: &PhysicalLayoutWire,
) -> (String, Vec<String>, Vec<String>) {
    let sort_keys: Vec<String> = layout
        .sort_keys
        .iter()
        .map(|k| format!("{}:{:?}:{:?}", k.column, k.direction, k.null_order))
        .collect();
    let mut bloom_columns = layout.bloom_columns.clone();
    bloom_columns.sort();
    bloom_columns.dedup();
    let mut partition_by: Vec<String> = layout
        .partition_by
        .iter()
        .map(|p| {
            format!(
                "{}:{:?}:{:?}:{:?}",
                p.column, p.transform, p.buckets, p.width
            )
        })
        .collect();
    partition_by.sort();
    let mut hasher = Sha256::new();
    let time_col = layout.time_column.as_deref().unwrap_or("");
    hasher.update(time_col.len().to_le_bytes());
    hasher.update(time_col.as_bytes());
    hasher.update(partition_by.len().to_le_bytes());
    for col in &partition_by {
        hasher.update(col.len().to_le_bytes());
        hasher.update(col.as_bytes());
    }
    hasher.update(sort_keys.len().to_le_bytes());
    for key in &sort_keys {
        hasher.update(key.len().to_le_bytes());
        hasher.update(key.as_bytes());
    }
    hasher.update(bloom_columns.len().to_le_bytes());
    for col in &bloom_columns {
        hasher.update(col.len().to_le_bytes());
        hasher.update(col.as_bytes());
    }
    (hex::encode(hasher.finalize()), sort_keys, bloom_columns)
}

/// Filters Iceberg table properties to durable storage-configuration keys.
#[must_use]
pub(super) fn extract_storage_table_properties(
    properties: &std::collections::HashMap<String, String>,
) -> BTreeMap<String, String> {
    properties
        .iter()
        .filter(|(key, _)| key.starts_with("write.") || key.starts_with("wyrd.bifrost."))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Builds a [`StorageConfigFingerprint`] from `tuned`, `server_env`, ambient
/// compression overrides, and Iceberg table properties.
///
/// Observability-only flags (`WYRD_ORACLE_WORK_DIAGNOSTICS`,
/// `WYRD_METRICS_BENCHMARK_SNAPSHOT`) are intentionally excluded so runs with
/// `--diagnostics` or `--profile cpu` can reuse a state created without them.
#[must_use]
pub(super) fn build_storage_config_fingerprint(
    tuned: bool,
    server_env: &[(&str, &str)],
    ambient_parquet: Option<&str>,
    ambient_vortex: Option<&str>,
    table_properties: BTreeMap<String, String>,
) -> StorageConfigFingerprint {
    let mut storage_env = BTreeMap::new();
    for &(key, value) in server_env {
        if key == PARQUET_COMPRESSION_ENV || key == VORTEX_COMPRESSION_ENV {
            storage_env.insert(key.to_owned(), value.to_owned());
        }
    }
    let parquet_compression = storage_env
        .get(PARQUET_COMPRESSION_ENV)
        .map(String::as_str)
        .or(ambient_parquet.filter(|v| !v.is_empty()))
        .unwrap_or("default")
        .to_owned();
    let vortex_compression = storage_env
        .get(VORTEX_COMPRESSION_ENV)
        .map(String::as_str)
        .or(ambient_vortex.filter(|v| !v.is_empty()))
        .unwrap_or("default")
        .to_owned();
    storage_env.insert(
        PARQUET_COMPRESSION_ENV.to_owned(),
        parquet_compression.clone(),
    );
    storage_env.insert(
        VORTEX_COMPRESSION_ENV.to_owned(),
        vortex_compression.clone(),
    );
    StorageConfigFingerprint {
        tuned,
        parquet_compression,
        vortex_compression,
        server_env: storage_env,
        table_properties,
    }
}

/// Reads the effective storage config from `tuned`, `server_env`, and process env.
#[must_use]
pub(super) fn storage_config_from_process_env(
    tuned: bool,
    server_env: &[(&str, &str)],
    table_properties: BTreeMap<String, String>,
) -> StorageConfigFingerprint {
    let ambient_parquet = std::env::var(PARQUET_COMPRESSION_ENV).ok();
    let ambient_vortex = std::env::var(VORTEX_COMPRESSION_ENV).ok();
    build_storage_config_fingerprint(
        tuned,
        server_env,
        ambient_parquet.as_deref(),
        ambient_vortex.as_deref(),
        table_properties,
    )
}

/// Extracts the tenant id component from `<storage_dir>/<tenant>/datasets/hits/metadata/<file>`.
fn infer_tenant_from_metadata_path(storage_dir: &Path, metadata_path: &Path) -> String {
    let Ok(rel) = metadata_path.strip_prefix(storage_dir) else {
        return String::new();
    };
    let parts: Vec<&str> = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    if parts.len() >= 5
        && parts[parts.len() - 4..parts.len() - 1] == ["datasets", "hits", "metadata"]
    {
        return parts[parts.len() - 5].to_owned();
    }
    String::new()
}

/// Builds a [`StorageEdition`] from Iceberg `TableMetadata` and live format string.
fn build_storage_edition(metadata: &TableMetadata, storage_format: &str) -> StorageEdition {
    let iceberg_format_version = format!("{:?}", metadata.format_version());
    let edition = format!("iceberg-{iceberg_format_version}:{storage_format}");
    let table_version = metadata.properties().get(TABLE_VERSION_PROPERTY).cloned();
    StorageEdition {
        iceberg_format_version,
        storage_format: storage_format.to_owned(),
        edition,
        table_version,
    }
}

/// Inspects `storage_dir` on disk to extract live Iceberg metadata facts for
/// manifest creation and fail-closed state-reuse validation.
///
/// # Errors
///
/// Returns an error if `storage_dir` is missing, contains no Iceberg metadata
/// JSON, or any metadata/manifest file cannot be parsed.
pub(super) fn inspect_storage_state(storage_dir: &Path) -> Result<OnDiskStorageState, String> {
    if !storage_dir.exists() {
        return Err(format!(
            "state storage directory does not exist: {}",
            storage_dir.display()
        ));
    }
    let metadata_files = collect_metadata_files(storage_dir)?;
    let (metadata_path, metadata) =
        load_latest_table_metadata(&metadata_files)?.ok_or_else(|| {
            format!(
                "state storage directory {} contains no Iceberg *.metadata.json for {HITS_TABLE}",
                storage_dir.display()
            )
        })?;
    let measured = measure_published_storage(storage_dir)?;
    let iceberg_schema_sha256 = compute_iceberg_schema_fingerprint(metadata.current_schema())?;
    let metadata_file = metadata_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("non-UTF-8 metadata file name: {}", metadata_path.display()))?
        .to_owned();
    let iceberg_sort_fields = metadata
        .default_sort_order()
        .fields
        .iter()
        .map(|f| {
            format!(
                "{}:{:?}:{:?}:{:?}",
                f.source_id, f.transform, f.direction, f.null_order
            )
        })
        .collect();
    let iceberg_partition_fields = metadata
        .default_partition_spec()
        .fields()
        .iter()
        .map(|f| {
            format!(
                "{}:{}:{}:{:?}",
                f.source_id, f.field_id, f.name, f.transform
            )
        })
        .collect();

    Ok(OnDiskStorageState {
        iceberg_schema_id: metadata.current_schema_id(),
        iceberg_schema_sha256,
        tenant_id: infer_tenant_from_metadata_path(storage_dir, &metadata_path),
        table_uuid: metadata.uuid().to_string(),
        location: metadata.location().to_owned(),
        snapshot_id: metadata.current_snapshot_id(),
        last_sequence_number: metadata.last_sequence_number(),
        manifest_list: metadata
            .current_snapshot()
            .map(|s| s.manifest_list().to_owned()),
        metadata_file,
        published_objects: measured.live_data_objects(),
        storage_edition: build_storage_edition(&metadata, &measured.format),
        iceberg_sort_order_id: metadata.default_sort_order_id(),
        iceberg_sort_fields,
        iceberg_partition_spec_id: metadata.default_partition_spec_id(),
        iceberg_partition_fields,
        iceberg_bloom_property: metadata.properties().get(BLOOM_COLUMNS_PROPERTY).cloned(),
        table_properties: extract_storage_table_properties(metadata.properties()),
    })
}

/// Caller-supplied inputs passed to [`build_state_manifest`] during `--keep-state`.
pub(super) struct StateManifestInput<'a> {
    /// Streaming dataset checksum computed over the exact loaded Parquet files.
    pub(super) dataset_checksum: DatasetChecksum,
    /// Canonical SHA-256 digest of the normalized Arrow schema.
    pub(super) arrow_schema_sha256: String,
    /// Fully qualified table name (for example `bifrost.datasets.hits`).
    pub(super) fqn: &'a str,
    /// Server-provisioned tenant id, when known.
    pub(super) tenant_id: &'a str,
    /// Declared physical layout applied when registering the table.
    pub(super) layout: &'a PhysicalLayoutWire,
    /// Storage configuration fingerprint captured from CLI/env settings.
    pub(super) storage_config: StorageConfigFingerprint,
    /// Total rows committed during load.
    pub(super) rows_loaded: u64,
}

/// Builds a complete versioned [`ClickBenchStateManifest`] when saving state.
#[must_use]
pub(super) fn build_state_manifest(
    input: StateManifestInput<'_>,
    on_disk: &OnDiskStorageState,
) -> ClickBenchStateManifest {
    let (layout_sha256, sort_keys, bloom_columns) = canonicalize_declared_layout(input.layout);
    let mut parts = input.fqn.splitn(3, '.');
    let _catalog = parts.next();
    let namespace = parts.next().unwrap_or("datasets").to_owned();
    let table = parts.next().unwrap_or("hits").to_owned();
    let resolved_tenant = if input.tenant_id.is_empty() {
        on_disk.tenant_id.clone()
    } else {
        input.tenant_id.to_owned()
    };

    ClickBenchStateManifest {
        version: STATE_MANIFEST_VERSION,
        dataset_checksum: input.dataset_checksum,
        schema: SchemaFingerprint {
            arrow_sha256: input.arrow_schema_sha256,
            iceberg_schema_id: on_disk.iceberg_schema_id,
            iceberg_sha256: on_disk.iceberg_schema_sha256.clone(),
        },
        table_identity: TableIdentity {
            fqn: input.fqn.to_owned(),
            tenant_id: resolved_tenant,
            namespace,
            table,
            table_uuid: on_disk.table_uuid.clone(),
            location: on_disk.location.clone(),
        },
        publication_cut: PublicationCut {
            snapshot_id: on_disk.snapshot_id,
            last_sequence_number: on_disk.last_sequence_number,
            manifest_list: on_disk.manifest_list.clone(),
            metadata_file: on_disk.metadata_file.clone(),
            rows_loaded: input.rows_loaded,
            published_objects: on_disk.published_objects,
        },
        storage_edition: on_disk.storage_edition.clone(),
        physical_layout: PhysicalLayoutFingerprint {
            layout_sha256,
            sort_keys,
            bloom_columns,
            iceberg_sort_order_id: on_disk.iceberg_sort_order_id,
            iceberg_sort_fields: on_disk.iceberg_sort_fields.clone(),
            iceberg_partition_spec_id: on_disk.iceberg_partition_spec_id,
            iceberg_partition_fields: on_disk.iceberg_partition_fields.clone(),
            iceberg_bloom_property: on_disk.iceberg_bloom_property.clone(),
        },
        storage_config: StorageConfigFingerprint {
            table_properties: on_disk.table_properties.clone(),
            ..input.storage_config
        },
    }
}

/// Pushes one structured mismatch if `expected != found`.
fn check_eq<T: PartialEq + fmt::Debug>(
    mismatches: &mut Vec<StateFieldMismatch>,
    field: &'static str,
    source: &'static str,
    expected: &T,
    found: &T,
) {
    if expected != found {
        mismatches.push(StateFieldMismatch {
            field,
            source,
            expected: format!("{expected:?}"),
            found: format!("{found:?}"),
        });
    }
}

/// Checks dataset checksum (field 1) and schema fingerprint (field 2).
fn check_dataset_and_schema(
    mismatches: &mut Vec<StateFieldMismatch>,
    manifest: &ClickBenchStateManifest,
    expected: &ExpectedReuseState,
    on_disk: &OnDiskStorageState,
) {
    check_eq(
        mismatches,
        "dataset_checksum.file_count",
        "requested",
        &manifest.dataset_checksum.file_count,
        &expected.dataset_checksum.file_count,
    );
    check_eq(
        mismatches,
        "dataset_checksum.total_bytes",
        "requested",
        &manifest.dataset_checksum.total_bytes,
        &expected.dataset_checksum.total_bytes,
    );
    check_eq(
        mismatches,
        "dataset_checksum.sha256",
        "requested",
        &manifest.dataset_checksum.sha256,
        &expected.dataset_checksum.sha256,
    );
    check_eq(
        mismatches,
        "schema.arrow_sha256",
        "requested",
        &manifest.schema.arrow_sha256,
        &expected.arrow_schema_sha256,
    );
    check_eq(
        mismatches,
        "schema.iceberg_schema_id",
        "on_disk",
        &manifest.schema.iceberg_schema_id,
        &on_disk.iceberg_schema_id,
    );
    check_eq(
        mismatches,
        "schema.iceberg_sha256",
        "on_disk",
        &manifest.schema.iceberg_sha256,
        &on_disk.iceberg_schema_sha256,
    );
}

/// Checks table identity (field 3) and publication cut (field 4).
fn check_identity_and_publication(
    mismatches: &mut Vec<StateFieldMismatch>,
    manifest: &ClickBenchStateManifest,
    expected: &ExpectedReuseState,
    on_disk: &OnDiskStorageState,
) {
    check_eq(
        mismatches,
        "table_identity.fqn",
        "requested",
        &manifest.table_identity.fqn,
        &expected.fqn,
    );
    check_eq(
        mismatches,
        "table_identity.namespace",
        "requested",
        &manifest.table_identity.namespace,
        &expected.namespace,
    );
    check_eq(
        mismatches,
        "table_identity.table",
        "requested",
        &manifest.table_identity.table,
        &expected.table,
    );
    check_eq(
        mismatches,
        "table_identity.tenant_id",
        "on_disk",
        &manifest.table_identity.tenant_id,
        &on_disk.tenant_id,
    );
    check_eq(
        mismatches,
        "table_identity.table_uuid",
        "on_disk",
        &manifest.table_identity.table_uuid,
        &on_disk.table_uuid,
    );
    check_eq(
        mismatches,
        "table_identity.location",
        "on_disk",
        &manifest.table_identity.location,
        &on_disk.location,
    );
    check_eq(
        mismatches,
        "publication_cut.snapshot_id",
        "on_disk",
        &manifest.publication_cut.snapshot_id,
        &on_disk.snapshot_id,
    );
    check_eq(
        mismatches,
        "publication_cut.last_sequence_number",
        "on_disk",
        &manifest.publication_cut.last_sequence_number,
        &on_disk.last_sequence_number,
    );
    check_eq(
        mismatches,
        "publication_cut.manifest_list",
        "on_disk",
        &manifest.publication_cut.manifest_list,
        &on_disk.manifest_list,
    );
    check_eq(
        mismatches,
        "publication_cut.metadata_file",
        "on_disk",
        &manifest.publication_cut.metadata_file,
        &on_disk.metadata_file,
    );
    check_eq(
        mismatches,
        "publication_cut.published_objects",
        "on_disk",
        &manifest.publication_cut.published_objects,
        &on_disk.published_objects,
    );
}

/// Checks storage edition (field 5) and physical layout (field 6).
fn check_edition_and_layout(
    mismatches: &mut Vec<StateFieldMismatch>,
    manifest: &ClickBenchStateManifest,
    expected: &ExpectedReuseState,
    on_disk: &OnDiskStorageState,
) {
    check_eq(
        mismatches,
        "storage_edition.iceberg_format_version",
        "on_disk",
        &manifest.storage_edition.iceberg_format_version,
        &on_disk.storage_edition.iceberg_format_version,
    );
    check_eq(
        mismatches,
        "storage_edition.storage_format",
        "on_disk",
        &manifest.storage_edition.storage_format,
        &on_disk.storage_edition.storage_format,
    );
    check_eq(
        mismatches,
        "storage_edition.edition",
        "on_disk",
        &manifest.storage_edition.edition,
        &on_disk.storage_edition.edition,
    );
    check_eq(
        mismatches,
        "storage_edition.table_version",
        "on_disk",
        &manifest.storage_edition.table_version,
        &on_disk.storage_edition.table_version,
    );
    check_eq(
        mismatches,
        "physical_layout.layout_sha256",
        "requested",
        &manifest.physical_layout.layout_sha256,
        &expected.layout_sha256,
    );
    check_eq(
        mismatches,
        "physical_layout.sort_keys",
        "requested",
        &manifest.physical_layout.sort_keys,
        &expected.sort_keys,
    );
    check_eq(
        mismatches,
        "physical_layout.bloom_columns",
        "requested",
        &manifest.physical_layout.bloom_columns,
        &expected.bloom_columns,
    );
    check_eq(
        mismatches,
        "physical_layout.iceberg_sort_order_id",
        "on_disk",
        &manifest.physical_layout.iceberg_sort_order_id,
        &on_disk.iceberg_sort_order_id,
    );
    check_eq(
        mismatches,
        "physical_layout.iceberg_sort_fields",
        "on_disk",
        &manifest.physical_layout.iceberg_sort_fields,
        &on_disk.iceberg_sort_fields,
    );
    check_eq(
        mismatches,
        "physical_layout.iceberg_partition_spec_id",
        "on_disk",
        &manifest.physical_layout.iceberg_partition_spec_id,
        &on_disk.iceberg_partition_spec_id,
    );
    check_eq(
        mismatches,
        "physical_layout.iceberg_partition_fields",
        "on_disk",
        &manifest.physical_layout.iceberg_partition_fields,
        &on_disk.iceberg_partition_fields,
    );
    check_eq(
        mismatches,
        "physical_layout.iceberg_bloom_property",
        "on_disk",
        &manifest.physical_layout.iceberg_bloom_property,
        &on_disk.iceberg_bloom_property,
    );
}

/// Checks storage configuration (field 7).
fn check_storage_config(
    mismatches: &mut Vec<StateFieldMismatch>,
    manifest: &ClickBenchStateManifest,
    expected: &ExpectedReuseState,
    on_disk: &OnDiskStorageState,
) {
    check_eq(
        mismatches,
        "storage_config.tuned",
        "requested",
        &manifest.storage_config.tuned,
        &expected.tuned,
    );
    check_eq(
        mismatches,
        "storage_config.parquet_compression",
        "requested",
        &manifest.storage_config.parquet_compression,
        &expected.parquet_compression,
    );
    check_eq(
        mismatches,
        "storage_config.vortex_compression",
        "requested",
        &manifest.storage_config.vortex_compression,
        &expected.vortex_compression,
    );
    check_eq(
        mismatches,
        "storage_config.server_env",
        "requested",
        &manifest.storage_config.server_env,
        &expected.server_env,
    );
    check_eq(
        mismatches,
        "storage_config.table_properties",
        "on_disk",
        &manifest.storage_config.table_properties,
        &on_disk.table_properties,
    );
}

/// Validates all seven manifest fields against both caller expectations and
/// actual Iceberg metadata on disk.
///
/// # Errors
///
/// Returns a [`StateValidationError`] naming every mismatched field when any
/// invariant differs between the manifest, the caller request, or disk.
pub(super) fn validate_state_reuse(
    manifest: &ClickBenchStateManifest,
    expected: &ExpectedReuseState,
    on_disk: &OnDiskStorageState,
) -> Result<(), StateValidationError> {
    let mut mismatches = Vec::new();
    check_eq(
        &mut mismatches,
        "manifest.version",
        "requested",
        &manifest.version,
        &STATE_MANIFEST_VERSION,
    );
    check_dataset_and_schema(&mut mismatches, manifest, expected, on_disk);
    check_identity_and_publication(&mut mismatches, manifest, expected, on_disk);
    check_edition_and_layout(&mut mismatches, manifest, expected, on_disk);
    check_storage_config(&mut mismatches, manifest, expected, on_disk);

    if mismatches.is_empty() {
        Ok(())
    } else {
        Err(StateValidationError { mismatches })
    }
}

/// Atomically writes `state` as pretty JSON to `<state_dir>/state.json`.
///
/// # Errors
///
/// Returns an error if serialization, temp-file creation, write, or rename fails.
pub(super) fn write_saved_state(
    state_dir: &Path,
    state: &SavedClickBenchState,
) -> Result<(), String> {
    let state_path = state_dir.join(STATE_FILE_NAME);
    let tmp_path = state_dir.join(format!("{STATE_FILE_NAME}.tmp"));
    let payload = serde_json::to_string_pretty(state)
        .map_err(|error| format!("serialize {STATE_FILE_NAME}: {error}"))?;
    fs::write(&tmp_path, payload)
        .map_err(|error| format!("write {}: {error}", tmp_path.display()))?;
    fs::rename(&tmp_path, &state_path).map_err(|error| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "rename {} -> {}: {error}",
            tmp_path.display(),
            state_path.display()
        )
    })
}

/// Reads and validates the versioned manifest envelope from `<state_dir>/state.json`.
///
/// # Errors
///
/// Fails closed if `state.json` is missing, unreadable, invalid JSON, lacks a
/// `manifest` object (legacy/corrupt state), or has an unsupported manifest version.
pub(super) fn read_saved_state(state_dir: &Path) -> Result<SavedClickBenchState, String> {
    let state_path = state_dir.join(STATE_FILE_NAME);
    if !state_path.exists() {
        return Err(format!(
            "missing state manifest {}; create a fresh state directory with --keep-state",
            state_path.display()
        ));
    }
    let raw = fs::read_to_string(&state_path)
        .map_err(|error| format!("read {}: {error}", state_path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|error| {
        format!(
            "invalid state manifest {}: {error}; recreate with --keep-state",
            state_path.display()
        )
    })?;
    let Some(manifest_val) = value.get("manifest").and_then(serde_json::Value::as_object) else {
        return Err(format!(
            "invalid state manifest {}: missing required 'manifest' object (legacy or corrupt state); recreate with --keep-state",
            state_path.display()
        ));
    };
    let found_version = manifest_val
        .get("version")
        .and_then(serde_json::Value::as_u64);
    if found_version != Some(u64::from(STATE_MANIFEST_VERSION)) {
        return Err(format!(
            "state manifest version mismatch in {}: expected={STATE_MANIFEST_VERSION}, found={found_version:?}; recreate with --keep-state",
            state_path.display()
        ));
    }
    let saved: SavedClickBenchState = serde_json::from_value(value).map_err(|error| {
        format!(
            "invalid state manifest {}: {error}; recreate with --keep-state",
            state_path.display()
        )
    })?;
    if saved.manifest.publication_cut.rows_loaded != saved.load.rows_loaded {
        return Err(format!(
            "state reuse validation failed (1 mismatch(es)); create a fresh state directory with --keep-state:\n  - publication_cut.rows_loaded [manifest]: expected={}, found={}",
            saved.load.rows_loaded, saved.manifest.publication_cut.rows_loaded
        ));
    }
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clickbench::{default_hits_layout, tuned_hits_layout};
    use arrow::datatypes::{DataType, Field};

    fn fixture_checksum(tag: &[u8]) -> DatasetChecksum {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("hits_0.parquet");
        fs::write(&file, tag).expect("write fixture file");
        compute_dataset_checksum(&[file]).expect("checksum")
    }

    fn fixture_bundle() -> (
        ClickBenchStateManifest,
        ExpectedReuseState,
        OnDiskStorageState,
    ) {
        let checksum = fixture_checksum(b"clickbench-fixture-v1");
        let schema = Schema::new(vec![
            Field::new("CounterID", DataType::Int32, true),
            Field::new("EventDate", DataType::Date32, true),
        ]);
        let arrow_sha = compute_arrow_schema_fingerprint(&schema);
        let layout = default_hits_layout();
        let (layout_sha, sort_keys, bloom_columns) = canonicalize_declared_layout(&layout);
        let mut table_properties = BTreeMap::new();
        table_properties.insert(BLOOM_COLUMNS_PROPERTY.to_owned(), "[]".to_owned());
        table_properties.insert(TABLE_VERSION_PROPERTY.to_owned(), "2".to_owned());
        let storage_config =
            build_storage_config_fingerprint(false, &[], None, None, table_properties.clone());
        let on_disk = OnDiskStorageState {
            iceberg_schema_id: 1,
            iceberg_schema_sha256: "iceberg-schema-sha".to_owned(),
            tenant_id: "tenant-alpha".to_owned(),
            table_uuid: "00000000-0000-0000-0000-000000000001".to_owned(),
            location: "file:///tmp/state/storage/tenant-alpha/datasets/hits".to_owned(),
            snapshot_id: Some(42),
            last_sequence_number: 7,
            manifest_list: Some("file:///tmp/state/snap-42.avro".to_owned()),
            metadata_file: "7-abc.metadata.json".to_owned(),
            published_objects: 15,
            storage_edition: StorageEdition {
                iceberg_format_version: "V3".to_owned(),
                storage_format: "vortex".to_owned(),
                edition: "iceberg-V3:vortex".to_owned(),
                table_version: Some("2".to_owned()),
            },
            iceberg_sort_order_id: 1,
            iceberg_sort_fields: vec!["1:Identity:Asc:NullsLast".to_owned()],
            iceberg_partition_spec_id: 0,
            iceberg_partition_fields: Vec::new(),
            iceberg_bloom_property: Some(r#"["UserID","URLHash","RefererHash"]"#.to_owned()),
            table_properties,
        };
        let manifest = build_state_manifest(
            StateManifestInput {
                dataset_checksum: checksum.clone(),
                arrow_schema_sha256: arrow_sha.clone(),
                fqn: HITS_TABLE,
                tenant_id: "tenant-alpha",
                layout: &layout,
                storage_config: storage_config.clone(),
                rows_loaded: 150_000,
            },
            &on_disk,
        );
        let expected = ExpectedReuseState {
            dataset_checksum: checksum,
            arrow_schema_sha256: arrow_sha,
            fqn: HITS_TABLE.to_owned(),
            namespace: "datasets".to_owned(),
            table: "hits".to_owned(),
            layout_sha256: layout_sha,
            sort_keys,
            bloom_columns,
            tuned: false,
            parquet_compression: storage_config.parquet_compression,
            vortex_compression: storage_config.vortex_compression,
            server_env: storage_config.server_env,
        };
        (manifest, expected, on_disk)
    }

    fn assert_mismatch_field(
        result: Result<(), StateValidationError>,
        expected_field: &str,
        expected_source: &str,
    ) {
        let err = result.expect_err("validation must fail closed");
        assert!(
            err.mismatches
                .iter()
                .any(|m| m.field == expected_field && m.source == expected_source),
            "expected mismatch on {expected_field} [{expected_source}], got:\n{err}"
        );
    }

    #[test]
    fn valid_state_passes_validation_and_round_trips() {
        let (manifest, expected, on_disk) = fixture_bundle();
        assert!(validate_state_reuse(&manifest, &expected, &on_disk).is_ok());

        let dir = tempfile::tempdir().expect("tempdir");
        let saved = SavedClickBenchState {
            manifest: manifest.clone(),
            files: 1,
            load: LoadMetrics {
                load_time_secs: 1.5,
                rows_loaded: 150_000,
                rows_per_sec: 100_000.0,
                data_size_bytes: 1024,
                published_objects: 15,
                live_vortex_bytes: 1024,
                live_vortex_objects: 15,
                live_parquet_bytes: 0,
                live_parquet_objects: 0,
                total_disk_bytes: 2048,
                total_vortex_bytes: 1024,
                total_vortex_objects: 15,
                storage_format: "vortex".to_owned(),
                startup_time_secs: None,
                startup_breakdown: Vec::new(),
            },
            api_key: "test-key".to_owned(),
        };
        write_saved_state(dir.path(), &saved).expect("write state");
        let reloaded = read_saved_state(dir.path()).expect("read state");
        assert_eq!(reloaded.manifest, manifest);
        assert!(validate_state_reuse(&reloaded.manifest, &expected, &on_disk).is_ok());
    }

    #[test]
    fn missing_legacy_or_wrong_version_manifest_fails_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = read_saved_state(dir.path()).expect_err("missing manifest must fail");
        assert!(missing.contains("missing state manifest"), "{missing}");

        fs::write(
            dir.path().join(STATE_FILE_NAME),
            r#"{"files":15,"api_key":"old","load":{"load_time_secs":1.0,"rows_loaded":1,"rows_per_sec":1.0,"data_size_bytes":1,"published_objects":1}}"#,
        )
        .expect("write legacy");
        let legacy = read_saved_state(dir.path()).expect_err("legacy manifest must fail");
        assert!(legacy.contains("missing required 'manifest'"), "{legacy}");

        let (mut manifest, _, _) = fixture_bundle();
        manifest.version = STATE_MANIFEST_VERSION + 99;
        let saved = SavedClickBenchState {
            manifest,
            files: 1,
            load: LoadMetrics {
                load_time_secs: 1.0,
                rows_loaded: 1,
                rows_per_sec: 1.0,
                data_size_bytes: 1,
                published_objects: 1,
                live_vortex_bytes: 1,
                live_vortex_objects: 1,
                live_parquet_bytes: 0,
                live_parquet_objects: 0,
                total_disk_bytes: 1,
                total_vortex_bytes: 1,
                total_vortex_objects: 1,
                storage_format: "vortex".to_owned(),
                startup_time_secs: None,
                startup_breakdown: Vec::new(),
            },
            api_key: "k".to_owned(),
        };
        write_saved_state(dir.path(), &saved).expect("write wrong version");
        let bad_ver = read_saved_state(dir.path()).expect_err("wrong version must fail");
        assert!(bad_ver.contains("version mismatch"), "{bad_ver}");
    }

    #[test]
    fn mismatch_in_dataset_schema_identity_and_publication_fails_closed() {
        let (manifest, base_expected, base_disk) = fixture_bundle();

        // Missing input file fails closed.
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("does-not-exist.parquet");
        assert!(
            compute_dataset_checksum(&[missing])
                .expect_err("missing file must fail")
                .contains("dataset_checksum")
        );

        // 1. Dataset checksum mismatch (content hash + file count)
        let mut expected = base_expected.clone();
        expected.dataset_checksum = fixture_checksum(b"clickbench-fixture-TAMPERED");
        assert_mismatch_field(
            validate_state_reuse(&manifest, &expected, &base_disk),
            "dataset_checksum.sha256",
            "requested",
        );

        let mut expected = base_expected.clone();
        expected.dataset_checksum.file_count = 15;
        assert_mismatch_field(
            validate_state_reuse(&manifest, &expected, &base_disk),
            "dataset_checksum.file_count",
            "requested",
        );

        // 2. Schema mismatch (Arrow + Iceberg)
        let mut expected = base_expected.clone();
        expected.arrow_schema_sha256 = "different-arrow-schema".to_owned();
        assert_mismatch_field(
            validate_state_reuse(&manifest, &expected, &base_disk),
            "schema.arrow_sha256",
            "requested",
        );

        let mut disk = base_disk.clone();
        disk.iceberg_schema_sha256 = "different-iceberg-schema".to_owned();
        assert_mismatch_field(
            validate_state_reuse(&manifest, &base_expected, &disk),
            "schema.iceberg_sha256",
            "on_disk",
        );

        // 3. Table identity mismatch (fqn + tenant + uuid)
        let mut expected = base_expected.clone();
        expected.fqn = "bifrost.other.hits".to_owned();
        assert_mismatch_field(
            validate_state_reuse(&manifest, &expected, &base_disk),
            "table_identity.fqn",
            "requested",
        );

        let mut disk = base_disk.clone();
        disk.tenant_id = "tenant-beta".to_owned();
        assert_mismatch_field(
            validate_state_reuse(&manifest, &base_expected, &disk),
            "table_identity.tenant_id",
            "on_disk",
        );

        let mut disk = base_disk.clone();
        disk.table_uuid = "00000000-0000-0000-0000-000000009999".to_owned();
        assert_mismatch_field(
            validate_state_reuse(&manifest, &base_expected, &disk),
            "table_identity.table_uuid",
            "on_disk",
        );

        // 4. Publication cut mismatch (snapshot_id + sequence)
        let mut disk = base_disk.clone();
        disk.snapshot_id = Some(43);
        assert_mismatch_field(
            validate_state_reuse(&manifest, &base_expected, &disk),
            "publication_cut.snapshot_id",
            "on_disk",
        );

        let mut disk = base_disk;
        disk.last_sequence_number = 8;
        assert_mismatch_field(
            validate_state_reuse(&manifest, &base_expected, &disk),
            "publication_cut.last_sequence_number",
            "on_disk",
        );
    }

    #[test]
    fn mismatch_in_edition_layout_and_storage_config_fails_closed() {
        let (manifest, base_expected, base_disk) = fixture_bundle();

        // 5. Storage edition mismatch (iceberg version + format)
        let mut disk = base_disk.clone();
        disk.storage_edition.iceberg_format_version = "V2".to_owned();
        disk.storage_edition.edition = "iceberg-V2:vortex".to_owned();
        assert_mismatch_field(
            validate_state_reuse(&manifest, &base_expected, &disk),
            "storage_edition.edition",
            "on_disk",
        );

        let mut disk = base_disk.clone();
        disk.storage_edition.storage_format = "parquet".to_owned();
        assert_mismatch_field(
            validate_state_reuse(&manifest, &base_expected, &disk),
            "storage_edition.storage_format",
            "on_disk",
        );

        // 6. Physical layout mismatch (declared layout + Iceberg sort order + partition spec)
        let (tuned_sha, tuned_sort, tuned_bloom) =
            canonicalize_declared_layout(&tuned_hits_layout());
        let mut expected = base_expected.clone();
        expected.layout_sha256 = tuned_sha;
        expected.sort_keys = tuned_sort;
        expected.bloom_columns = tuned_bloom;
        assert_mismatch_field(
            validate_state_reuse(&manifest, &expected, &base_disk),
            "physical_layout.layout_sha256",
            "requested",
        );

        let mut disk = base_disk.clone();
        disk.iceberg_sort_fields = vec!["2:Identity:Desc:NullsFirst".to_owned()];
        assert_mismatch_field(
            validate_state_reuse(&manifest, &base_expected, &disk),
            "physical_layout.iceberg_sort_fields",
            "on_disk",
        );

        let mut disk = base_disk.clone();
        disk.iceberg_partition_spec_id = 3;
        assert_mismatch_field(
            validate_state_reuse(&manifest, &base_expected, &disk),
            "physical_layout.iceberg_partition_spec_id",
            "on_disk",
        );

        // 7. Storage configuration mismatch (tuned + compression + table properties)
        let mut expected = base_expected.clone();
        expected.tuned = true;
        assert_mismatch_field(
            validate_state_reuse(&manifest, &expected, &base_disk),
            "storage_config.tuned",
            "requested",
        );

        let mut expected = base_expected.clone();
        expected.vortex_compression = "compact".to_owned();
        assert_mismatch_field(
            validate_state_reuse(&manifest, &expected, &base_disk),
            "storage_config.vortex_compression",
            "requested",
        );

        let mut disk = base_disk;
        disk.table_properties
            .insert("write.format.default".to_owned(), "parquet".to_owned());
        assert_mismatch_field(
            validate_state_reuse(&manifest, &base_expected, &disk),
            "storage_config.table_properties",
            "on_disk",
        );
    }

    #[test]
    fn inspect_storage_state_reads_iceberg_metadata_and_fails_when_absent() {
        use iceberg::spec::{
            FormatVersion, NestedField, PrimitiveType, Schema as IcebergSchema, SortOrder,
            TableMetadataBuilder, Type, UnboundPartitionSpec,
        };

        let empty_dir = tempfile::tempdir().expect("tempdir");
        let err = inspect_storage_state(empty_dir.path()).expect_err("empty storage must fail");
        assert!(err.contains("no Iceberg *.metadata.json"), "{err}");

        let table_dir = empty_dir.path().join("tenant-xyz/datasets/hits");
        let metadata_dir = table_dir.join("metadata");
        fs::create_dir_all(&metadata_dir).expect("create metadata dir");
        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                NestedField::required(1, "CounterID", Type::Primitive(PrimitiveType::Int)).into(),
            ])
            .build()
            .expect("schema");
        let mut props = std::collections::HashMap::new();
        props.insert(
            BLOOM_COLUMNS_PROPERTY.to_owned(),
            r#"["UserID"]"#.to_owned(),
        );
        props.insert(TABLE_VERSION_PROPERTY.to_owned(), "2".to_owned());
        let meta = TableMetadataBuilder::new(
            schema,
            UnboundPartitionSpec::builder().with_spec_id(0).build(),
            SortOrder::unsorted_order(),
            format!("file://{}", table_dir.display()),
            FormatVersion::V2,
            props,
        )
        .expect("builder")
        .build()
        .expect("metadata")
        .metadata;
        fs::write(
            metadata_dir.join("1-init.metadata.json"),
            serde_json::to_vec(&meta).expect("serialize"),
        )
        .expect("write metadata");

        let disk = inspect_storage_state(empty_dir.path()).expect("inspect succeeds");
        assert_eq!(disk.tenant_id, "tenant-xyz");
        assert_eq!(disk.metadata_file, "1-init.metadata.json");
        assert_eq!(disk.storage_edition.iceberg_format_version, "V2");
        assert_eq!(disk.storage_edition.table_version.as_deref(), Some("2"));
        assert_eq!(
            disk.iceberg_bloom_property.as_deref(),
            Some(r#"["UserID"]"#)
        );
    }

    #[test]
    fn observability_env_flags_do_not_change_storage_config_fingerprint() {
        let base = build_storage_config_fingerprint(false, &[], None, None, BTreeMap::new());
        let with_obs = build_storage_config_fingerprint(
            false,
            &[
                ("WYRD_ORACLE_WORK_DIAGNOSTICS", "1"),
                ("WYRD_METRICS_BENCHMARK_SNAPSHOT", "1"),
            ],
            None,
            None,
            BTreeMap::new(),
        );
        assert_eq!(base, with_obs);
    }
}
