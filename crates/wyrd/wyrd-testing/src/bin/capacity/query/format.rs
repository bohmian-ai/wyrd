//! Format-neutral data-object discovery, physical footer inspection, and
//! Iceberg promotion + compaction-exclusion proofs for capacity workloads.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use arrow::datatypes::SchemaRef;
use iceberg::spec::DataFileFormat;
use iceberg::table::Table;
use iceberg::transaction::{ApplyTransactionAction, Transaction};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use secrecy::ExposeSecret as _;
use vala_bifrost_redux::catalog::{BifrostCatalog, TableRef, TenantTableBinding};
use vala_bifrost_redux::namespaces::BifrostNamespace;
use wyrd_spec::DataTenantId;
use wyrd_storage::{BackendConfig, StorageHandle, StorageSettings};
use wyrd_testing::release_server::LocalServer;

use super::arm_format;
use super::table_files;

/// File extension of persisted Parquet data objects.
pub const PARQUET_EXTENSION: &str = "parquet";

/// File extension of persisted Vortex data objects.
pub const VORTEX_EXTENSION: &str = "vortex";

/// Iceberg table property that enables or disables Forge compaction.
pub const ENABLE_COMPACTION: &str = "wyrd.forge.enable-compaction";

/// The four tables populated and read by `Experiment::Parquet`.
pub const PARQUET_READ_TABLES: [(BifrostNamespace, &str); 4] = [
    (BifrostNamespace::Traces, "spans"),
    (BifrostNamespace::Logs, "records"),
    (BifrostNamespace::Datasets, "events_ingest"),
    (BifrostNamespace::Datasets, "events"),
];

/// Physical persisted data-file format recognized by the capacity harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataFormat {
    /// Apache Parquet data file.
    Parquet,
    /// Sealed Bifrost Vortex data file.
    Vortex,
}

impl DataFormat {
    /// Returns the format expected for Iceberg manifests on the current arm.
    #[must_use]
    pub const fn expected_for_arm() -> Self {
        arm_format::EXPECTED_FORMAT
    }

    /// Returns the canonical file extension for this format.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Parquet => PARQUET_EXTENSION,
            Self::Vortex => VORTEX_EXTENSION,
        }
    }

    /// Parses the format declared by `path`'s extension.
    ///
    /// # Errors
    ///
    /// Returns an error when `path` has no recognized `.parquet` or `.vortex`
    /// extension.
    pub fn from_extension(path: &Path) -> Result<Self, String> {
        match path.extension().and_then(|ext| ext.to_str()) {
            Some(PARQUET_EXTENSION) => Ok(Self::Parquet),
            Some(VORTEX_EXTENSION) => Ok(Self::Vortex),
            other => Err(format!(
                "{}: unsupported data object extension `{other:?}`",
                path.display()
            )),
        }
    }

    /// Converts an Iceberg manifest `DataFileFormat` to [`DataFormat`].
    ///
    /// # Errors
    ///
    /// Returns an error when the Iceberg format is not supported on this arm.
    pub fn from_iceberg(format: DataFileFormat) -> Result<Self, String> {
        arm_format::from_iceberg(format)
    }
}

/// Verified physical footer facts read from one persisted data object.
pub struct DataFileFooter {
    /// Physical format proved by parsing the file's header and footer.
    pub format: DataFormat,
    /// Stored Arrow schema read from the file footer.
    pub schema: SchemaRef,
    /// Exact row count read from the file footer.
    pub row_count: i64,
}

/// Reports whether `path` has a persisted Bifrost data-object extension
/// (`.parquet` or `.vortex`).
#[must_use]
pub fn is_data_object(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext == PARQUET_EXTENSION || ext == VORTEX_EXTENSION)
}

