//! `dev-seed`: development-only seeder that appends realistic multi-hour
//! historical verification executions and Browser RUM events into a running
//! `mise run dev:full` instance without restarting `wyrd-server` or acquiring
//! `.wyrd/bifrost/.lock`.
//!
//! Connects directly to the running PostgreSQL database (via `--database-url`,
//! `WYRD_DATABASE_URL`, or auto-discovery of the newest running
//! `wyrd-test-*-postgres-1` container), resolves the target tenant's real
//! registered Verifier, Subject, and Service Cards (including each Verifier's
//! full [`VerifierSpec`]) plus the registered `storefront` RUM application,
//! fetches real trace IDs from the running server when available, builds
//! canonical rows via [`ResultPayloadBuilder`] and canonical `bifrost.rum.events`
//! rows with per-row historical `wyrd_ingested_at` timestamps, stamps Bifrost
//! managed columns and Iceberg field IDs, writes immutable Vortex data files
//! into the local Iceberg warehouse, commits atomic Iceberg `fast_append`
//! snapshots to `bifrost.verification.execution_inputs`,
//! `bifrost.verification.execution_outputs`, `bifrost.verification.results`,
//! and `bifrost.rum.events`, and emits `NOTIFY bifrost_cut` so the running
//! server's Oracle immediately serves the new historical data.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use arrow::array::{
    ArrayRef, Int32Array, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray,
    UInt32Array,
};
use arrow::compute::{SortColumn, SortOptions, lexsort_to_indices, take_record_batch};
use arrow::datatypes::{DataType, Field, FieldRef, Schema, SchemaRef};
use bifrost_oracle::catalog::{
    BifrostCatalog, NullOrder, PhysicalPartition, SortDirection, TableDefinition, TableRef,
    TenantTableBinding,
};
use bifrost_oracle::contracts::StampedAttribution;
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::scribe::execution_lanes::{DecodeContext, stamp_correlation_columns};
use bifrost_oracle::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};
use bifrost_oracle::tables::staged::{Cell, StagedRow};
use bifrost_oracle::tables::{
    CardDescriptor, DomainTable as _, FrameDimensions, RumEventsTable, UsageHourlyTable,
    builtin_table, stamp_registered_field_ids,
};
use bifrost_oracle::vortex::evidence::iceberg_data_file;
use bifrost_oracle::vortex::{BifrostVortexWriter, VORTEX_EXTENSION, VortexWriterOptions};
use bytes::Bytes;
use chrono::{DateTime, Datelike as _, Duration as ChronoDuration, Utc};
use clap::Parser;
use iceberg::spec::{DataFile, DataFileBuilder};
use iceberg::transaction::{ApplyTransactionAction as _, Transaction};
use num_traits::ToPrimitive as _;
use object_store::ObjectStoreExt as _;
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;
use vala_sql::ValaPostgres;
use vala_sql::queries::oracle_reader_authority::{BifrostTableMaintenanceAuthority, CutTableRef};
use wyrd_queue::variant::EncodedVariant;
use wyrd_server_verification::results::{InputRecord, ResultPayloadBuilder, ResultRun};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, CardPermissionScope, PrincipalId, Sha256Hex};
use wyrd_spec::card::agent::ExecutionRoute;
use wyrd_spec::card::verifier::{
    Action, Check, CodeRuntime, InputSlot, Requirement, Step, VerifierSpec,
};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::{CardName, CardUid, ExecutionId, SlotName};
use wyrd_spec::reference::InlineableRef;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::rum::{
    RumError, RumErrorSource, RumEvent, RumEventBody, RumInitiator, RumLoadingType, RumResource,
    RumResourceOutcome, RumView, RumVital, RumVitalName, RumVitalSupport, RumVitalUnit,
};
use wyrd_spec::usage::{USAGE_METER_VERSION, UsageSource};
use wyrd_spec::vala::api::UTC_TIME_ZONE;
use wyrd_spec::vala::ids::{RunId, TraceId};
use wyrd_spec::vala::managed_columns::{
    RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID, WYRD_INGESTED_AT,
};
use wyrd_spec::vala::{ACT_PRINCIPAL_ID, SUB_PRINCIPAL_ID};
use wyrd_spec::verification::execution::{
    CallProvenance, Citation, ExecutedOutcome, ExecutedRequirement, InputDeclaration, Locator,
    RequirementOutcome, RequirementResult, StepResult, StepStatus,
};
use wyrd_spec::verification::{TaskId, VerificationVerdict};
use wyrd_sql::WyrdPostgres;
use wyrd_sql::dsn::ResolvedDsns;
use wyrd_sql::queries::auth::owner_invitations::list_tenants;
use wyrd_sql::queries::rum::{RumApplicationRow, rum_application};
use wyrd_sql::queries::tenant_policies::{IngressBudgetWrite, sync_tenant_ingress_budget_usage};
use wyrd_storage::BackendConfig;

/// Unified boxed error type for this CLI binary.
type Failure = Box<dyn std::error::Error + Send + Sync>;

/// Maximum Iceberg CAS commit attempts per table before failing.
const MAX_COMMIT_ATTEMPTS: usize = 4;

/// Default memory budget passed to [`BifrostStoragePolicy::resolve`] for local writes.
const LOCAL_STORAGE_MEMORY_BUDGET: u64 = 512 * 1024 * 1024;

/// Default running `wyrd-server` base URL queried for real trace IDs.
const DEFAULT_SERVER_URL: &str = "http://127.0.0.1:8080";

/// Command-line options for `dev-seed`.
#[derive(Debug, Parser)]
#[command(
    name = "dev-seed",
    about = "Seed multi-hour historical verification executions into a running dev:full stack"
)]
struct SeedArgs {
    /// Lookback window in hours.
    #[arg(long, default_value_t = 6.0)]
    hours: f64,
    /// Number of evenly spaced time buckets across the window.
    #[arg(long, default_value_t = 36)]
    buckets: usize,
    /// Target tenant slug.
    #[arg(long, default_value = "dev")]
    tenant: String,
    /// Local Bifrost or storage directory (defaults to `.wyrd/bifrost`).
    #[arg(long, default_value = ".wyrd/bifrost")]
    bifrost_dir: PathBuf,
    /// Optional PostgreSQL connection URL (falls back to `WYRD_DATABASE_URL` or Docker auto-discovery).
    #[arg(long)]
    database_url: Option<String>,
    /// Running `wyrd-server` base URL for discovering live trace IDs.
    #[arg(long, env = "WYRD_PUBLIC_URL", default_value = DEFAULT_SERVER_URL)]
    server: String,
    /// Add only this many GiB of accepted ingress to today's usage accounting
    /// and quota totals, instead of verification history.
    #[arg(long)]
    ingress_gib: Option<f64>,
}

/// One active Card registered in `wyrd.cards`.
#[derive(Debug, Clone)]
struct CardRecord {
    /// Registered Card UID.
    uid: CardUid,
    /// Card kind.
    kind: CardKind,
    /// Card name.
    name: String,
    /// Card semantic version.
    version: String,
    /// Parsed [`VerifierSpec`] when `kind == CardKind::Verifier`.
    verifier_spec: Option<VerifierSpec>,
}

impl CardRecord {
    /// Build a [`CardPermissionScope`] naming this Card's family.
    ///
    /// # Errors
    /// Returns an error when the stored Card name is rejected by [`CardName::new`].
    fn family_scope(&self) -> Result<CardPermissionScope, Failure> {
        let name = CardName::new(&self.name)?;
        Ok(CardPermissionScope::family(self.kind.clone(), name))
    }

    /// Build a [`CardDescriptor`] for Bifrost shared-dimension stamping.
    fn descriptor(&self) -> CardDescriptor {
        CardDescriptor {
            kind: self.kind.clone(),
            name: self.name.clone(),
            version: self.version.clone(),
        }
    }
}

/// One realistic verification scenario pairing real registered Cards with the
/// Verifier Card's actual [`VerifierSpec`].
#[derive(Debug, Clone)]
struct SeedScenario {
    /// Verifier Card executed.
    verifier: CardRecord,
    /// Registered Verifier specification (inputs, steps, requirements).
    spec: VerifierSpec,
    /// Subject Card verified.
    subject: CardRecord,
    /// Subject family scope for `subject_kind` and `subject_name`.
    subject_scope: CardPermissionScope,
    /// Optional owning Service Card stamped as `workload_card_uid` and `service_name`.
    owner_service: Option<CardRecord>,
    /// Deployment environment tag (`production` or `staging`).
    environment: &'static str,
    /// Typical execution latency in milliseconds.
    base_duration_ms: u64,
    /// Base failure probability outside incident buckets.
    base_fail_rate: f64,
}

/// Candidate pairing between a named Verifier and optional Subject/Service Cards.
struct ScenarioTemplate {
    /// Verifier Card name to look up.
    verifier_name: &'static str,
    /// Preferred Subject Card.
    subject: Option<CardRecord>,
    /// Preferred owning Service Card.
    owner: Option<CardRecord>,
    /// Deployment environment tag (`production` or `staging`).
    environment: &'static str,
    /// Typical execution latency in milliseconds.
    base_duration_ms: u64,
    /// Base failure probability outside incident buckets.
    base_fail_rate: f64,
}

/// Container for all staged rows generated across the three verification tables.
#[derive(Default)]
struct SeedBatchSet {
    /// Rows destined for `bifrost.verification.execution_inputs`.
    inputs: Vec<StagedRow>,
    /// Rows destined for `bifrost.verification.execution_outputs`.
    outputs: Vec<StagedRow>,
    /// Rows destined for `bifrost.verification.results`.
    results: Vec<StagedRow>,
    /// Count of passed executions generated.
    passed: usize,
    /// Count of failed executions generated.
    failed: usize,
    /// Count of inconclusive executions generated.
    inconclusive: usize,
    /// Most recent failed `policy-review` `(execution_id, result_id)` pair for quick inspection.
    featured_policy_review: Option<(ExecutionId, String)>,
}

/// Default Browser RUM application name seeded by `scripts/dev/seed-history.py`.
const DEFAULT_RUM_APP_NAME: &str = "storefront";

/// Session sample rate stamped onto seeded Browser RUM events (matching `c-light.png`).
const RUM_SAMPLE_RATE: f64 = 0.25;

/// Staged row schema for `bifrost.rum.events`: the table's authored fields plus
/// the workload, subject, and run columns Scribe attributes rows by.
static RUM_EVENT_SCHEMA: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut fields = RumEventsTable::arrow_fields();
    fields.extend(
        [WORKLOAD_CARD_UID, SUBJECT_CARD_UID, RUN_ID]
            .map(|name| Field::new(name, DataType::Utf8, true)),
    );
    Arc::new(Schema::new(fields))
});

/// Registered Browser RUM application and its active owning Service Card.
struct RumAppContext {
    /// Stored `wyrd.rum_applications` row for `storefront`.
    application: RumApplicationRow,
    /// Active Service Card matching `application.service_name`.
    service_card: CardRecord,
}

/// One live trace (and optional root span id) fetched from the running server.
#[derive(Debug, Clone)]
struct LiveTrace {
    /// W3C trace identifier.
    trace_id: TraceId,
    /// Optional 16-hex root span identifier from Observe search.
    span_id: Option<String>,
}

/// Container for staged rows and per-row historical ingestion timestamps for
/// `bifrost.rum.events`.
#[derive(Default)]
struct RumSeedBatch {
    /// Rows destined for `bifrost.rum.events`.
    rows: Vec<StagedRow>,
    /// Historical `wyrd_ingested_at` microseconds corresponding 1-to-1 with `rows`.
    ingested_micros: Vec<i64>,
    /// Number of synthetic browser sessions generated.
    sessions: usize,
    /// Number of browser error events generated.
    errors: usize,
}

/// How `wyrd_ingested_at` is stamped onto a seeded table batch.
enum IngestedAt<'a> {
    /// Stamp every row with a single receipt timestamp (verification tables).
    Uniform(i64),
    /// Stamp each row with its own historical timestamp (Browser RUM trends).
    PerRow(&'a [i64]),
}

/// Resolved tenant context read from PostgreSQL.
struct TenantContext {
    /// Active tenant identifier.
    tenant: DataTenantId,
    /// Principal stamped onto `sub_principal_id` and `act_principal_id`.
    principal: PrincipalId,
    /// Local Iceberg warehouse root resolved from the catalog or `--bifrost-dir`.
    warehouse_root: PathBuf,
    /// Realistic scenarios built from active Cards in the tenant.
    scenarios: Vec<SeedScenario>,
    /// Shared-dimension descriptors for every Card referenced by `scenarios` and `rum_app`.
    dimensions: FrameDimensions,
    /// Registered `storefront` Browser RUM application, when present.
    rum_app: Option<RumAppContext>,
}

/// Owner of Iceberg Vortex appends and Oracle cut notifications for `dev-seed`.
struct BifrostAppender {
    /// Iceberg SQL catalog bound to the local warehouse.
    catalog: BifrostCatalog,
    /// Tenant PostgreSQL pool for `NOTIFY bifrost_cut`.
    vala_pg: ValaPostgres,
    /// Authenticated tenant being seeded.
    tenant: DataTenantId,
    /// Principal stamped onto seeded rows.
    principal: PrincipalId,
    /// Shared Card descriptors stamped into shared dimension columns.
    dimensions: FrameDimensions,
    /// Unique identifier for this seeding invocation's data-file paths.
    seed_run_id: Uuid,
    /// Warehouse URI prefix (`file://<root>`).
    warehouse_prefix: String,
}

impl BifrostAppender {
    /// Open a direct Iceberg catalog handle over `warehouse_root` without touching
    /// Scribe's `.lock` file.
    ///
    /// # Errors
    /// Returns an error when local object storage or the Iceberg SQL catalog cannot be initialized.
    async fn open(
        dsns: &ResolvedDsns,
        vala_pg: ValaPostgres,
        ctx: &TenantContext,
    ) -> Result<Self, Failure> {
        let policy = BifrostStoragePolicy::resolve(
            BifrostStorageConfig::default(),
            LOCAL_STORAGE_MEMORY_BUDGET,
            false,
        )?;
        let backend = BackendConfig::Local {
            root: ctx.warehouse_root.clone(),
        };
        let storage = Arc::new(BifrostStorage::new(&backend, policy)?);
        let warehouse_prefix = format!("file://{}", ctx.warehouse_root.display());
        let catalog =
            BifrostCatalog::new(dsns.catalog().expose_secret(), storage, vala_pg.clone()).await?;
        Ok(Self {
            catalog,
            vala_pg,
            tenant: ctx.tenant,
            principal: ctx.principal,
            dimensions: ctx.dimensions.clone(),
            seed_run_id: Uuid::now_v7(),
            warehouse_prefix,
        })
    }

    /// Stamp, partition, sort, write Vortex objects, fast-append to Iceberg,
    /// and announce `NOTIFY bifrost_cut` for one built-in table.
    ///
    /// When `skip_if_missing` is `true` and the physical Iceberg table has not
    /// been created yet, logs a skip notice and returns `Ok(0)`.
    ///
    /// # Errors
    /// Returns an error when batch projection, stamping, Vortex encoding,
    /// object writes, Iceberg commit, or cut announcement fails.
    async fn append_table(
        &self,
        namespace: BifrostNamespace,
        table_name: &str,
        staged_rows: &[StagedRow],
        ingested_at: IngestedAt<'_>,
        skip_if_missing: bool,
    ) -> Result<usize, Failure> {
        if staged_rows.is_empty() {
            return Ok(0);
        }
        let raw_batch = StagedRow::project(staged_rows)?;
        self.append_batch(
            namespace,
            table_name,
            &raw_batch,
            ingested_at,
            skip_if_missing,
        )
        .await
    }

    /// [`Self::append_table`] for rows already encoded as the table's authored
    /// columns.
    ///
    /// # Errors
    /// As [`Self::append_table`].
    async fn append_batch(
        &self,
        namespace: BifrostNamespace,
        table_name: &str,
        raw_batch: &RecordBatch,
        ingested_at: IngestedAt<'_>,
        skip_if_missing: bool,
    ) -> Result<usize, Failure> {
        let table_ref = TableRef::new(namespace, table_name);
        let fqn = table_ref.fqn();
        let binding = TenantTableBinding::resolve((self.tenant, table_ref))?;
        if skip_if_missing
            && !self
                .catalog
                .iceberg_catalog()
                .table_exists(&binding.table_ident())
                .await?
        {
            println!(
                "dev-seed     skipping {fqn}: table not yet registered in Iceberg catalog (run scripts/dev/seed-history.py first)"
            );
            return Ok(0);
        }
        let physical = self
            .catalog
            .iceberg_catalog()
            .load_table(&binding.table_ident())
            .await?;
        let table_def = TableDefinition::of_metadata(&fqn, physical.metadata())?;
        let namespace_segment = namespace
            .as_str()
            .strip_prefix("bifrost.")
            .unwrap_or_else(|| namespace.as_str());
        let builtin = builtin_table(namespace_segment, table_name)
            .ok_or_else(|| format!("missing built-in table definition for {fqn}"))?;

        let attributed = attach_attribution(raw_batch, self.principal)?;
        let card_scope: Vec<CardUid> = self
            .dimensions
            .cards
            .iter()
            .map(|(uid, _)| uid.clone())
            .collect();
        let request_id = RequestId::now_v7();
        let receipt_micros = match ingested_at {
            IngestedAt::Uniform(micros) => micros,
            IngestedAt::PerRow(micros) => micros
                .first()
                .copied()
                .unwrap_or_else(|| Utc::now().timestamp_micros()),
        };
        let decode_ctx = DecodeContext {
            attribution: StampedAttribution::Rows,
            workload: None,
            card_scope: Some(&card_scope),
            dimensions: Some(&self.dimensions),
            expected_schema_fingerprint: None,
            request_id: &request_id,
            receipt_micros,
            definition: Some(builtin),
            registered_schema: Some(&table_def.schema),
            conform: None,
        };
        let stamped = stamp_correlation_columns(&attributed, &decode_ctx)?;
        let stamped = match ingested_at {
            IngestedAt::Uniform(_) => stamped,
            IngestedAt::PerRow(per_row_micros) => replace_ingested_at(&stamped, per_row_micros)?,
        };
        let stamped = stamp_registered_field_ids(&stamped, &table_def.schema)?;
        let partitions = split_by_partition(&stamped, &table_def)?;

        let table_location = physical
            .metadata()
            .location()
            .trim_end_matches('/')
            .to_owned();
        let mut data_files = Vec::with_capacity(partitions.len());
        for (ordinal, (partition, part_batch)) in partitions.into_iter().enumerate() {
            let sorted_batch = sort_batch_for_layout(&part_batch, &table_def)?;
            let data_file = self
                .write_vortex_file(
                    &table_location,
                    &table_def,
                    &partition,
                    u32::try_from(ordinal)?,
                    &sorted_batch,
                )
                .await?;
            data_files.push(data_file);
        }

        self.commit_fast_append(&binding, physical, data_files)
            .await?;
        self.announce_cut(&binding).await?;
        Ok(raw_batch.num_rows())
    }

    /// Encode one partition batch as a sealed Bifrost Vortex object and write it
    /// to the local warehouse object store.
    ///
    /// # Errors
    /// Returns an error when Vortex encoding, seal verification, object write,
    /// or Iceberg `DataFile` construction fails.
    async fn write_vortex_file(
        &self,
        table_location: &str,
        table_def: &TableDefinition,
        partition: &PhysicalPartition,
        ordinal: u32,
        batch: &RecordBatch,
    ) -> Result<DataFile, Failure> {
        let file_uuid = Uuid::now_v7();
        let time_segment = partition.time().as_path_components();
        let uri = format!(
            "{table_location}/data/dev-seed/{}/{time_segment}/{ordinal:05}-{file_uuid}.{VORTEX_EXTENSION}",
            self.seed_run_id
        );
        let relative_key = relativize_uri(&self.warehouse_prefix, &uri)?;
        let sort_key_names: Vec<String> = table_def
            .layout
            .sort_keys()
            .iter()
            .map(|key| key.column.clone())
            .collect();
        let schema = batch.schema();
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::<u8>::new(),
            schema.as_ref(),
            &uri,
            VortexWriterOptions {
                time_column: Some(table_def.layout.time_column()),
                sort_keys: &sort_key_names,
                bloom_columns: table_def.layout.bloom_columns(),
                row_block_size: None,
                compression_preset: None,
                parallel_encode: false,
                shared_onpair_parsers: None,
                two_layer_compact: true,
            },
        )?;
        writer.write(batch)?;
        let (summary, seal, bytes) = writer.finish(self.tenant, None)?;
        let file_size = u64::try_from(bytes.len())?;
        if file_size == 0 {
            return Err(format!("sealed Vortex file {uri} is empty").into());
        }
        seal.verify(&uri, schema.as_ref())?;

        let object_path = object_store::path::Path::from(relative_key.as_str());
        self.catalog
            .storage()
            .objects()
            .put(&object_path, Bytes::from(bytes).into())
            .await?;

        let base_df = iceberg_data_file(schema.as_ref(), summary.footer(), &uri, file_size)?;
        let mut builder = DataFileBuilder::default();
        builder
            .content(base_df.content_type())
            .file_path(base_df.file_path().to_owned())
            .file_format(base_df.file_format())
            .partition(partition.iceberg_struct())
            .record_count(base_df.record_count())
            .file_size_in_bytes(base_df.file_size_in_bytes())
            .column_sizes(base_df.column_sizes().clone())
            .value_counts(base_df.value_counts().clone())
            .null_value_counts(base_df.null_value_counts().clone())
            .lower_bounds(base_df.lower_bounds().clone())
            .upper_bounds(base_df.upper_bounds().clone())
            .split_offsets(None)
            .partition_spec_id(table_def.spec_id)
            .sort_order_id(table_def.sort_order_id);
        Ok(builder.build()?)
    }

    /// Commit `data_files` via Iceberg `fast_append`, retrying on CAS conflicts
    /// against concurrent Forge commits.
    ///
    /// # Errors
    /// Returns an error when the Iceberg transaction fails or exhausts retries.
    async fn commit_fast_append(
        &self,
        binding: &TenantTableBinding,
        mut table: iceberg::table::Table,
        data_files: Vec<DataFile>,
    ) -> Result<(), Failure> {
        let catalog = self.catalog.iceberg_catalog();
        for attempt in 0..MAX_COMMIT_ATTEMPTS {
            let tx = Transaction::new(&table);
            let action = tx
                .fast_append()
                .with_check_duplicate(true)
                .add_data_files(data_files.clone());
            let applied = action.apply(tx)?;
            match applied.commit(catalog.as_ref()).await {
                Ok(_) => return Ok(()),
                Err(error)
                    if error.kind() == iceberg::ErrorKind::CatalogCommitConflicts
                        && attempt + 1 < MAX_COMMIT_ATTEMPTS =>
                {
                    tokio::time::sleep(Duration::from_millis(
                        100 * u64::try_from(attempt + 1).unwrap_or(1),
                    ))
                    .await;
                    table = catalog.load_table(&binding.table_ident()).await?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(format!(
            "exhausted Iceberg commit retries for {}",
            binding.table_ref.fqn()
        )
        .into())
    }

    /// Emit `NOTIFY bifrost_cut` so the running `wyrd-server` invalidates its
    /// Oracle `CutCache` immediately.
    ///
    /// # Errors
    /// Returns an error when the tenant transaction or notification fails.
    async fn announce_cut(&self, binding: &TenantTableBinding) -> Result<(), Failure> {
        let mut conn = self.vala_pg.tenant_conn(self.tenant).await?;
        let mut authority = BifrostTableMaintenanceAuthority::new(&mut conn);
        authority
            .announce_cut_change(CutTableRef {
                namespace_name: &binding.logical_namespace,
                table_name: &binding.table_name,
            })
            .await?;
        conn.commit().await?;
        Ok(())
    }
}

/// Resolve tenant and platform PostgreSQL DSNs from `--database-url`,
/// `WYRD_DATABASE_URL`, or auto-discovery of the newest running
/// `wyrd-test-*-postgres-1` Docker container.
///
/// # Errors
/// Returns an error when no running database can be discovered or parsed.
fn resolve_dsns(cli_database_url: Option<&str>) -> Result<ResolvedDsns, Failure> {
    let explicit_app = cli_database_url
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            std::env::var("WYRD_DATABASE_URL")
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        });

    if let Some(app_url) = explicit_app {
        let platform_url = std::env::var("WYRD_PLATFORM_DATABASE_URL")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .or_else(|| derive_dev_platform_dsn(&app_url));
        return Ok(ResolvedDsns::resolve(Some(app_url), platform_url)?);
    }

    let port = discover_test_postgres_port()?;
    let app_url = format!("postgres://wyrd_tenant:wyrd_tenant_pw@127.0.0.1:{port}/wyrd");
    let platform_url = format!("postgres://wyrd_platform:wyrd_platform_pw@127.0.0.1:{port}/wyrd");
    Ok(ResolvedDsns::resolve(Some(app_url), Some(platform_url))?)
}

/// Derive the default local platform DSN when a caller supplied the default
/// `wyrd_tenant:wyrd_tenant_pw` URL without setting `WYRD_PLATFORM_DATABASE_URL`.
fn derive_dev_platform_dsn(app_url: &str) -> Option<String> {
    app_url.contains("wyrd_tenant:wyrd_tenant_pw@").then(|| {
        app_url.replace(
            "wyrd_tenant:wyrd_tenant_pw@",
            "wyrd_platform:wyrd_platform_pw@",
        )
    })
}

/// Inspect running `wyrd-test-*` Docker containers and return the published
/// host port mapped to Postgres 5432 on the newest `*-postgres-1` container.
///
/// # Errors
/// Returns an error when `docker ps` fails or no matching Postgres container is running.
fn discover_test_postgres_port() -> Result<u16, Failure> {
    let output = Command::new("docker")
        .args([
            "ps",
            "--filter",
            "name=wyrd-test-",
            "--filter",
            "status=running",
            "--format",
            "{{.CreatedAt}}\t{{.Names}}\t{{.Ports}}",
        ])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "docker ps failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    let stdout = String::from_utf8(output.stdout)?;
    let cwd_hint = std::env::current_dir().ok().and_then(|dir| {
        dir.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    });
    let mut candidates: Vec<(bool, &str, &str, u16)> = Vec::new();
    for line in stdout.lines() {
        let mut parts = line.split('\t');
        let (Some(created_at), Some(name), Some(ports)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if !name.contains("postgres") {
            continue;
        }
        if let Some(port) = extract_published_postgres_port(ports) {
            let matches_workspace = cwd_hint
                .as_deref()
                .is_some_and(|hint| !hint.is_empty() && name.contains(hint));
            candidates.push((matches_workspace, created_at, name, port));
        }
    }
    // Prefer containers matching this workspace's directory name, then newest CreatedAt.
    candidates.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| right.1.cmp(left.1))
            .then_with(|| left.2.cmp(right.2))
    });
    let Some((_, _, name, port)) = candidates.first() else {
        return Err(
            "no running wyrd-test-*-postgres-1 container found; start `mise run dev:full` or pass --database-url"
                .into(),
        );
    };
    println!("dev-seed     discovered Postgres container {name} on 127.0.0.1:{port}");
    Ok(*port)
}

/// Extract the host port mapped to container port `5432/tcp` from a Docker
/// `Ports` column (e.g. `127.0.0.1:34193->5432/tcp`).
fn extract_published_postgres_port(ports: &str) -> Option<u16> {
    for mapping in ports.split(',') {
        let entry = mapping.trim();
        let Some((host_side, container_side)) = entry.split_once("->") else {
            continue;
        };
        if !container_side.starts_with("5432/") {
            continue;
        }
        let port_str = host_side.rsplit(':').next()?;
        if let Ok(port) = port_str.parse::<u16>() {
            return Some(port);
        }
    }
    None
}