/// Opens `path` and proves its physical header/footer matches its extension,
/// returning its verified [`DataFileFooter`].
///
/// A `.parquet` file is parsed via [`ParquetRecordBatchReaderBuilder`]; a
/// `.vortex` file is parsed via the arm's sealed Vortex reader. A renamed or
/// corrupt file fails rather than falling back to another format.
///
/// # Errors
///
/// Returns an error when the extension is unrecognized, the file cannot be
/// opened, or its physical header/footer does not match the declared format.
pub fn inspect_data_file(path: &Path) -> Result<DataFileFooter, String> {
    let format = DataFormat::from_extension(path)?;
    match format {
        DataFormat::Parquet => {
            let file = std::fs::File::open(path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            let builder = ParquetRecordBatchReaderBuilder::try_new(file)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            let schema = builder.schema().clone();
            let row_count = builder.metadata().file_metadata().num_rows();
            Ok(DataFileFooter {
                format: DataFormat::Parquet,
                schema,
                row_count,
            })
        }
        DataFormat::Vortex => {
            let (schema, row_count) = arm_format::inspect_vortex(path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            Ok(DataFileFooter {
                format: DataFormat::Vortex,
                schema,
                row_count,
            })
        }
    }
}

/// Opens the operator [`BifrostCatalog`] backed by `server`'s local object
/// store and the environment's resolved Postgres DSNs.
///
/// # Errors
///
/// Returns missing DSN settings, or a storage or catalog connection failure.
pub async fn operator_catalog(server: &LocalServer) -> super::Result<BifrostCatalog> {
    let dsns = wyrd_sql::dsn::ResolvedDsns::from_env()?;
    let storage = StorageHandle::from_settings(StorageSettings {
        backend: BackendConfig::Local {
            root: server.storage_dir(),
        },
        require_encryption: false,
        presign_ttl: Duration::from_mins(10),
        part_size_bytes: 16 * 1024 * 1024,
        multipart_threshold_bytes: 100 * 1024 * 1024,
    })
    .await?;
    Ok(BifrostCatalog::new(
        dsns.catalog().expose_secret(),
        wyrd_testing::server::test_storage_owner(&storage),
        vala_sql::ValaPostgres::connect_from_dsns(&dsns).await?,
    )
    .await?)
}

/// Sets `wyrd.forge.enable-compaction=false` on `tenant`'s table `name` in
/// `namespace`.
///
/// # Errors
///
/// Returns a binding, load, transaction, or commit failure.
pub async fn disable_compaction(
    catalog: &BifrostCatalog,
    tenant: DataTenantId,
    namespace: BifrostNamespace,
    name: &str,
) -> super::Result<()> {
    let binding = TenantTableBinding::resolve((tenant, TableRef::new(namespace, name)))?;
    let iceberg = catalog.iceberg_catalog();
    let table = iceberg.load_table(&binding.table_ident()).await?;
    let tx = Transaction::new(&table);
    tx.update_table_properties()
        .set(ENABLE_COMPACTION.to_owned(), "false".to_owned())
        .apply(tx)?
        .commit_once(iceberg.as_ref())
        .await?;
    Ok(())
}

/// Waits until every table in `tables` has all of its published data objects
/// promoted into its current Iceberg snapshot manifests with matching declared
/// and physical formats, then sets `wyrd.forge.enable-compaction=false` on
/// each table and re-verifies the settled table state.
///
/// # Errors
///
/// Returns a catalog, format-mismatch, compaction-property, or timeout error.
/// Format mismatches and corrupt files fail immediately without waiting for
/// `timeout`.
pub async fn wait_for_promotion_and_disable_compaction(
    server: &LocalServer,
    tables: &[(BifrostNamespace, &str)],
    expected: DataFormat,
    timeout: Duration,
) -> super::Result<()> {
    let [setup] = server.tenants() else {
        return Err("setup provisioned one tenant".into());
    };
    let tenant: DataTenantId = setup.tenant_id.parse()?;
    let catalog = operator_catalog(server).await?;
    let root = server.storage_dir();
    let started = Instant::now();

    loop {
        let mut pending = Vec::new();
        for &(namespace, name) in tables {
            let qualified = qualified_table_name(namespace, name);
            let binding = TenantTableBinding::resolve((tenant, TableRef::new(namespace, name)))?;
            let table = catalog
                .iceberg_catalog()
                .load_table(&binding.table_ident())
                .await?;
            let promoted = load_promoted_entries(&table).await?;
            let disk = table_files(&root, &qualified);
            match verify_promoted_files(&qualified, &root, expected, &promoted, &disk) {
                Ok(_) => {}
                Err(PromotionError::Pending(detail)) => pending.push(detail),
                Err(PromotionError::Mismatch(detail)) => return Err(detail.into()),
            }
        }
        if pending.is_empty() {
            break;
        }
        if started.elapsed() >= timeout {
            return Err(format!(
                "tables not promoted after {}s: {}",
                timeout.as_secs(),
                pending.join("; ")
            )
            .into());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    for &(namespace, name) in tables {
        disable_compaction(&catalog, tenant, namespace, name).await?;
    }

    for &(namespace, name) in tables {
        let count =
            verify_table_promotion(&catalog, tenant, namespace, name, &root, expected).await?;
        tracing::info!(
            table = %qualified_table_name(namespace, name),
            files = count,
            format = ?expected,
            "verified promoted Iceberg table with compaction disabled"
        );
    }

    Ok(())
}

/// Verifies one Iceberg table's current snapshot manifests, physical file
/// footers, disk-file coverage, and `wyrd.forge.enable-compaction=false`
/// property.
///
/// # Errors
///
/// Returns an error when compaction is not disabled, no active promoted
/// manifest entries exist, any disk file is unpromoted, or any manifest entry
/// disagrees with `expected` or its physical file footer.
pub async fn verify_table_promotion(
    catalog: &BifrostCatalog,
    tenant: DataTenantId,
    namespace: BifrostNamespace,
    name: &str,
    storage_root: &Path,
    expected: DataFormat,
) -> super::Result<usize> {
    let qualified = qualified_table_name(namespace, name);
    let binding = TenantTableBinding::resolve((tenant, TableRef::new(namespace, name)))?;
    let table = catalog
        .iceberg_catalog()
        .load_table(&binding.table_ident())
        .await?;
    let compaction = table
        .metadata()
        .properties()
        .get(ENABLE_COMPACTION)
        .map(String::as_str);
    if compaction != Some("false") {
        return Err(format!(
            "{qualified}: expected `{ENABLE_COMPACTION}=false`, found `{compaction:?}`"
        )
        .into());
    }
    let promoted = load_promoted_entries(&table).await?;
    let disk = table_files(storage_root, &qualified);
    verify_promoted_files(&qualified, storage_root, expected, &promoted, &disk)
        .map_err(|error| error.into_message().into())
}

/// Distinction between still-pending Forge promotion and a fatal format or
/// physical-file mismatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromotionError {
    /// Hot-published files are still waiting for Forge promotion into Iceberg.
    Pending(String),
    /// A promoted manifest entry or physical file violates the expected format.
    Mismatch(String),
}

impl PromotionError {
    /// Returns the human-readable failure message.
    #[must_use]
    pub fn into_message(self) -> String {
        match self {
            Self::Pending(detail) | Self::Mismatch(detail) => detail,
        }
    }
}

/// Proves that `promoted_entries` is non-empty, that every entry's declared
/// Iceberg `DataFileFormat`, extension, and physical header/footer match
/// `expected`, and that every published file in `disk_files` is present in
/// `promoted_entries`.
///
/// # Errors
///
/// Returns [`PromotionError::Pending`] when no promoted entries exist yet or
/// when a published file on disk is not yet in the current Iceberg snapshot,
/// and [`PromotionError::Mismatch`] when a manifest entry's declared format,
/// path, extension, or physical file footer disagrees with `expected`.
pub fn verify_promoted_files(
    table_name: &str,
    storage_root: &Path,
    expected: DataFormat,
    promoted_entries: &[(DataFileFormat, String)],
    disk_files: &[PathBuf],
) -> Result<usize, PromotionError> {
    if promoted_entries.is_empty() {
        return Err(PromotionError::Pending(format!(
            "{table_name}: no promoted Iceberg manifest entries ({} hot-published file(s) on disk)",
            disk_files.len()
        )));
    }

    let mut promoted_paths = BTreeSet::new();
    for (declared, file_path) in promoted_entries {
        let parsed = DataFormat::from_iceberg(*declared).map_err(|detail| {
            PromotionError::Mismatch(format!("{table_name}: {file_path}: {detail}"))
        })?;
        if parsed != expected {
            return Err(PromotionError::Mismatch(format!(
                "{table_name}: manifest declares `{declared:?}` for {file_path}, expected `{expected:?}`"
            )));
        }
        let local_path = resolve_local_path(storage_root, file_path)
            .map_err(|detail| PromotionError::Mismatch(format!("{table_name}: {detail}")))?;
        let ext_format = DataFormat::from_extension(&local_path)
            .map_err(|detail| PromotionError::Mismatch(format!("{table_name}: {detail}")))?;
        if ext_format != expected {
            return Err(PromotionError::Mismatch(format!(
                "{table_name}: promoted path {} has extension `{}` instead of `{}`",
                local_path.display(),
                ext_format.extension(),
                expected.extension()
            )));
        }
        let footer = inspect_data_file(&local_path).map_err(|detail| {
            PromotionError::Mismatch(format!(
                "{table_name}: physical footer proof failed for {file_path}: {detail}"
            ))
        })?;
        if footer.format != expected {
            return Err(PromotionError::Mismatch(format!(
                "{table_name}: physical format `{:?}` for {} disagrees with expected `{expected:?}`",
                footer.format,
                local_path.display()
            )));
        }
        promoted_paths.insert(canonical_or_owned(&local_path));
    }

    for disk_path in disk_files {
        let canonical = canonical_or_owned(disk_path);
        if !promoted_paths.contains(&canonical) {
            return Err(PromotionError::Pending(format!(
                "{table_name}: unpromoted hot-published file on disk: {}",
                disk_path.display()
            )));
        }
    }

    Ok(promoted_entries.len())
}

/// Loads all alive `(DataFileFormat, file_path)` entries from `table`'s
/// current Iceberg snapshot manifests; returns an empty vector when the table
/// has no snapshot yet.
///
/// # Errors
///
/// Returns an Iceberg manifest-list or manifest read failure.
async fn load_promoted_entries(table: &Table) -> super::Result<Vec<(DataFileFormat, String)>> {
    let Some(snapshot) = table.metadata().current_snapshot() else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::new();
    let manifests = table.manifest_list_reader(snapshot).load().await?;
    for manifest_file in manifests.entries() {
        let manifest = manifest_file.load_manifest(table.file_io()).await?;
        for entry in manifest.entries().iter().filter(|entry| entry.is_alive()) {
            let data_file = entry.data_file();
            entries.push((data_file.file_format(), data_file.file_path().to_owned()));
        }
    }
    Ok(entries)
}

/// Resolves an Iceberg manifest `file_path` (a `file://` URL, absolute path,
/// or store-relative path) onto the local filesystem under `storage_root`.
///
/// # Errors
///
/// Returns an error for a malformed or non-local `file://` URL.
fn resolve_local_path(storage_root: &Path, file_path: &str) -> Result<PathBuf, String> {
    if file_path.starts_with("file://") {
        let url = url::Url::parse(file_path)
            .map_err(|error| format!("invalid Iceberg file URL `{file_path}`: {error}"))?;
        url.to_file_path()
            .map_err(|()| format!("Iceberg file URL `{file_path}` is not a local path"))
    } else {
        let path = Path::new(file_path);
        if path.is_absolute() {
            Ok(path.to_path_buf())
        } else {
            Ok(storage_root.join(file_path.trim_start_matches('/')))
        }
    }
}

/// Returns `path` canonicalized when possible, or cloned as-is when not.
fn canonical_or_owned(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Returns the `bifrost.<namespace>.<name>` identifier used by `table_files`.
fn qualified_table_name(namespace: BifrostNamespace, name: &str) -> String {
    format!("bifrost.{}.{name}", namespace.as_str())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{Int64Array, RecordBatch};
    use arrow::datatypes::{DataType, Field, Schema};
    use parquet::arrow::ArrowWriter;

    use super::*;

    /// Writes a two-row Parquet file at `path`.
    fn write_parquet(path: &Path) {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "event_id",
            DataType::Int64,
            false,
        )]));
        let batch =
            RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(vec![1, 2]))])
                .expect("batch");
        let file = std::fs::File::create(path).expect("create parquet");
        let mut writer = ArrowWriter::try_new(file, schema, None).expect("writer");
        writer.write(&batch).expect("write");
        writer.close().expect("close");
    }

    /// `verify_promoted_files` accepts a promoted Parquet snapshot matching
    /// disk files, and refuses hot-only tables, partially promoted tables,
    /// corrupt physical files, and format/extension mismatches.
    ///
    /// # Panics
    ///
    /// Panics when a valid state is rejected or an invalid state is accepted.
    #[test]
    fn promotion_proof_accepts_promoted_parquet_and_refuses_hot_only_or_corrupt() {
        let root = tempfile::tempdir().expect("store");
        let data_dir = root.path().join("tenants/t/datasets/events/data");
        std::fs::create_dir_all(&data_dir).expect("data dir");

        let part_a = data_dir.join("part-a.parquet");
        write_parquet(&part_a);
        let url_a = url::Url::from_file_path(&part_a)
            .expect("file url")
            .to_string();

        // 1. Valid promoted table passes.
        assert_eq!(
            verify_promoted_files(
                "bifrost.datasets.events",
                root.path(),
                DataFormat::Parquet,
                &[(DataFileFormat::Parquet, url_a.clone())],
                std::slice::from_ref(&part_a),
            ),
            Ok(1)
        );

        // 2. Hot-only table (disk files present, no promoted Iceberg manifest entries) is refused.
        assert!(matches!(
            verify_promoted_files(
                "bifrost.datasets.events",
                root.path(),
                DataFormat::Parquet,
                &[],
                std::slice::from_ref(&part_a),
            ),
            Err(PromotionError::Pending(_))
        ));

        // 3. Partially promoted table (one file promoted, another hot-only on disk) is refused.
        let part_b = data_dir.join("part-b.parquet");
        write_parquet(&part_b);
        assert!(matches!(
            verify_promoted_files(
                "bifrost.datasets.events",
                root.path(),
                DataFormat::Parquet,
                &[(DataFileFormat::Parquet, url_a)],
                &[part_a, part_b],
            ),
            Err(PromotionError::Pending(_))
        ));

        // 4. Corrupt physical bytes at a promoted `.parquet` manifest path are refused as Mismatch.
        let corrupt = data_dir.join("corrupt.parquet");
        std::fs::write(&corrupt, b"not parquet").expect("write corrupt");
        let corrupt_url = url::Url::from_file_path(&corrupt)
            .expect("file url")
            .to_string();
        assert!(matches!(
            verify_promoted_files(
                "bifrost.datasets.events",
                root.path(),
                DataFormat::Parquet,
                &[(DataFileFormat::Parquet, corrupt_url)],
                &[corrupt],
            ),
            Err(PromotionError::Mismatch(_))
        ));

        // 5. Unsupported declared Iceberg format (e.g. Avro) is refused as Mismatch.
        let part_c = data_dir.join("part-c.parquet");
        write_parquet(&part_c);
        let url_c = url::Url::from_file_path(&part_c)
            .expect("file url")
            .to_string();
        assert!(matches!(
            verify_promoted_files(
                "bifrost.datasets.events",
                root.path(),
                DataFormat::Parquet,
                &[(DataFileFormat::Avro, url_c)],
                &[part_c],
            ),
            Err(PromotionError::Mismatch(_))
        ));
    }

    /// `is_data_object` accepts `.parquet` and `.vortex` and ignores metadata
    /// JSON and files without an extension.
    ///
    /// # Panics
    ///
    /// Panics when classification drifts.
    #[test]
    fn is_data_object_matches_parquet_and_vortex_only() {
        assert!(is_data_object(Path::new("a.parquet")));
        assert!(is_data_object(Path::new("b.vortex")));
        assert!(!is_data_object(Path::new("v1.metadata.json")));
        assert!(!is_data_object(Path::new("manifest.avro")));
        assert!(!is_data_object(Path::new("no_extension")));
    }
}