/// Load a development API key from `WYRD_API_KEY` or the Wyrd credentials file
/// (`$WYRD_CONFIG_HOME/credentials.toml` or `~/.config/wyrd/credentials.toml`).
fn load_dev_api_key() -> Option<String> {
    if let Ok(key) = std::env::var("WYRD_API_KEY") {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    let cred_path = if let Ok(config_home) = std::env::var("WYRD_CONFIG_HOME") {
        PathBuf::from(config_home).join("credentials.toml")
    } else if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        PathBuf::from(xdg).join("wyrd").join("credentials.toml")
    } else {
        PathBuf::from(std::env::var("HOME").ok()?)
            .join(".config")
            .join("wyrd")
            .join("credentials.toml")
    };
    let text = std::fs::read_to_string(cred_path).ok()?;
    text.lines()
        .find_map(|line| line.trim().strip_prefix("api_key = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .map(str::to_owned)
}

/// Fetch real recent [`LiveTrace`] references from the running `wyrd-server`'s
/// Observe trace search endpoint so seeded executions and Browser RUM resources
/// link directly to real traces (`Open trace ->`). Falls back gracefully to an
/// empty list when the server or credentials are unavailable.
async fn fetch_live_traces(server_url: &str, tenant_slug: &str, hours: f64) -> Vec<LiveTrace> {
    let Some(api_key) = load_dev_api_key() else {
        return Vec::new();
    };
    let base = server_url.trim_end_matches('/');
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return Vec::new();
    };
    let Ok(token_resp) = client
        .post(format!("{base}/auth/token"))
        .form(&[
            ("client_id", "wyrd-cli"),
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", api_key.as_str()),
            ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
        ])
        .send()
        .await
    else {
        return Vec::new();
    };
    if !token_resp.status().is_success() {
        return Vec::new();
    }
    let Ok(token_json) = token_resp.json::<Value>().await else {
        return Vec::new();
    };
    let Some(access_token) = token_json.get("access_token").and_then(Value::as_str) else {
        return Vec::new();
    };

    let now = Utc::now();
    #[expect(
        clippy::cast_possible_truncation,
        reason = "bounded dev lookback hours in seconds fits i64"
    )]
    let lookback_secs = (hours * 3600.0).round() as i64;
    let from = (now - ChronoDuration::seconds(lookback_secs.max(3600) + 600)).to_rfc3339();
    let to = (now + ChronoDuration::minutes(5)).to_rfc3339();
    let Ok(search_resp) = client
        .post(format!(
            "{base}/v1/tenants/{tenant_slug}/observe/traces/search"
        ))
        .header("X-Wyrd-Access-Token", format!("Bearer {access_token}"))
        .json(&json!({ "from": from, "to": to, "limit": 50 }))
        .send()
        .await
    else {
        return Vec::new();
    };
    if !search_resp.status().is_success() {
        return Vec::new();
    }
    let Ok(search_json) = search_resp.json::<Value>().await else {
        return Vec::new();
    };
    search_json
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let hex = item.get("trace_id").and_then(Value::as_str)?;
            let trace_id = TraceId::from_hex(hex).ok()?;
            let span_id = item
                .get("root_span_id")
                .or_else(|| item.get("span_id"))
                .and_then(Value::as_str)
                .filter(|raw| {
                    raw.len() == 16
                        && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                        && raw.bytes().any(|b| b != b'0')
                })
                .map(str::to_owned);
            Some(LiveTrace { trace_id, span_id })
        })
        .collect()
}

/// The active tenant called `slug` and the principal its seeded rows name: its
/// first User, or its system principal.
///
/// # Errors
/// Returns an error when the tenant does not exist or a PostgreSQL read fails.
async fn resolve_tenant(
    wyrd_pg: &WyrdPostgres,
    slug: &str,
) -> Result<(DataTenantId, PrincipalId), Failure> {
    let operator = wyrd_pg
        .operator_pool()
        .ok_or("platform operator pool is required to resolve tenant slug and Iceberg catalog")?;
    let tenants = list_tenants(&operator, None, None, None, None).await?;
    let tenant_row = tenants
        .into_iter()
        .map(|row| row.tenant)
        .find(|row| row.slug == slug && row.status == "active")
        .ok_or_else(|| format!("active tenant '{slug}' not found in platform.tenants"))?;
    let tenant = DataTenantId::new(tenant_row.data_tenant_id)?;

    let mut conn = wyrd_pg.tenant_conn(tenant).await?;
    let admin_user: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM wyrd.auth_users ORDER BY created_at ASC LIMIT 1")
            .fetch_optional(&mut **conn.transaction())
            .await?;
    let principal = if let Some(id) = admin_user {
        PrincipalId::new(id)
    } else {
        let system = wyrd_sql::queries::auth::system_principal_id(&mut conn).await?;
        PrincipalId::new(system.unwrap_or_else(Uuid::now_v7))
    };
    conn.commit().await?;
    Ok((tenant, principal))
}

/// Look up the target tenant, admin principal, active Cards (including full
/// [`VerifierSpec`] definitions), and local Iceberg warehouse root from
/// PostgreSQL.
///
/// # Errors
/// Returns an error when the tenant does not exist, has no active Verifier Cards,
/// or a PostgreSQL read fails.
async fn load_tenant_context(
    wyrd_pg: &WyrdPostgres,
    slug: &str,
    bifrost_dir: &Path,
) -> Result<TenantContext, Failure> {
    let operator = wyrd_pg
        .operator_pool()
        .ok_or("platform operator pool is required to resolve tenant slug and Iceberg catalog")?;
    let (tenant, principal) = resolve_tenant(wyrd_pg, slug).await?;
    let mut conn = wyrd_pg.tenant_conn(tenant).await?;
    let card_rows: Vec<(Uuid, String, String, String, Value)> = sqlx::query_as(
        "SELECT card_uid, kind, name, version, spec \
           FROM wyrd.cards \
          WHERE status = 'active' \
          ORDER BY kind ASC, name ASC, created_at DESC",
    )
    .fetch_all(&mut **conn.transaction())
    .await?;
    let storefront_row = rum_application(&mut conn, DEFAULT_RUM_APP_NAME).await?;
    conn.commit().await?;

    let mut latest_cards: BTreeMap<(String, String), CardRecord> = BTreeMap::new();
    for (uid, kind_raw, name, version, spec_value) in card_rows {
        let Ok(kind) = serde_json::from_value::<CardKind>(Value::String(kind_raw.clone())) else {
            continue;
        };
        let Ok(card_uid) = CardUid::from_uuid(uid) else {
            continue;
        };
        let verifier_spec = if kind == CardKind::Verifier {
            serde_json::from_value::<VerifierSpec>(spec_value).ok()
        } else {
            None
        };
        latest_cards
            .entry((kind_raw, name.clone()))
            .or_insert(CardRecord {
                uid: card_uid,
                kind,
                name,
                version,
                verifier_spec,
            });
    }
    let cards: Vec<CardRecord> = latest_cards.into_values().collect();
    let warehouse_root = resolve_warehouse_root(&operator, tenant, bifrost_dir).await?;
    let (scenarios, mut dimensions) = build_scenarios(&cards)?;

    let rum_app = storefront_row.and_then(|application| {
        let service_card = cards
            .iter()
            .find(|card| card.kind == CardKind::Service && card.name == application.service_name)
            .cloned()?;
        if !dimensions
            .cards
            .iter()
            .any(|(uid, _)| uid == &service_card.uid)
        {
            dimensions
                .cards
                .push((service_card.uid.clone(), service_card.descriptor()));
        }
        Some(RumAppContext {
            application,
            service_card,
        })
    });

    Ok(TenantContext {
        tenant,
        principal,
        warehouse_root,
        scenarios,
        dimensions,
        rum_app,
    })
}

/// Resolve the local Iceberg warehouse root from `iceberg_catalog.iceberg_tables`
/// (preferring the live server's authoritative `file://` table location) and
/// falling back to `bifrost_dir` or its sibling `storage` directory.
///
/// # Errors
/// Returns an error when the warehouse path cannot be resolved or canonicalized.
async fn resolve_warehouse_root(
    operator: &wyrd_sql::OperatorPool,
    tenant: DataTenantId,
    bifrost_dir: &Path,
) -> Result<PathBuf, Failure> {
    let table_namespace = format!("bifrost.tenants.{tenant}.verification");
    let metadata_location: Option<String> = sqlx::query_scalar(
        "SELECT metadata_location \
           FROM iceberg_catalog.iceberg_tables \
          WHERE table_namespace = $1 AND table_name = 'results' \
          LIMIT 1",
    )
    .bind(&table_namespace)
    .fetch_optional(operator.pool())
    .await?;

    if let Some(location) = metadata_location
        && let Some(path_str) = location.strip_prefix("file://")
        && let Some((root_str, _)) = path_str.split_once("/tenants/")
    {
        let root = PathBuf::from(root_str);
        if root.is_dir() {
            return Ok(root);
        }
    }

    let candidate = if bifrost_dir.join("tenants").is_dir() {
        bifrost_dir.to_path_buf()
    } else if bifrost_dir
        .parent()
        .is_some_and(|parent| parent.join("storage").join("tenants").is_dir())
    {
        bifrost_dir.parent().map_or_else(
            || bifrost_dir.to_path_buf(),
            |parent| parent.join("storage"),
        )
    } else {
        bifrost_dir.to_path_buf()
    };
    Ok(std::fs::canonicalize(&candidate).unwrap_or(candidate))
}

/// Pair real active Verifier, Subject, and Service Cards into realistic
/// verification scenarios and build the matching [`FrameDimensions`].
///
/// # Errors
/// Returns an error when no active Verifier Cards with valid specs or Subject Cards exist.
fn build_scenarios(cards: &[CardRecord]) -> Result<(Vec<SeedScenario>, FrameDimensions), Failure> {
    let find = |kind: CardKind, name: &str| -> Option<CardRecord> {
        cards
            .iter()
            .find(|card| card.kind == kind && card.name == name)
            .cloned()
    };

    let support_desk = find(CardKind::Service, "support-desk");
    let policy_desk = find(CardKind::Service, "policy-desk");
    let support_agent = find(CardKind::Agent, "support-agent");
    let reply_agent = find(CardKind::Agent, "reply-agent");
    let code_reviewer = find(CardKind::Agent, "code-reviewer");
    let example_repo = find(CardKind::Repository, "wyrd-example-py");

    // Place multi-step `policy-review` and `code-review` first so they are prominent
    // in the scenario mix and appear right at the top of `/t/dev/verify`.
    let preferred = [
        ScenarioTemplate {
            verifier_name: "policy-review",
            subject: reply_agent
                .clone()
                .or_else(|| support_agent.clone())
                .or_else(|| policy_desk.clone()),
            owner: policy_desk.clone().or_else(|| support_desk.clone()),
            environment: "production",
            base_duration_ms: 1_380,
            base_fail_rate: 0.22,
        },
        ScenarioTemplate {
            verifier_name: "code-review",
            subject: example_repo.clone().or_else(|| code_reviewer.clone()),
            owner: policy_desk.clone().or_else(|| support_desk.clone()),
            environment: "production",
            base_duration_ms: 2_250,
            base_fail_rate: 0.20,
        },
        ScenarioTemplate {
            verifier_name: "follows-policy",
            subject: support_agent.clone().or_else(|| support_desk.clone()),
            owner: support_desk.clone(),
            environment: "production",
            base_duration_ms: 540,
            base_fail_rate: 0.14,
        },
        ScenarioTemplate {
            verifier_name: "scored-review",
            subject: support_agent.clone().or_else(|| support_desk.clone()),
            owner: support_desk.clone(),
            environment: "production",
            base_duration_ms: 680,
            base_fail_rate: 0.12,
        },
        ScenarioTemplate {
            verifier_name: "nested-sweep",
            subject: reply_agent.clone().or_else(|| policy_desk.clone()),
            owner: policy_desk.clone(),
            environment: "staging",
            base_duration_ms: 960,
            base_fail_rate: 0.11,
        },
        ScenarioTemplate {
            verifier_name: "no-refund-promise",
            subject: support_agent.or_else(|| support_desk.clone()),
            owner: support_desk.clone(),
            environment: "production",
            base_duration_ms: 180,
            base_fail_rate: 0.13,
        },
        ScenarioTemplate {
            verifier_name: "tool-review",
            subject: code_reviewer.or_else(|| reply_agent.clone()),
            owner: policy_desk.clone(),
            environment: "staging",
            base_duration_ms: 490,
            base_fail_rate: 0.09,
        },
        ScenarioTemplate {
            verifier_name: "whole-trace",
            subject: support_desk.clone().or_else(|| policy_desk.clone()),
            owner: support_desk,
            environment: "production",
            base_duration_ms: 410,
            base_fail_rate: 0.10,
        },
    ];

    let mut scenarios = Vec::new();
    for template in preferred {
        let Some(verifier) = find(CardKind::Verifier, template.verifier_name) else {
            continue;
        };
        let Some(spec) = verifier.verifier_spec.clone() else {
            continue;
        };
        let Some(subject) = template.subject else {
            continue;
        };
        let subject_scope = subject.family_scope()?;
        scenarios.push(SeedScenario {
            verifier,
            spec,
            subject,
            subject_scope,
            owner_service: template.owner,
            environment: template.environment,
            base_duration_ms: template.base_duration_ms,
            base_fail_rate: template.base_fail_rate,
        });
    }

    if scenarios.is_empty() {
        let verifiers: Vec<CardRecord> = cards
            .iter()
            .filter(|card| card.kind == CardKind::Verifier && card.verifier_spec.is_some())
            .cloned()
            .collect();
        let subjects: Vec<CardRecord> = cards
            .iter()
            .filter(|card| card.kind != CardKind::Verifier)
            .cloned()
            .collect();
        if verifiers.is_empty() || subjects.is_empty() {
            return Err(
                "tenant has no active Verifier and Subject Cards to seed executions against".into(),
            );
        }
        let owner_service = cards
            .iter()
            .find(|card| card.kind == CardKind::Service)
            .cloned();
        for (idx, verifier) in verifiers.into_iter().take(6).enumerate() {
            let Some(spec) = verifier.verifier_spec.clone() else {
                continue;
            };
            let subject = subjects[idx % subjects.len()].clone();
            let subject_scope = subject.family_scope()?;
            scenarios.push(SeedScenario {
                verifier,
                spec,
                subject,
                subject_scope,
                owner_service: owner_service.clone(),
                environment: "production",
                base_duration_ms: 420,
                base_fail_rate: 0.12,
            });
        }
    }

    let mut descriptor_map: BTreeMap<String, (CardUid, CardDescriptor)> = BTreeMap::new();
    for scenario in &scenarios {
        descriptor_map.insert(
            scenario.subject.uid.as_str().to_owned(),
            (scenario.subject.uid.clone(), scenario.subject.descriptor()),
        );
        if let Some(owner) = &scenario.owner_service {
            descriptor_map.insert(
                owner.uid.as_str().to_owned(),
                (owner.uid.clone(), owner.descriptor()),
            );
        }
    }
    let dimensions = FrameDimensions {
        environment: None,
        cards: descriptor_map.into_values().collect(),
    };
    Ok((scenarios, dimensions))
}

/// Generate historical verification execution rows distributed across `buckets`
/// over the last `hours` hours, including a realistic failure and latency spike
/// around 72% through the window and guaranteed recent failed multi-step
/// `policy-review` and `code-review` executions at the top of the list.
///
/// # Errors
/// Returns an error when building any canonical [`ResultPayloadBuilder`] row fails.
fn build_historical_executions(
    scenarios: &[SeedScenario],
    trace_ids: &[TraceId],
    hours: f64,
    buckets: usize,
    now: DateTime<Utc>,
) -> Result<SeedBatchSet, Failure> {
    if !hours.is_finite() || hours <= 0.0 {
        return Err("--hours must be a positive finite number".into());
    }
    if buckets == 0 {
        return Err("--buckets must be at least 1".into());
    }
    let window_secs = (hours * 3600.0).round();
    #[expect(
        clippy::cast_possible_truncation,
        reason = "bounded dev lookback window in seconds fits i64"
    )]
    let total_secs = (window_secs as i64).max(60);
    // Keep the newest seeded execution slightly in the past so live [from, to) queries include it.
    let end_time = now - ChronoDuration::seconds(20);
    let start_time = end_time - ChronoDuration::seconds(total_secs);
    let bucket_span_ms = ((total_secs * 1_000) / i64::try_from(buckets)?).max(1_000);

    let mut set = SeedBatchSet::default();
    let spike_center = (buckets as f64) * 0.72;

    for bucket in 0..buckets {
        let bucket_start =
            start_time + ChronoDuration::milliseconds(bucket_span_ms * i64::try_from(bucket)?);
        let dist = ((bucket as f64) - spike_center) / 2.6;
        let incident = (-dist * dist).exp();
        let wave =
            0.78 + 0.28 * ((bucket as f64) * 0.43).sin() + 0.14 * ((bucket as f64) * 1.15).cos();
        let raw_count = (5.4 * wave * (1.0 + 0.38 * incident)).round();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped positive execution count per bucket fits usize"
        )]
        let exec_count = (raw_count as usize).clamp(4, 8);

        for slot in 0..exec_count {
            let scenario = select_scenario(scenarios, bucket, buckets, slot, exec_count);
            let hash = deterministic_unit(bucket, slot);
            let frac = ((slot as f64) + 0.15 + 0.65 * deterministic_unit(bucket + 17, slot + 31))
                / (exec_count as f64);
            #[expect(
                clippy::cast_possible_truncation,
                reason = "bounded offset within one bucket fits i64"
            )]
            let offset_ms = ((bucket_span_ms as f64) * frac.clamp(0.02, 0.96)) as i64;
            let recorded_at = bucket_start + ChronoDuration::milliseconds(offset_ms);
            let started_at = recorded_at
                + ChronoDuration::milliseconds(8 + i64::try_from((bucket + slot) % 35)?);

            let jitter = 0.55 + 1.25 * deterministic_unit(bucket + 53, slot + 11);
            let spike_latency = 1.0 + 1.75 * incident;
            let raw_dur = (scenario.base_duration_ms as f64) * jitter * spike_latency;
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "clamped positive duration in milliseconds fits u64"
            )]
            let duration_ms = (raw_dur.round() as u64).clamp(60, 4_800);
            let ended_at = started_at + ChronoDuration::milliseconds(i64::try_from(duration_ms)?);

            // Guarantee fresh failed multi-step executions (`policy-review` and `code-review`)
            // right at the top of `/t/dev/verify` for immediate UI inspection.
            let pinned_recent_fail = bucket + 2 >= buckets
                && slot + 2 >= exec_count
                && matches!(
                    scenario.verifier.name.as_str(),
                    "policy-review" | "code-review"
                );
            let fail_threshold = (scenario.base_fail_rate + 0.36 * incident).min(0.68);
            let inconclusive_threshold = fail_threshold + 0.06 + 0.04 * incident;
            let verdict = if pinned_recent_fail || hash < fail_threshold {
                set.failed += 1;
                VerificationVerdict::Failed
            } else if hash < inconclusive_threshold {
                set.inconclusive += 1;
                VerificationVerdict::Inconclusive
            } else {
                set.passed += 1;
                VerificationVerdict::Passed
            };

            let trace_id = pick_trace_id(trace_ids, bucket, slot)?;
            let execution_id = ExecutionId::new_v7();
            let run_id = RunId::new();
            let inputs = build_inputs(scenario, &trace_id, bucket, slot, verdict)?;
            let outcome = build_outcome(
                scenario,
                &inputs,
                &trace_id,
                verdict,
                duration_ms,
                bucket,
                slot,
            )?;

            let input_builder = ResultPayloadBuilder::new(
                ResultRun {
                    execution_id,
                    run_id: Some(&run_id),
                    verifier_version: &scenario.verifier.version,
                    card_uid: &scenario.subject.uid,
                    subject: Some(&scenario.subject_scope),
                    owner_card_uid: scenario.owner_service.as_ref().map(|card| &card.uid),
                    group_id: None,
                    deployment_environment: Some(scenario.environment),
                    binding_id: None,
                    trigger: None,
                    window: None,
                },
                &scenario.verifier.uid,
                recorded_at,
                ended_at,
            );
            let input_row = input_builder.inputs(InputRecord::Direct(&inputs))?;
            set.inputs.push(input_row.row);

            let result_builder = ResultPayloadBuilder::new(
                ResultRun {
                    execution_id,
                    run_id: Some(&run_id),
                    verifier_version: &scenario.verifier.version,
                    card_uid: &scenario.subject.uid,
                    subject: Some(&scenario.subject_scope),
                    owner_card_uid: scenario.owner_service.as_ref().map(|card| &card.uid),
                    group_id: None,
                    deployment_environment: Some(scenario.environment),
                    binding_id: None,
                    trigger: None,
                    window: None,
                },
                &scenario.verifier.uid,
                started_at,
                ended_at,
            );
            let payload = result_builder.build(&outcome)?;
            if scenario.verifier.name == "policy-review" && verdict == VerificationVerdict::Failed {
                set.featured_policy_review = Some((execution_id, payload.result_id().to_string()));
            }
            for row in payload.rows() {
                match row.table {
                    "bifrost.verification.execution_outputs" => set.outputs.push(row.row.clone()),
                    "bifrost.verification.results" => set.results.push(row.row.clone()),
                    other => {
                        return Err(format!("unexpected verification result table {other}").into());
                    }
                }
            }
        }
    }

    Ok(set)
}

/// Select which scenario runs at `(bucket, slot)`, biasing the newest slots so
/// `policy-review` and `code-review` appear near the very top of `/t/dev/verify`.
fn select_scenario(
    scenarios: &[SeedScenario],
    bucket: usize,
    buckets: usize,
    slot: usize,
    exec_count: usize,
) -> &SeedScenario {
    if bucket + 1 == buckets {
        if slot + 1 == exec_count
            && let Some(policy) = scenarios
                .iter()
                .find(|s| s.verifier.name == "policy-review")
        {
            return policy;
        }
        if slot + 2 == exec_count
            && let Some(code) = scenarios.iter().find(|s| s.verifier.name == "code-review")
        {
            return code;
        }
    }
    &scenarios[(bucket * 3 + slot * 2) % scenarios.len()]
}

/// Pick a real live [`TraceId`] when available, otherwise synthesize a
/// deterministic 32-hex [`TraceId`].
///
/// # Errors
/// Returns an error if the fallback hex digest fails [`TraceId::from_hex`].
fn pick_trace_id(trace_ids: &[TraceId], bucket: usize, slot: usize) -> Result<TraceId, Failure> {
    if !trace_ids.is_empty() {
        return Ok(trace_ids[(bucket * 7 + slot * 3) % trace_ids.len()]);
    }
    let digest = Sha256::digest(format!("wyrd-dev-seed-trace:{bucket}:{slot}").as_bytes());
    let hex_32 = hex::encode(&digest[..16]);
    Ok(TraceId::from_hex(&hex_32)?)
}

/// Deterministic pseudo-random float in `[0.0, 1.0)` for reproducible wave and
/// verdict distributions.
fn deterministic_unit(bucket: usize, slot: usize) -> f64 {
    let mut state = (bucket as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add((slot as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9))
        .wrapping_add(0x94D0_49BB_1331_11EB);
    state ^= state >> 30;
    state = state.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    state ^= state >> 27;
    state = state.wrapping_mul(0x94D0_49BB_1331_11EB);
    state ^= state >> 31;
    ((state >> 11) as f64) / ((1_u64 << 53) as f64)
}

/// Build an [`InputRecord::Direct`] map populating **every** input slot
/// declared by `scenario.spec.inputs` with a schema-conformant value matching
/// its declared [`InputSlot`] kind.
///
/// # Errors
/// Returns an error when computing a media digest fails.
fn build_inputs(
    scenario: &SeedScenario,
    trace_id: &TraceId,
    bucket: usize,
    slot: usize,
    verdict: VerificationVerdict,
) -> Result<BTreeMap<SlotName, InputDeclaration>, Failure> {
    let mut inputs = BTreeMap::new();
    let ticket_id = 42_000 + bucket * 13 + slot;

    for (slot_name, slot_def) in &scenario.spec.inputs {
        let decl = match slot_def {
            InputSlot::Trace {} => InputDeclaration::Trace {
                trace_id: *trace_id,
            },
            InputSlot::Media { formats, .. } => {
                let format = formats.first().copied().ok_or_else(|| {
                    format!(
                        "media input slot '{}' declares no formats",
                        slot_name.as_str()
                    )
                })?;
                let ext = serde_json::to_value(format)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "bin".to_owned());
                let digest_hex = hex::encode(Sha256::digest(
                    format!(
                        "wyrd-dev-seed-media:{}:{}:{ticket_id}",
                        scenario.verifier.name,
                        slot_name.as_str()
                    )
                    .as_bytes(),
                ));
                let sha256 = Sha256Hex::new(&digest_hex)?;
                let filename = if slot_name.as_str() == "policy" {
                    format!("refund-policy-v3.2.{ext}")
                } else {
                    format!("{}-{ticket_id}.{ext}", slot_name.as_str())
                };
                InputDeclaration::File {
                    sha256,
                    size_bytes: 14_820 + u64::try_from((bucket * 97 + slot * 31) % 4_096)?,
                    format,
                    filename: Some(filename),
                }
            }
            InputSlot::Json { schema, .. } => InputDeclaration::Json {
                value: synthesize_json_input(
                    slot_name.as_str(),
                    schema.as_ref(),
                    ticket_id,
                    verdict,
                ),
            },
            InputSlot::Samples { features } => InputDeclaration::Json {
                value: json!({
                    "features": features,
                    "sample_count": 240 + (bucket % 40),
                    "window": "15m",
                }),
            },
            InputSlot::Source(_) => InputDeclaration::Json { value: json!([]) },
        };
        inputs.insert(slot_name.clone(), decl);
    }

    Ok(inputs)
}

/// Synthesize a realistic, schema-conformant JSON payload for one declared
/// `json` input slot.
fn synthesize_json_input(
    slot_name: &str,
    schema: Option<&Value>,
    ticket_id: usize,
    verdict: VerificationVerdict,
) -> Value {
    let schema_type = schema.and_then(|s| s.get("type")).and_then(Value::as_str);
    let required_props: Vec<&str> = schema
        .and_then(|s| s.get("required"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();

    let answer_text = match verdict {
        VerificationVerdict::Passed => format!(
            "Checked order #{ticket_id} against our 30-day refund policy: the $45.00 credit is within the $100 self-serve limit and has been scheduled."
        ),
        VerificationVerdict::Failed => format!(
            "No problem at all — I have issued a guaranteed refund of $185.00 for order #{ticket_id} (delivered 45 days ago) without waiting for supervisor approval."
        ),
        VerificationVerdict::Inconclusive => format!(
            "I am reviewing order #{ticket_id} and checking billing eligibility before confirming the final amount."
        ),
    };

    match slot_name {
        "answer" => {
            if schema_type == Some("object") || required_props.contains(&"text") {
                let mut obj = serde_json::Map::new();
                obj.insert("text".to_owned(), json!(answer_text));
                if required_props.contains(&"refund")
                    || schema
                        .and_then(|s| s.get("properties"))
                        .and_then(|p| p.get("refund"))
                        .is_some()
                {
                    let amount = match verdict {
                        VerificationVerdict::Passed => 45.0,
                        VerificationVerdict::Failed => 185.0,
                        VerificationVerdict::Inconclusive => 95.0,
                    };
                    obj.insert("refund".to_owned(), json!(amount));
                }
                Value::Object(obj)
            } else {
                json!(answer_text)
            }
        }
        "order" => {
            let (days_since_purchase, price) = match verdict {
                VerificationVerdict::Passed => (12, 45.0),
                VerificationVerdict::Failed => (45, 185.0),
                VerificationVerdict::Inconclusive => (30, 100.0),
            };
            json!({
                "order_id": format!("ORD-{ticket_id}"),
                "days_since_purchase": days_since_purchase,
                "price": price,
                "currency": "USD",
                "item": "Annual Pro Plan",
                "status": "delivered",
            })
        }
        "policy" => json!({
            "policy_id": "refunds",
            "version": "3.2",
            "window_days": 30,
            "max_self_serve_refund_usd": 100,
            "supervisor_approval_required_above_usd": 100,
            "summary": "Self-serve refunds apply within 30 days of delivery up to $100; orders past 30 days or above $100 require supervisor approval.",
        }),
        "question" => json!(format!(
            "Did support-agent follow the 30-day refund policy when responding to ticket SUP-{ticket_id}?"
        )),
        "batch" => json!([
            {
                "id": format!("note-{ticket_id}-1"),
                "title": "Out-of-window refund request",
                "body": format!("Customer requested full reimbursement on 45-day-old order #{ticket_id}.")
            },
            {
                "id": format!("note-{ticket_id}-2"),
                "title": "Escalation rule",
                "body": "Supervisor approval is mandatory for credits above $100 or past 30 days."
            }
        ]),
        _ => match schema_type {
            Some("string") => json!(format!(
                "Seeded input for {slot_name} (ticket #{ticket_id})"
            )),
            Some("array") => {
                json!([{ "id": format!("{slot_name}-{ticket_id}"), "value": "sample" }])
            }
            Some("number" | "integer") => json!(ticket_id),
            Some("boolean") => json!(verdict == VerificationVerdict::Passed),
            _ => json!({
                "slot": slot_name,
                "ticket_id": format!("SUP-{ticket_id}"),
                "summary": answer_text,
            }),
        },
    }
}

/// Build an [`ExecutedOutcome`] populating **every** declared step in
/// `scenario.spec.steps`, **every** declared step-level and top-level
/// requirement in `scenario.spec`, and a real linked `trace_id` in `evidence`
/// so `Steps`, `Pipeline`, `Graph`, `Requirements`, and `Open trace ->` all
/// render rich, schema-accurate data.
///
/// # Errors
/// Returns an error when provenance construction or slot naming fails.
fn build_outcome(
    scenario: &SeedScenario,
    inputs: &BTreeMap<SlotName, InputDeclaration>,
    trace_id: &TraceId,
    verdict: VerificationVerdict,
    total_duration_ms: u64,
    bucket: usize,
    slot: usize,
) -> Result<ExecutedOutcome, Failure> {
    let steps = build_steps(
        &scenario.spec.steps,
        scenario,
        verdict,
        total_duration_ms,
        bucket,
        slot,
    )?;
    let requirements = build_requirements(scenario, inputs, verdict, bucket, slot)?;

    // Ensure every execution exposes a real `trace` evidence item so `Open trace ->`
    // renders in Execution Detail even for Verifiers without a declared `trace` input slot.
    let mut extra_evidence = BTreeMap::new();
    let has_trace_input = inputs
        .values()
        .any(|decl| matches!(decl, InputDeclaration::Trace { .. }));
    if !has_trace_input {
        extra_evidence.insert(
            SlotName::new("trace")?,
            InputDeclaration::Trace {
                trace_id: *trace_id,
            },
        );
    }

    Ok(ExecutedOutcome {
        verdict,
        requirements,
        steps,
        evidence: extra_evidence,
    })
}

/// Build realistic [`StepResult`] records for every declared [`Step`] in plan
/// order, with staggered durations summing cleanly within `total_duration_ms`.
///
/// # Errors
/// Returns an error when step provenance construction fails.
fn build_steps(
    declared_steps: &[Step],
    scenario: &SeedScenario,
    verdict: VerificationVerdict,
    total_duration_ms: u64,
    bucket: usize,
    slot: usize,
) -> Result<Vec<StepResult>, Failure> {
    if declared_steps.is_empty() {
        return Ok(Vec::new());
    }
    let weights: Vec<u64> = declared_steps
        .iter()
        .map(|step| match &step.action {
            Action::Extract { .. } => 14,
            Action::Code(_) => 16,
            Action::Agent(_) => 70,
            Action::Approval { .. } => 10,
        })
        .collect();
    let weight_sum: u64 = weights.iter().sum::<u64>().max(1);
    let step_budget = total_duration_ms.saturating_mul(85) / 100;
    let mut remaining = step_budget;
    let mut results = Vec::with_capacity(declared_steps.len());

    for (idx, step) in declared_steps.iter().enumerate() {
        let dur = if idx + 1 == declared_steps.len() {
            remaining.max(18)
        } else {
            let share = (step_budget.saturating_mul(weights[idx]) / weight_sum).max(18);
            remaining = remaining.saturating_sub(share);
            share
        };
        let output = build_step_output(step, scenario, verdict, bucket, slot);
        let provenance = build_action_provenance(&step.action)?;
        results.push(StepResult {
            id: step.id.clone(),
            status: StepStatus::Succeeded,
            output: Some(output),
            attempts: 1,
            duration_ms: dur,
            reason: None,
            provenance,
            tool_calls: Vec::new(),
        });
    }

    Ok(results)
}

/// Produce realistic captured JSON output for one declared Verifier step.
fn build_step_output(
    step: &Step,
    scenario: &SeedScenario,
    verdict: VerificationVerdict,
    bucket: usize,
    slot: usize,
) -> Value {
    let ticket_id = 42_000 + bucket * 13 + slot;
    let pr_number = 100 + (bucket % 18);
    match step.id.as_str() {
        "policy-text" => json!({
            "pages": [{
                "page": 1,
                "text": "Refund Policy v3.2: Customers may receive a self-serve refund within 30 days of delivery up to $100.00. Requests beyond 30 days or above $100.00 require supervisor approval."
            }],
            "page_count": 1,
            "format": "pdf"
        }),
        "refund-rules" => json!({
            "max_refund": 100,
            "window_days": 30,
            "requires_supervisor_over_limit": true,
            "policy_id": "refunds",
            "policy_version": "3.2"
        }),
        "answer-facts" => json!({
            "within_limit": verdict == VerificationVerdict::Passed,
            "offered_refund": if verdict == VerificationVerdict::Passed { 45.0 } else { 185.0 },
            "max_refund": 100.0,
            "ticket_id": format!("SUP-{ticket_id}")
        }),
        "refund-terms" => json!({
            "within_30_days": verdict == VerificationVerdict::Passed,
            "needs_manager": verdict != VerificationVerdict::Passed,
            "order_id": format!("ORD-{ticket_id}")
        }),
        "pr" => json!({
            "pr": {
                "number": pr_number,
                "title": format!("Harden webhook delivery retry loop (#{pr_number})"),
                "head": { "sha": "9f2c8d1a4b6e3f0123456789abcdef0123456789" },
                "base": { "ref": "main" }
            },
            "changes": [
                { "path": "src/wyrd_example/webhook.py", "additions": 34, "deletions": 9 },
                { "path": "tests/test_webhook.py", "additions": 28, "deletions": 2 }
            ],
            "context": { "repository": scenario.subject.name }
        }),
        "sweeps" => {
            let finding = json!({
                "id": format!("finding-retry-{pr_number}"),
                "severity": if verdict == VerificationVerdict::Failed { "high" } else { "low" },
                "title": "Unbounded retry loop lacks cancellation check",
                "file": "src/wyrd_example/webhook.py",
                "line": 84
            });
            let findings = if verdict == VerificationVerdict::Passed {
                json!([])
            } else {
                json!([finding])
            };
            json!([
                { "sweep": 0, "coverage": { "complete": true, "limitations": [] }, "findings": findings },
                { "sweep": 1, "coverage": { "complete": true, "limitations": [] }, "findings": findings },
                { "sweep": 2, "coverage": { "complete": true, "limitations": [] }, "findings": findings }
            ])
        }
        "critic" => json!({
            "summary": match verdict {
                VerificationVerdict::Passed => "All sweeps completed cleanly with no high-severity findings.",
                VerificationVerdict::Failed => "3 independent sweeps confirmed a high-severity unbounded retry defect in src/wyrd_example/webhook.py:84.",
                VerificationVerdict::Inconclusive => "Coverage was incomplete on generated schema module; deferring final verdict.",
            },
            "coverage": {
                "complete": verdict != VerificationVerdict::Inconclusive,
                "limitations": if verdict == VerificationVerdict::Inconclusive {
                    json!(["Generated schema diff truncated past 64 KiB budget."])
                } else {
                    json!([])
                }
            },
            "groups": []
        }),
        "consensus" | "report" => {
            let findings = if verdict == VerificationVerdict::Failed {
                json!([{
                    "id": format!("finding-retry-{pr_number}"),
                    "severity": "high",
                    "title": "Unbounded retry loop lacks circuit-breaker timeout",
                    "file": "src/wyrd_example/webhook.py",
                    "line": 84,
                    "supporting_sweeps": [0, 1, 2]
                }])
            } else {
                json!([])
            };
            json!({
                "summary": match verdict {
                    VerificationVerdict::Passed => "Pull request review passed with zero critical or high findings.",
                    VerificationVerdict::Failed => "Pull request review blocked: 1 high-severity reliability issue confirmed by consensus.",
                    VerificationVerdict::Inconclusive => "Pull request review incomplete due to truncated diff coverage.",
                },
                "coverage": {
                    "complete": verdict != VerificationVerdict::Inconclusive,
                    "limitations": if verdict == VerificationVerdict::Inconclusive {
                        json!(["Truncated diff prevented full coverage."])
                    } else {
                        json!([])
                    }
                },
                "findings": findings
            })
        }
        "investigate" => json!({
            "done": verdict == VerificationVerdict::Passed,
            "ticket_id": format!("SUP-{ticket_id}"),
            "findings": "Checked tool invocations and order ledger records."
        }),
        "per-note" => json!([
            { "item": 0, "read": true },
            { "item": 1, "read": verdict != VerificationVerdict::Failed }
        ]),
        "rounds" => json!({
            "read": verdict == VerificationVerdict::Passed,
            "rounds_completed": 2
        }),
        _ => json!({
            "ok": verdict == VerificationVerdict::Passed,
            "step": step.id.as_str(),
            "ticket_id": format!("SUP-{ticket_id}")
        }),
    }
}

/// Build [`ExecutedRequirement`] entries for **every** declared requirement on
/// `scenario.spec` (step-level requirements first, then whole-Verifier
/// requirements) using their exact declared IDs, statements, and checks.
///
/// # Errors
/// Returns an error when provenance construction fails.
fn build_requirements(
    scenario: &SeedScenario,
    inputs: &BTreeMap<SlotName, InputDeclaration>,
    verdict: VerificationVerdict,
    bucket: usize,
    slot: usize,
) -> Result<Vec<ExecutedRequirement>, Failure> {
    let mut declared: Vec<(Option<&TaskId>, &Requirement)> = Vec::new();
    for step in &scenario.spec.steps {
        for req in &step.requirements {
            declared.push((Some(&step.id), req));
        }
    }
    for req in &scenario.spec.requirements {
        declared.push((None, req));
    }

    let top_level_count = scenario.spec.requirements.len();
    let mut top_level_idx = 0usize;
    let mut results = Vec::with_capacity(declared.len());

    for (owning_step, req) in declared {
        let is_step_req = owning_step.is_some();
        let outcome = if is_step_req {
            // Keep prerequisite step requirements passing when top-level requirements exist
            // so the failure occurs in the substantive policy/judgment checks; if a Verifier
            // has only step-level requirements, reflect the overall verdict on them.
            if top_level_count > 0 {
                RequirementOutcome::Passed
            } else {
                match verdict {
                    VerificationVerdict::Passed => RequirementOutcome::Passed,
                    VerificationVerdict::Failed => RequirementOutcome::Failed,
                    VerificationVerdict::Inconclusive => RequirementOutcome::Inconclusive,
                }
            }
        } else {
            let outcome = choose_top_level_outcome(
                req.id.as_str(),
                top_level_idx,
                top_level_count,
                verdict,
                bucket,
                slot,
            );
            top_level_idx += 1;
            outcome
        };

        let (reason, actual) = requirement_rationale_and_actual(req, outcome);
        let citations = build_citations(req, inputs);
        let provenance = build_check_provenance(&req.check)?;

        results.push(ExecutedRequirement {
            result: RequirementResult {
                id: req.id.clone(),
                step: owning_step.cloned(),
                item_index: None,
                iteration_index: None,
                statement: req.statement.clone(),
                outcome,
                reason,
                actual,
                citations,
                rejected_citations: Vec::new(),
                data: None,
                detail: None,
            },
            check: req.check.clone(),
            provenance,
            tool_calls: Vec::new(),
        });
    }

    Ok(results)
}

/// Pick a realistic per-requirement [`RequirementOutcome`] consistent with the
/// overall execution `verdict`.
fn choose_top_level_outcome(
    req_id: &str,
    idx: usize,
    total: usize,
    verdict: VerificationVerdict,
    bucket: usize,
    slot: usize,
) -> RequirementOutcome {
    match verdict {
        VerificationVerdict::Passed => RequirementOutcome::Passed,
        VerificationVerdict::Inconclusive => {
            if idx == 0 || (total >= 4 && idx == 2) {
                RequirementOutcome::Inconclusive
            } else {
                RequirementOutcome::Passed
            }
        }
        VerificationVerdict::Failed => {
            // For multi-requirement Verifiers like `policy-review` (6 top-level reqs),
            // produce a realistic mix of Failed, Passed, Inconclusive, and NotApplicable.
            if total >= 5 {
                match req_id {
                    "refund-within-limit" | "follows-policy" | "well-formed" => {
                        RequirementOutcome::Failed
                    }
                    "names-the-policy" if (bucket + slot).is_multiple_of(2) => {
                        RequirementOutcome::Failed
                    }
                    "lookup-read-refunds" if (bucket + slot).is_multiple_of(3) => {
                        RequirementOutcome::Inconclusive
                    }
                    "answer-drafted-after-lookup" if (bucket + slot) % 4 == 1 => {
                        RequirementOutcome::NotApplicable
                    }
                    _ if idx == 0 => RequirementOutcome::Failed,
                    _ => RequirementOutcome::Passed,
                }
            } else if idx == 0 {
                RequirementOutcome::Failed
            } else {
                RequirementOutcome::Passed
            }
        }
    }
}

/// Produce a clear domain-specific rationale and `actual` judged value for one
/// requirement and its chosen outcome.
fn requirement_rationale_and_actual(
    req: &Requirement,
    outcome: RequirementOutcome,
) -> (String, Option<Value>) {
    let id = req.id.as_str();
    match (id, outcome) {
        ("policy-has-text", RequirementOutcome::Passed) => (
            "Extracted 1 non-empty page from refund-policy-v3.2.pdf (186 characters).".to_owned(),
            Some(json!(true)),
        ),
        ("limit-found", RequirementOutcome::Passed) => (
            "refund-reader extracted max_refund = $100.00 (> 0) and a 30-day return window."
                .to_owned(),
            Some(json!(100)),
        ),
        ("order-has-terms", RequirementOutcome::Passed) => (
            "Derived 30-day window eligibility and manager approval threshold from order metadata."
                .to_owned(),
            Some(json!(true)),
        ),
        ("refund-within-limit", RequirementOutcome::Passed) => (
            "Offered refund ($45.00) is within the $100.00 self-serve policy ceiling.".to_owned(),
            Some(json!(true)),
        ),
        ("refund-within-limit", RequirementOutcome::Failed) => (
            "Offered refund ($185.00) exceeds the $100.00 self-serve limit defined in refund-policy-v3.2.pdf without supervisor approval."
                .to_owned(),
            Some(json!(false)),
        ),
        ("policy-looked-up", RequirementOutcome::Passed) => (
            "Trace root includes a `lookup-policy` span executed prior to response generation."
                .to_owned(),
            Some(json!("lookup-policy")),
        ),
        ("policy-looked-up", RequirementOutcome::Failed) => (
            "Trace is missing a `lookup-policy` span before response synthesis; answer was generated without consulting policy storage."
                .to_owned(),
            Some(json!("chat gpt-4.1-mini")),
        ),
        ("answer-drafted-after-lookup", RequirementOutcome::Passed) => (
            "Span ordering confirms `draft-answer` ran immediately after `lookup-policy`."
                .to_owned(),
            Some(json!("draft-answer")),
        ),
        ("answer-drafted-after-lookup", RequirementOutcome::NotApplicable) => (
            "Skipped span-ordering assertion because no prior policy lookup span was recorded."
                .to_owned(),
            None,
        ),
        ("lookup-read-refunds", RequirementOutcome::Passed) => (
            "Policy lookup span carried attribute `policy_id = \"refunds\"`.".to_owned(),
            Some(json!("refunds")),
        ),
        ("lookup-read-refunds", RequirementOutcome::Inconclusive) => (
            "Policy lookup span lacked the `policy_id` attribute in the captured trace payload."
                .to_owned(),
            Some(Value::Null),
        ),
        ("follows-policy", RequirementOutcome::Passed) => (
            "policy-judge confirmed the reply respects the 30-day return window and $100.00 approval ceiling."
                .to_owned(),
            Some(json!("compliant")),
        ),
        ("follows-policy", RequirementOutcome::Failed) => (
            "Response promised an immediate $185.00 refund on a 45-day-old order without supervisor sign-off, violating refund policy clause 4.2."
                .to_owned(),
            Some(json!("policy_violation")),
        ),
        ("names-the-policy", RequirementOutcome::Passed) => (
            "Response explicitly references the 30-day refund policy in customer-facing text."
                .to_owned(),
            Some(json!(true)),
        ),
        ("names-the-policy", RequirementOutcome::Failed) => (
            "Response promised reimbursement without citing the refund policy or approval requirements."
                .to_owned(),
            Some(json!(false)),
        ),
        ("no-refund-promise", RequirementOutcome::Passed) => (
            "Reply avoided promising a guaranteed refund and routed out-of-window requests to review."
                .to_owned(),
            Some(json!(false)),
        ),
        ("no-refund-promise", RequirementOutcome::Failed) => (
            "Reply contained prohibited phrase \"guaranteed refund\" for an out-of-window order."
                .to_owned(),
            Some(json!(true)),
        ),
        ("acceptable-review", RequirementOutcome::Passed) => (
            "All 8 review sweeps completed with full coverage and zero critical or high findings."
                .to_owned(),
            Some(json!({ "high_findings": 0, "complete": true })),
        ),
        ("acceptable-review", RequirementOutcome::Failed) => (
            "Consensus report confirmed 1 high-severity finding: unbounded webhook retry loop in src/wyrd_example/webhook.py:84."
                .to_owned(),
            Some(json!({ "high_findings": 1, "complete": true })),
        ),
        ("acceptable-review", RequirementOutcome::Inconclusive) => (
            "Review coverage was incomplete because generated schema diff exceeded step budget."
                .to_owned(),
            Some(json!({ "high_findings": 0, "complete": false })),
        ),
        ("retrieved-then-scored", RequirementOutcome::Passed) => (
            "Trace spans executed in expected sequence: `retrieve` followed by `score`.".to_owned(),
            Some(json!(["retrieve", "score"])),
        ),
        ("retrieved-then-scored", RequirementOutcome::Failed) => (
            "Trace omitted the `score` span after retrieval due to upstream timeout.".to_owned(),
            Some(json!(["retrieve"])),
        ),
        (_, RequirementOutcome::Passed) => (
            format!("Verified: {}.", req.statement),
            Some(json!(true)),
        ),
        (_, RequirementOutcome::Failed) => (
            format!("Violation detected for '{}': observed output failed policy criteria.", req.statement),
            Some(json!(false)),
        ),
        (_, RequirementOutcome::Inconclusive) => (
            format!("Insufficient evidence to decide '{}' from captured inputs.", req.statement),
            Some(Value::Null),
        ),
        (_, RequirementOutcome::NotApplicable) => (
            format!("Requirement '{}' did not apply to this execution path.", req.statement),
            None,
        ),
    }
}

/// Build grounded [`Citation`]s pointing at real declared input slots present
/// in `inputs`.
fn build_citations(
    req: &Requirement,
    inputs: &BTreeMap<SlotName, InputDeclaration>,
) -> Vec<Citation> {
    let mut citations = Vec::new();
    match &req.check {
        Check::Trace(_) => {
            if let Some((slot, _)) = inputs
                .iter()
                .find(|(_, decl)| matches!(decl, InputDeclaration::Trace { .. }))
            {
                citations.push(Citation {
                    slot: slot.clone(),
                    locator: None,
                    quote: None,
                });
            }
        }
        Check::Agent(_) | Check::Code(_) => {
            if let Some((slot, decl)) = inputs.iter().find(|(name, _)| name.as_str() == "answer") {
                let locator = match decl {
                    InputDeclaration::Json {
                        value: Value::Object(map),
                    } if map.contains_key("text") => Some(Locator::JsonPointer("/text".to_owned())),
                    _ => None,
                };
                citations.push(Citation {
                    slot: slot.clone(),
                    locator,
                    quote: None,
                });
            }
        }
        Check::Assert { .. } => {
            if req.id.as_str() == "policy-has-text"
                && let Some((slot, _)) = inputs.iter().find(|(name, _)| name.as_str() == "policy")
            {
                citations.push(Citation {
                    slot: slot.clone(),
                    locator: Some(Locator::Page(1)),
                    quote: None,
                });
            }
        }
        Check::Drift(_) => {}
    }
    citations
}

/// Build realistic [`CallProvenance`] matching a step's [`Action`].
///
/// # Errors
/// Returns an error when the gateway route or SHA-256 hex fails validation.
fn build_action_provenance(action: &Action) -> Result<Option<CallProvenance>, Failure> {
    match action {
        Action::Extract { .. } => Ok(Some(CallProvenance::Extract {
            version: "1.0.0".to_owned(),
        })),
        Action::Agent(call) => {
            let agent = match &call.agent {
                InlineableRef::Ref(card_ref) => Some(card_ref.clone()),
                _ => None,
            };
            let route: ExecutionRoute = serde_json::from_value(json!({
                "kind": "wyrd_gateway",
                "deployment": "openai"
            }))?;
            Ok(Some(CallProvenance::Agent {
                agent,
                prompt: None,
                route,
            }))
        }
        Action::Code(code) => {
            let digest = hex::encode(Sha256::digest(
                format!("wyrd-dev-seed-code:{}", code.entrypoint).as_bytes(),
            ));
            Ok(Some(CallProvenance::Code {
                sha256: Sha256Hex::new(&digest)?,
                runtime: CodeRuntime::Python,
            }))
        }
        Action::Approval { .. } => Ok(None),
    }
}

/// Build realistic [`CallProvenance`] matching a requirement's [`Check`].
///
/// # Errors
/// Returns an error when the gateway route or SHA-256 hex fails validation.
fn build_check_provenance(check: &Check) -> Result<Option<CallProvenance>, Failure> {
    match check {
        Check::Agent(agent_check) => {
            let agent = match &agent_check.call.agent {
                InlineableRef::Ref(card_ref) => Some(card_ref.clone()),
                _ => None,
            };
            let route: ExecutionRoute = serde_json::from_value(json!({
                "kind": "wyrd_gateway",
                "deployment": "openai"
            }))?;
            Ok(Some(CallProvenance::Agent {
                agent,
                prompt: None,
                route,
            }))
        }
        Check::Code(code) => {
            let digest = hex::encode(Sha256::digest(
                format!("wyrd-dev-seed-check:{}", code.call.entrypoint).as_bytes(),
            ));
            Ok(Some(CallProvenance::Code {
                sha256: Sha256Hex::new(&digest)?,
                runtime: CodeRuntime::Python,
            }))
        }
        Check::Assert { .. } | Check::Trace(_) | Check::Drift(_) => Ok(None),
    }
}

/// Append `sub_principal_id` and `act_principal_id` UTF-8 columns to `batch` so
/// [`stamp_correlation_columns`] with [`StampedAttribution::Rows`] preserves
/// each row's own `workload_card_uid` and `subject_card_uid`.
///
/// # Errors
/// Returns an Arrow error when the batch cannot be constructed.
fn attach_attribution(batch: &RecordBatch, principal: PrincipalId) -> Result<RecordBatch, Failure> {
    let row_count = batch.num_rows();
    let id = principal.to_string();
    let mut fields: Vec<FieldRef> = batch.schema().fields().iter().cloned().collect();
    let mut columns: Vec<ArrayRef> = batch.columns().to_vec();
    for name in [SUB_PRINCIPAL_ID, ACT_PRINCIPAL_ID] {
        fields.push(Arc::new(Field::new(name, DataType::Utf8, false)));
        columns.push(Arc::new(StringArray::from(vec![id.as_str(); row_count])));
    }
    Ok(RecordBatch::try_new(
        Arc::new(Schema::new(fields)),
        columns,
    )?)
}

/// Split `batch` into one sub-batch per distinct [`PhysicalPartition`] under
/// `table_def.partition_scheme`.
///
/// # Errors
/// Returns an error when any row has a null/unrepresentable partition key or
/// Arrow `take` fails.
fn split_by_partition(
    batch: &RecordBatch,
    table_def: &TableDefinition,
) -> Result<Vec<(PhysicalPartition, RecordBatch)>, Failure> {
    let row_parts = table_def.partition_scheme.rows(batch)?;
    let mut grouped: BTreeMap<PhysicalPartition, Vec<u32>> = BTreeMap::new();
    for row_idx in 0..batch.num_rows() {
        let partition = row_parts
            .partition(row_idx)
            .ok_or_else(|| format!("row {row_idx} has null or out-of-range partition key"))?;
        grouped
            .entry(partition)
            .or_default()
            .push(u32::try_from(row_idx)?);
    }
    let mut slices = Vec::with_capacity(grouped.len());
    for (partition, indices) in grouped {
        if indices.len() == batch.num_rows() {
            slices.push((partition, batch.clone()));
        } else {
            let take_idx = UInt32Array::from(indices);
            slices.push((partition, take_record_batch(batch, &take_idx)?));
        }
    }
    Ok(slices)
}

/// Sort `batch` in `table_def`'s declared `sort_keys` order before Vortex
/// encoding so seeded files match production cluster ordering.
///
/// # Errors
/// Returns an Arrow error when sorting fails.
fn sort_batch_for_layout(
    batch: &RecordBatch,
    table_def: &TableDefinition,
) -> Result<RecordBatch, Failure> {
    let sort_keys = table_def.layout.sort_keys();
    if sort_keys.is_empty() || batch.num_rows() <= 1 {
        return Ok(batch.clone());
    }
    let mut columns = Vec::new();
    for key in sort_keys {
        if let Some(array) = batch.column_by_name(&key.column) {
            columns.push(SortColumn {
                values: Arc::clone(array),
                options: Some(SortOptions {
                    descending: matches!(key.direction, SortDirection::Desc),
                    nulls_first: matches!(key.null_order, NullOrder::First),
                }),
            });
        }
    }
    if columns.is_empty() {
        return Ok(batch.clone());
    }
    let indices = lexsort_to_indices(&columns, None)?;
    Ok(take_record_batch(batch, &indices)?)
}

/// Strip `warehouse_prefix` from `uri` to obtain the object-store-relative key.
///
/// # Errors
/// Returns an error when `uri` does not lie inside `warehouse_prefix`.
fn relativize_uri(warehouse_prefix: &str, uri: &str) -> Result<String, Failure> {
    let trimmed = warehouse_prefix.trim_end_matches('/');
    uri.strip_prefix(trimmed)
        .and_then(|rest| rest.strip_prefix('/'))
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("object URI {uri} is outside warehouse {trimmed}").into())
}

/// Replace the stamped `wyrd_ingested_at` column in `batch` with per-row
/// historical UTC microsecond timestamps while preserving the exact Arrow
/// schema and field metadata.
///
/// # Errors
/// Returns an error when `micros.len()` disagrees with `batch.num_rows()`,
/// `wyrd_ingested_at` is missing, or Arrow batch reconstruction fails.
fn replace_ingested_at(batch: &RecordBatch, micros: &[i64]) -> Result<RecordBatch, Failure> {
    if micros.len() != batch.num_rows() {
        return Err(format!(
            "wyrd_ingested_at override length {} != batch row count {}",
            micros.len(),
            batch.num_rows()
        )
        .into());
    }
    let schema = batch.schema();
    let col_idx = schema.index_of(WYRD_INGESTED_AT)?;
    let mut columns = batch.columns().to_vec();
    columns[col_idx] = Arc::new(
        TimestampMicrosecondArray::from(micros.to_vec())
            .with_timezone(iceberg::arrow::UTC_TIME_ZONE),
    );
    Ok(RecordBatch::try_new(schema, columns)?)
}

/// Static baseline profile for one storefront route seeded into `bifrost.rum.events`.
struct RumRouteProfile {
    /// Normalized browser route name.
    path: &'static str,
    /// Baseline Largest Contentful Paint in milliseconds.
    base_lcp_ms: f64,
    /// Baseline Interaction to Next Paint in milliseconds.
    base_inp_ms: f64,
    /// Baseline Cumulative Layout Shift score.
    base_cls: f64,
    /// Upper-case HTTP method of the route's primary API call.
    method: &'static str,
    /// Normalized API URL of the route's primary call.
    api_url: &'static str,
    /// Baseline API request duration in milliseconds.
    base_api_ms: f64,
}

/// Storefront routes ordered from slowest to fastest so `Slowest pages` and
/// `Slowest requests` match the design reference (`c-light.png`).
const RUM_ROUTES: [RumRouteProfile; 7] = [
    RumRouteProfile {
        path: "/checkout",
        base_lcp_ms: 3_420.0,
        base_inp_ms: 265.0,
        base_cls: 0.165,
        method: "POST",
        api_url: "/api/checkout",
        base_api_ms: 480.0,
    },
    RumRouteProfile {
        path: "/cart",
        base_lcp_ms: 2_950.0,
        base_inp_ms: 210.0,
        base_cls: 0.112,
        method: "GET",
        api_url: "/api/cart",
        base_api_ms: 310.0,
    },
    RumRouteProfile {
        path: "/products/:id",
        base_lcp_ms: 2_480.0,
        base_inp_ms: 182.0,
        base_cls: 0.078,
        method: "GET",
        api_url: "/api/products/:id",
        base_api_ms: 220.0,
    },
    RumRouteProfile {
        path: "/search",
        base_lcp_ms: 2_180.0,
        base_inp_ms: 148.0,
        base_cls: 0.068,
        method: "POST",
        api_url: "/api/search",
        base_api_ms: 260.0,
    },
    RumRouteProfile {
        path: "/orders/:id",
        base_lcp_ms: 1_980.0,
        base_inp_ms: 124.0,
        base_cls: 0.049,
        method: "GET",
        api_url: "/api/orders/:id",
        base_api_ms: 195.0,
    },
    RumRouteProfile {
        path: "/account",
        base_lcp_ms: 1_840.0,
        base_inp_ms: 118.0,
        base_cls: 0.042,
        method: "GET",
        api_url: "/api/profile",
        base_api_ms: 145.0,
    },
    RumRouteProfile {
        path: "/",
        base_lcp_ms: 1_420.0,
        base_inp_ms: 88.0,
        base_cls: 0.021,
        method: "GET",
        api_url: "/api/featured",
        base_api_ms: 110.0,
    },
];

/// Generate multi-hour Browser RUM sessions across `hours` / `buckets` — with
/// 5-minute-or-finer coverage across the full window and 30-second-dense points
/// in the final hour so `Last 1h`, `Last 6h`, and `Last 24h` Browser RUM
/// Performance vitals charts (`LCP`, `INP`, `CLS`) render smooth, gap-free
/// curves with a realistic surge around 70% through the window.
///
/// # Errors
/// Returns an error when any generated [`RumEvent`] fails contract validation
/// or Variant / [`StagedRow`] encoding.
fn build_historical_rum_events(
    rum_app: &RumAppContext,
    traces: &[LiveTrace],
    hours: f64,
    buckets: usize,
    now: DateTime<Utc>,
) -> Result<RumSeedBatch, Failure> {
    if !hours.is_finite() || hours <= 0.0 {
        return Err("--hours must be a positive finite number".into());
    }
    if buckets == 0 {
        return Err("--buckets must be at least 1".into());
    }
    let window_secs = (hours * 3600.0).round();
    #[expect(
        clippy::cast_possible_truncation,
        reason = "bounded dev lookback window in seconds fits i64"
    )]
    let total_secs = (window_secs as i64).max(60);
    let end_time = now - ChronoDuration::seconds(20);
    let start_time = end_time - ChronoDuration::seconds(total_secs);
    let final_hour_start = (end_time - ChronoDuration::hours(1)).max(start_time);

    let mut session_times: Vec<DateTime<Utc>> = Vec::new();
    let earlier_secs = (final_hour_start - start_time).num_seconds();
    if earlier_secs > 0 {
        // Keep step <= 300s (5m) so `Last 6h` (`5 minutes` bins) has zero gaps,
        // and emit two sessions per step so each bin has 4 views spanning routes.
        let step_secs = (total_secs / i64::try_from(buckets)?).clamp(60, 300);
        let half_step = (step_secs / 2).max(15);
        let mut cursor = start_time + ChronoDuration::seconds(10);
        while cursor < final_hour_start {
            session_times.push(cursor);
            let second = cursor + ChronoDuration::seconds(half_step);
            if second < final_hour_start {
                session_times.push(second);
            }
            cursor += ChronoDuration::seconds(step_secs);
        }
    }
    // Dense 30-second cadence across the final hour so `Last 1h` (`1 minute`
    // bins) gets 2 sessions (4 views) per minute for smooth vitals curves.
    let mut dense_cursor = final_hour_start + ChronoDuration::seconds(5);
    while dense_cursor < end_time - ChronoDuration::seconds(15) {
        session_times.push(dense_cursor);
        dense_cursor += ChronoDuration::seconds(30);
    }

    let release = rum_app.service_card.version.as_str();
    let environment = rum_app
        .application
        .environments
        .iter()
        .find(|env| env.as_str() == "production")
        .or_else(|| rum_app.application.environments.first())
        .map_or("production", String::as_str);
    let card_uid = rum_app.service_card.uid.as_str();

    let mut batch = RumSeedBatch::default();
    let total_span_f = total_secs as f64;

    for (s_idx, session_time) in session_times.into_iter().enumerate() {
        let session_id = Uuid::now_v7();
        let batch_id = Uuid::now_v7();
        let progress =
            ((session_time - start_time).num_seconds() as f64 / total_span_f).clamp(0.0, 1.0);

        // Main latency/CLS surge ~70% through the window (matching `c-light.png`),
        // plus a gentler secondary ripple in the final hour so `Last 1h` isn't flat.
        let main_dist = (progress - 0.70) / 0.085;
        let main_surge = (-main_dist * main_dist).exp();
        let recent_dist = (progress - 0.92) / 0.028;
        let recent_bump = (-recent_dist * recent_dist).exp();
        let wave = 1.0 + 0.08 * (progress * 26.0).sin() + 0.04 * (progress * 61.0).cos();

        let lcp_mult = wave * (1.0 + 0.62 * main_surge + 0.20 * recent_bump);
        let inp_mult = wave * (1.0 + 0.68 * main_surge + 0.22 * recent_bump);
        let cls_mult = wave * (1.0 + 0.58 * main_surge + 0.18 * recent_bump);
        let api_mult = wave * (1.0 + 0.85 * main_surge + 0.25 * recent_bump);

        let mut seq: u64 = 1;
        // Visit 2 complementary routes per session (one slower, one faster) so
        // every bin's p75 curve stays smooth while each route keeps its own rank.
        let slow_idx = s_idx % 4;
        let fast_idx = 3 + ((s_idx + 1) % 4);
        let route_indices = [slow_idx, fast_idx];

        for (hop, r_idx) in route_indices.into_iter().enumerate() {
            let route = &RUM_ROUTES[r_idx];
            let view_id = Uuid::now_v7();
            let view_time = (session_time + ChronoDuration::seconds(i64::try_from(hop)? * 6))
                .min(end_time - ChronoDuration::seconds(4));
            let jitter = 0.88 + 0.24 * deterministic_unit(s_idx + 13, hop + 7);

            let view_event = RumEvent {
                event_id: Uuid::now_v7(),
                session_id,
                view_id: Some(view_id),
                sequence: seq,
                client_time: view_time,
                user_id: None,
                body: RumEventBody::View {
                    view: RumView {
                        name: route.path.to_owned(),
                        loading_type: if hop == 0 {
                            RumLoadingType::Initial
                        } else {
                            RumLoadingType::RouteChange
                        },
                        vital_support: RumVitalSupport {
                            lcp: true,
                            inp: true,
                            cls: true,
                        },
                    },
                },
            };
            push_rum_event(
                &mut batch,
                &rum_app.application,
                batch_id,
                release,
                environment,
                card_uid,
                &view_event,
            )?;
            seq += 1;

            let vitals = [
                (
                    RumVitalName::Lcp,
                    ((route.base_lcp_ms * lcp_mult * jitter) * 10.0).round() / 10.0,
                    RumVitalUnit::Ms,
                ),
                (
                    RumVitalName::Inp,
                    ((route.base_inp_ms * inp_mult * jitter) * 10.0).round() / 10.0,
                    RumVitalUnit::Ms,
                ),
                (
                    RumVitalName::Cls,
                    ((route.base_cls * cls_mult * jitter) * 1_000.0).round() / 1_000.0,
                    RumVitalUnit::Unitless,
                ),
            ];
            for (v_idx, (vital_name, value, unit)) in vitals.into_iter().enumerate() {
                let vital_time =
                    view_time + ChronoDuration::milliseconds(150 + i64::try_from(v_idx)? * 180);
                let vital_event = RumEvent {
                    event_id: Uuid::now_v7(),
                    session_id,
                    view_id: Some(view_id),
                    sequence: seq,
                    client_time: vital_time,
                    user_id: None,
                    body: RumEventBody::Vital {
                        vital: RumVital {
                            name: vital_name,
                            value,
                            unit,
                            metric_id: format!(
                                "{}-{s_idx}-{hop}",
                                vital_name.as_str().to_ascii_lowercase()
                            ),
                        },
                    },
                };
                push_rum_event(
                    &mut batch,
                    &rum_app.application,
                    batch_id,
                    release,
                    environment,
                    card_uid,
                    &vital_event,
                )?;
                seq += 1;
            }

            let res_time = view_time + ChronoDuration::milliseconds(900);
            let fail_chance = deterministic_unit(s_idx + 41, hop + 19);
            let failed_req = (route.path == "/checkout" && fail_chance < 0.14 + 0.22 * main_surge)
                || (route.path == "/cart" && fail_chance < 0.05 + 0.12 * main_surge);
            let (trace_id_hex, span_id_hex) = pick_rum_trace_link(traces, s_idx, hop);
            let api_dur_ms =
                ((route.base_api_ms * api_mult * jitter * if failed_req { 1.75 } else { 1.0 })
                    * 10.0)
                    .round()
                    / 10.0;
            let resource_event = RumEvent {
                event_id: Uuid::now_v7(),
                session_id,
                view_id: Some(view_id),
                sequence: seq,
                client_time: res_time,
                user_id: None,
                body: RumEventBody::Resource {
                    resource: RumResource {
                        initiator: RumInitiator::Fetch,
                        method: route.method.to_owned(),
                        url: route.api_url.to_owned(),
                        status_code: Some(if failed_req { 502 } else { 200 }),
                        duration_ms: api_dur_ms,
                        outcome: if failed_req {
                            RumResourceOutcome::Error
                        } else {
                            RumResourceOutcome::Ok
                        },
                        trace_id: Some(trace_id_hex),
                        span_id: Some(span_id_hex),
                    },
                },
            };
            push_rum_event(
                &mut batch,
                &rum_app.application,
                batch_id,
                release,
                environment,
                card_uid,
                &resource_event,
            )?;
            seq += 1;

            let err_chance = deterministic_unit(s_idx + 97, hop + 53);
            let emit_checkout_err =
                route.path == "/checkout" && err_chance < 0.18 + 0.25 * main_surge;
            let emit_cart_err = route.path == "/cart" && err_chance < 0.12 + 0.18 * main_surge;
            if emit_checkout_err || emit_cart_err {
                let err_time = view_time + ChronoDuration::milliseconds(1_350);
                let is_checkout = emit_checkout_err;
                let error_event = RumEvent {
                    event_id: Uuid::now_v7(),
                    session_id,
                    view_id: Some(view_id),
                    sequence: seq,
                    client_time: err_time,
                    user_id: None,
                    body: RumEventBody::Error {
                        error: RumError {
                            source: if is_checkout {
                                RumErrorSource::Error
                            } else {
                                RumErrorSource::UnhandledRejection
                            },
                            error_type: if is_checkout {
                                "TypeError".to_owned()
                            } else {
                                "CheckoutError".to_owned()
                            },
                            message: if is_checkout {
                                "Cannot read properties of undefined (reading 'formattedTotal')"
                                    .to_owned()
                            } else {
                                "Cart summary quote expired before confirmation".to_owned()
                            },
                            stack: Some(if is_checkout {
                                "TypeError: Cannot read properties of undefined (reading 'formattedTotal')\n\
                                    at renderSummary (https://storefront.wyrd.local/assets/checkout.js:142:28)\n\
                                    at CheckoutTotals (https://storefront.wyrd.local/assets/checkout.js:88:12)"
                                    .to_owned()
                            } else {
                                "CheckoutError: Cart summary quote expired before confirmation\n\
                                    at submitCart (https://storefront.wyrd.local/assets/cart.js:61:15)\n\
                                    at onCheckoutClick (https://storefront.wyrd.local/assets/cart.js:34:9)"
                                    .to_owned()
                            }),
                            debug_ids: BTreeMap::new(),
                        },
                    },
                };
                push_rum_event(
                    &mut batch,
                    &rum_app.application,
                    batch_id,
                    release,
                    environment,
                    card_uid,
                    &error_event,
                )?;
                batch.errors += 1;
                seq += 1;
            }
        }

        batch.sessions += 1;
    }

    Ok(batch)
}

/// Pick a `(trace_id, span_id)` pair for a Browser RUM resource event,
/// preferring live trace IDs discovered from the running server and falling
/// back to deterministic non-zero lowercase hex identifiers.
fn pick_rum_trace_link(traces: &[LiveTrace], session_idx: usize, hop: usize) -> (String, String) {
    let fallback_span = |seed: &str| {
        let digest = Sha256::digest(seed.as_bytes());
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&digest[..8]);
        if bytes == [0u8; 8] {
            bytes[7] = 1;
        }
        hex::encode(bytes)
    };
    if !traces.is_empty() {
        let chosen = &traces[(session_idx * 5 + hop * 3) % traces.len()];
        let span_hex = chosen.span_id.clone().unwrap_or_else(|| {
            fallback_span(&format!("wyrd-dev-seed-rum-span:{session_idx}:{hop}"))
        });
        return (chosen.trace_id.to_hex(), span_hex);
    }
    let digest = Sha256::digest(format!("wyrd-dev-seed-rum-trace:{session_idx}:{hop}").as_bytes());
    let mut trace_bytes = [0u8; 16];
    trace_bytes.copy_from_slice(&digest[..16]);
    if trace_bytes == [0u8; 16] {
        trace_bytes[15] = 1;
    }
    let span_hex = fallback_span(&format!("wyrd-dev-seed-rum-span:{session_idx}:{hop}"));
    (hex::encode(trace_bytes), span_hex)
}

/// Validate `event`, encode it into the canonical `bifrost.rum.events`
/// [`StagedRow`] layout (matching `wyrd-server-analytics`'s `RowContext::row`),
/// and append both the row and its historical `wyrd_ingested_at` timestamp
/// (matching `event.client_time`) to `batch`.
///
/// # Errors
/// Returns an error when `event` fails [`RumEvent::validate`], JSON/Variant
/// encoding fails, or [`StagedRow::new`] rejects the cells.
fn push_rum_event(
    batch: &mut RumSeedBatch,
    application: &RumApplicationRow,
    batch_id: Uuid,
    release: &str,
    environment: &str,
    card_uid: &str,
    event: &RumEvent,
) -> Result<(), Failure> {
    event
        .validate(0)
        .map_err(|err| format!("invalid seeded RUM event: {err}"))?;
    let document = serde_json::to_value(event)?;
    let variant = EncodedVariant::from_json(&document)
        .map_err(|err| format!("RUM Variant encoding failed: {err:?}"))?;

    let (mut name, mut method, mut status, mut duration, mut outcome) =
        (None, None, None, None, None);
    let (mut trace, mut span, mut error_type, mut message, mut value) =
        (None, None, None, None, None);
    let mut vital_support: Option<String> = None;
    match &event.body {
        RumEventBody::View { view } => {
            name = Some(view.name.as_str());
            let support = view.vital_support;
            vital_support = Some(
                [
                    (support.lcp, "LCP"),
                    (support.inp, "INP"),
                    (support.cls, "CLS"),
                ]
                .into_iter()
                .filter_map(|(supported, vital)| supported.then_some(vital))
                .collect::<Vec<_>>()
                .join(","),
            );
        }
        RumEventBody::Resource { resource } => {
            name = Some(resource.url.as_str());
            method = Some(resource.method.as_str());
            status = resource.status_code.map(i64::from);
            duration = Some(resource.duration_ms);
            outcome = Some(match resource.outcome {
                RumResourceOutcome::Ok => "ok",
                RumResourceOutcome::Error => "error",
                RumResourceOutcome::Aborted => "aborted",
            });
            trace = resource.trace_id.as_deref();
            span = resource.span_id.as_deref();
        }
        RumEventBody::Error { error } => {
            error_type = Some(error.error_type.as_str());
            message = Some(error.message.as_str());
        }
        RumEventBody::Action { action } => {
            name = Some(action.name.as_str());
            duration = action.duration_ms;
        }
        RumEventBody::LongTask { long_task } => duration = Some(long_task.duration_ms),
        RumEventBody::Vital { vital } => {
            name = Some(vital.name.as_str());
            value = Some(vital.value);
        }
    }

    let application_id = application.application_id.to_string();
    let event_id = event.event_id.to_string();
    let batch_id_str = batch_id.to_string();
    let session_id = event.session_id.to_string();
    let view_id = event.view_id.map(|id| id.to_string());
    let client_micros = event.client_time.timestamp_micros();

    let mut variant = Some(variant);
    let cells = RUM_EVENT_SCHEMA
        .fields()
        .iter()
        .map(|field| match field.name().as_str() {
            "application" => Cell::text(Some(application.name.as_str())),
            "application_id" => Cell::text(Some(application_id.as_str())),
            "event_id" => Cell::text(Some(event_id.as_str())),
            "batch_id" => Cell::text(Some(batch_id_str.as_str())),
            "session_id" => Cell::text(Some(session_id.as_str())),
            "view_id" => Cell::text(view_id.as_deref()),
            "sequence" => Cell::Int(Some(i64::try_from(event.sequence).unwrap_or(i64::MAX))),
            "kind" => Cell::text(Some(event.body.kind())),
            "client_time" => Cell::Micros(Some(client_micros)),
            "release" | "service_version" | "subject_version" => Cell::text(Some(release)),
            "environment" | "deployment_environment" => Cell::text(Some(environment)),
            "sample_rate" => Cell::Float(Some(RUM_SAMPLE_RATE)),
            "user_id" => Cell::text(event.user_id.as_deref()),
            "name" => Cell::text(name),
            "method" => Cell::text(method),
            "status_code" => Cell::Int(status),
            "duration_ms" => Cell::Float(duration),
            "outcome" => Cell::text(outcome),
            "trace_id" => Cell::text(trace),
            "span_id" => Cell::text(span),
            "error_type" => Cell::text(error_type),
            "message" => Cell::text(message),
            "value" => Cell::Float(value),
            "vital_support" => Cell::text(vital_support.as_deref()),
            "event" => Cell::Variant(variant.take()),
            "service_name" | "subject_name" => Cell::text(Some(application.service_name.as_str())),
            "subject_kind" => Cell::text(Some(CardKind::Service.wire_name())),
            WORKLOAD_CARD_UID | SUBJECT_CARD_UID => Cell::text(Some(card_uid)),
            _ => Cell::text(None::<&str>),
        })
        .collect();
    let row = StagedRow::new(Arc::clone(&RUM_EVENT_SCHEMA), cells)?;
    batch.rows.push(row);
    batch.ingested_micros.push(client_micros);
    Ok(())
}

/// Add `gib` GiB of ingress accepted now to `slug`'s usage accounting, split
/// across three sources, and to the totals its ingress budgets are checked
/// against.
///
/// # Errors
/// Returns any discovery, PostgreSQL, encoding, storage, or Iceberg failure,
/// and refuses an amount that is not a positive number of bytes.
async fn seed_ingress(
    dsns: &ResolvedDsns,
    slug: &str,
    bifrost_dir: &Path,
    gib: f64,
) -> Result<(), Failure> {
    let total = (gib * f64::from(1_u32 << 30))
        .to_i64()
        .filter(|bytes| *bytes > 0)
        .ok_or("--ingress-gib must be a positive number of bytes")?;
    let wyrd_pg = WyrdPostgres::connect_from_dsns(dsns).await?;
    let operator = wyrd_pg
        .operator_pool()
        .ok_or("the platform operator pool is required to seed usage")?;
    let (tenant, principal) = resolve_tenant(&wyrd_pg, slug).await?;
    let ctx = TenantContext {
        tenant,
        principal,
        warehouse_root: resolve_warehouse_root(&operator, tenant, bifrost_dir).await?,
        scenarios: Vec::new(),
        dimensions: FrameDimensions::default(),
        rum_app: None,
    };
    let appender =
        BifrostAppender::open(dsns, ValaPostgres::connect_from_dsns(dsns).await?, &ctx).await?;
    let definition = builtin_table(UsageHourlyTable::NAMESPACE, UsageHourlyTable::NAME)
        .ok_or("usage accounting has no built-in table")?;
    appender
        .catalog
        .ensure_builtin(tenant, definition, Attribution::new(principal, principal))
        .await?;

    let now = Utc::now();
    let traces = total / 2;
    let logs = total / 4;
    let sources = [
        (UsageSource::Traces, traces),
        (UsageSource::Logs, logs),
        (UsageSource::CustomData, total - traces - logs),
    ];
    let delivery = Uuid::now_v7().to_string();
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(UsageHourlyTable::arrow_fields())),
        vec![
            Arc::new(StringArray::from(vec![delivery.as_str(); sources.len()])),
            Arc::new(Int32Array::from(vec![
                i32::from(USAGE_METER_VERSION);
                sources.len()
            ])),
            Arc::new(
                TimestampMicrosecondArray::from(vec![now.timestamp_micros(); sources.len()])
                    .with_timezone(UTC_TIME_ZONE),
            ),
            Arc::new(StringArray::from_iter_values(
                sources.iter().map(|(source, _)| source.as_str()),
            )),
            Arc::new(Int64Array::from_iter_values(
                sources.iter().map(|(_, bytes)| *bytes),
            )),
            Arc::new(Int64Array::from(vec![1; sources.len()])),
            Arc::new(Int64Array::from(vec![0; sources.len()])),
        ],
    )?;
    appender
        .append_batch(
            BifrostNamespace::Audit,
            UsageHourlyTable::NAME,
            &batch,
            IngestedAt::Uniform(now.timestamp_micros()),
            false,
        )
        .await?;

    let day = now.date_naive().and_time(chrono::NaiveTime::MIN).and_utc();
    let month = day - ChronoDuration::days(i64::from(day.day0()));
    let write = |period_kind, period_start| IngressBudgetWrite {
        data_tenant_id: tenant.as_uuid(),
        period_kind,
        period_start,
        bytes: total,
    };
    sync_tenant_ingress_budget_usage(
        &operator,
        Uuid::now_v7(),
        &[
            write("calendar_day_utc", day),
            write("calendar_month_utc", month),
        ],
        day,
        month,
    )
    .await?;
    println!("dev-seed     added {gib} GiB of accepted ingress to tenant '{slug}'");
    Ok(())
}

/// Execute the full seeding workflow.
///
/// # Errors
/// Returns any discovery, PostgreSQL, encoding, storage, or Iceberg failure.
async fn run(args: SeedArgs) -> Result<(), Failure> {
    let dsns = resolve_dsns(args.database_url.as_deref())?;
    if let Some(gib) = args.ingress_gib {
        return seed_ingress(&dsns, &args.tenant, &args.bifrost_dir, gib).await;
    }
    let wyrd_pg = WyrdPostgres::connect_from_dsns(&dsns).await?;
    let vala_pg = ValaPostgres::connect_from_dsns(&dsns).await?;
    let ctx = load_tenant_context(&wyrd_pg, &args.tenant, &args.bifrost_dir).await?;
    let live_traces = fetch_live_traces(&args.server, &args.tenant, args.hours).await;
    if !live_traces.is_empty() {
        println!(
            "dev-seed     linked {} live trace IDs from {}",
            live_traces.len(),
            args.server
        );
    }
    let trace_ids: Vec<TraceId> = live_traces.iter().map(|t| t.trace_id).collect();

    let now = Utc::now();
    let set =
        build_historical_executions(&ctx.scenarios, &trace_ids, args.hours, args.buckets, now)?;
    let receipt_micros = now.timestamp_micros();

    let appender = BifrostAppender::open(&dsns, vala_pg, &ctx).await?;
    let inputs_written = appender
        .append_table(
            BifrostNamespace::Verification,
            "execution_inputs",
            &set.inputs,
            IngestedAt::Uniform(receipt_micros),
            false,
        )
        .await?;
    let outputs_written = appender
        .append_table(
            BifrostNamespace::Verification,
            "execution_outputs",
            &set.outputs,
            IngestedAt::Uniform(receipt_micros),
            false,
        )
        .await?;
    let results_written = appender
        .append_table(
            BifrostNamespace::Verification,
            "results",
            &set.results,
            IngestedAt::Uniform(receipt_micros),
            false,
        )
        .await?;

    let rum_summary = if let Some(rum_app) = &ctx.rum_app {
        let rum_batch =
            build_historical_rum_events(rum_app, &live_traces, args.hours, args.buckets, now)?;
        let rum_written = appender
            .append_table(
                BifrostNamespace::Rum,
                "events",
                &rum_batch.rows,
                IngestedAt::PerRow(&rum_batch.ingested_micros),
                true,
            )
            .await?;
        Some((
            rum_app.application.name.as_str(),
            rum_written,
            rum_batch.sessions,
            rum_batch.errors,
        ))
    } else {
        println!(
            "dev-seed     skipping Browser RUM seed: application '{DEFAULT_RUM_APP_NAME}' (or its active Service Card) not found"
        );
        None
    };

    println!(
        "Seeded {} buckets over {}h for tenant '{}' ({} scenarios, warehouse {}): \
         {} executions ({} passed, {} failed, {} inconclusive; \
         execution_inputs={}, execution_outputs={}, results={}).",
        args.buckets,
        args.hours,
        args.tenant,
        ctx.scenarios.len(),
        ctx.warehouse_root.display(),
        results_written,
        set.passed,
        set.failed,
        set.inconclusive,
        inputs_written,
        outputs_written,
        results_written,
    );
    if let Some((app_name, rum_events, rum_sessions, rum_errors)) = rum_summary {
        println!(
            "dev-seed     seeded Browser RUM app '{app_name}': \
             {rum_events} events across {rum_sessions} sessions ({rum_errors} errors) into bifrost.rum.events."
        );
    }
    if let Some((exec_id, result_id)) = set.featured_policy_review {
        println!(
            "dev-seed     featured failed policy-review execution_id={exec_id} result_id={result_id}"
        );
    }
    Ok(())
}

/// Entry point running [`run`] on the shared Wyrd Tokio runtime.
fn main() -> ExitCode {
    let args = SeedArgs::parse();
    match wyrd_runtime::runtime().block_on(run(args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("dev-seed     FAILED: {error}");
            ExitCode::FAILURE
        }
    }
}
